"""A model API that native checks point real agent hosts at: it answers from a script instead of
a model and records every request, and the record is what the checks read.

It speaks the three APIs the hosts use, streamed or not as each request asks: Anthropic
Messages (Claude Code), OpenAI Responses (Codex) and OpenAI Chat Completions (Pi, OpenCode).
A script is a function from a request to a reply, Text("...") or Tool(name, arguments); it runs
on the request's own thread, so a script that waits holds that one request open, the way a
model still answering keeps its host busy.

usage, standalone, answering every request with one line and recording to a file:
    python tests/fake_model.py <port> <record file>
"""
import json
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Text:
    def __init__(self, text):
        self.text = text


class Tool:
    """a call of one tool; Codex offers MCP tools inside a namespace, named here as well"""

    def __init__(self, name, arguments, namespace=None):
        self.name = name
        self.arguments = arguments
        self.namespace = namespace


def sse(events):
    """server-sent events, each with its type as the event name"""
    return "".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events)


def anthropic(reply, request):
    """Anthropic Messages: one text or tool_use block, then the stop reason it implies"""
    if isinstance(reply, Tool):
        block = {"type": "tool_use", "id": f"toolu_{uuid.uuid4().hex[:20]}", "name": reply.name, "input": {}}
        delta = {"type": "input_json_delta", "partial_json": json.dumps(reply.arguments)}
        stop = "tool_use"
    else:
        block = {"type": "text", "text": ""}
        delta = {"type": "text_delta", "text": reply.text}
        stop = "end_turn"
    message = {"id": f"msg_{uuid.uuid4().hex[:20]}", "type": "message", "role": "assistant",
               "model": request.get("model", "stub-model"), "content": [], "stop_reason": None,
               "stop_sequence": None, "usage": {"input_tokens": 1, "output_tokens": 1}}
    if not request.get("stream"):
        whole = dict(block, input=reply.arguments) if isinstance(reply, Tool) else dict(block, text=reply.text)
        return "application/json", json.dumps(dict(message, content=[whole], stop_reason=stop))
    return "text/event-stream", sse([
        {"type": "message_start", "message": message},
        {"type": "content_block_start", "index": 0, "content_block": block},
        {"type": "content_block_delta", "index": 0, "delta": delta},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 1}},
        {"type": "message_stop"},
    ])


def responses(reply, request):
    """OpenAI Responses, in the three events Codex's own tests answer with
    (codex-rs/core/tests/common/responses.rs at rust-v0.172.0)"""
    response_id = f"resp_{uuid.uuid4().hex[:20]}"
    if isinstance(reply, Tool):
        item = {"type": "function_call", "call_id": f"call_{uuid.uuid4().hex[:20]}",
                "name": reply.name, "arguments": json.dumps(reply.arguments)}
        if reply.namespace:
            item["namespace"] = reply.namespace
    else:
        item = {"type": "message", "role": "assistant", "id": f"msg_{uuid.uuid4().hex[:20]}",
                "content": [{"type": "output_text", "text": reply.text}]}
    usage = {"input_tokens": 0, "input_tokens_details": None, "output_tokens": 0,
             "output_tokens_details": None, "total_tokens": 0}
    if not request.get("stream", True):
        return "application/json", json.dumps({"id": response_id, "object": "response", "status": "completed",
                                               "output": [item], "usage": usage})
    return "text/event-stream", sse([
        {"type": "response.created", "response": {"id": response_id}},
        {"type": "response.output_item.done", "item": item},
        {"type": "response.completed", "response": {"id": response_id, "usage": usage}},
    ])


def chat(reply, request):
    """OpenAI Chat Completions: the content or one tool call, then the finish reason"""
    completion_id = f"chatcmpl-{uuid.uuid4().hex[:20]}"
    model = request.get("model", "stub-model")
    if isinstance(reply, Tool):
        call = {"id": f"call_{uuid.uuid4().hex[:20]}", "type": "function",
                "function": {"name": reply.name, "arguments": json.dumps(reply.arguments)}}
        delta, finish = {"role": "assistant", "content": None, "tool_calls": [dict(call, index=0)]}, "tool_calls"
        whole = {"role": "assistant", "content": None, "tool_calls": [call]}
    else:
        delta, finish = {"role": "assistant", "content": reply.text}, "stop"
        whole = {"role": "assistant", "content": reply.text}
    usage = {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    if not request.get("stream"):
        return "application/json", json.dumps({"id": completion_id, "object": "chat.completion", "created": int(time.time()),
                                               "model": model, "choices": [{"index": 0, "message": whole, "finish_reason": finish}],
                                               "usage": usage})
    chunk = {"id": completion_id, "object": "chat.completion.chunk", "created": int(time.time()), "model": model}
    events = [dict(chunk, choices=[{"index": 0, "delta": delta, "finish_reason": None}]),
              dict(chunk, choices=[{"index": 0, "delta": {}, "finish_reason": finish}], usage=usage)]
    return "text/event-stream", "".join(f"data: {json.dumps(event)}\n\n" for event in events) + "data: [DONE]\n\n"


ROUTES = {"/v1/messages": anthropic, "/v1/responses": responses, "/v1/chat/completions": chat}


def latest_input(path, body):
    """what is new in a request: the conversation after the model's last output"""
    if path == "/v1/responses":
        items = body.get("input") or []
        said = lambda item: item.get("type") in ("function_call", "custom_tool_call", "reasoning") or (
            item.get("type") == "message" and item.get("role") == "assistant")
    else:
        items = body.get("messages") or []
        said = lambda item: item.get("role") == "assistant"
    last = max((i for i, item in enumerate(items) if isinstance(item, dict) and said(item)), default=-1)
    return items[last + 1:]


def tool_outputs(path, items):
    """the tool results among conversation items"""
    if path == "/v1/messages":
        return [block for item in items if isinstance(item.get("content"), list)
                for block in item["content"] if isinstance(block, dict) and block.get("type") == "tool_result"]
    if path == "/v1/responses":
        return [item for item in items if item.get("type") in ("function_call_output", "custom_tool_call_output")]
    return [item for item in items if item.get("role") == "tool"]


def offered_tools(body):
    """tool name -> the namespace it sits in (Codex keeps MCP tools in one), or None"""
    names = {}
    for tool in body.get("tools") or []:
        if tool.get("type") == "namespace":
            names.update({inner.get("name"): tool.get("name") for inner in tool.get("tools") or []})
        else:
            names[tool.get("name") or (tool.get("function") or {}).get("name")] = None
    return names


def strings(value):
    """every string in a request body, wherever its protocol keeps text"""
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from strings(item)


class Server(ThreadingHTTPServer):
    """a host that ends with a connection still open resets it; that is the host leaving"""
    daemon_threads = True

    def handle_error(self, request, client_address):
        if not isinstance(sys.exc_info()[1], ConnectionError):
            super().handle_error(request, client_address)


class FakeModel:
    """the model API on a loopback port of its own; requests() is everything the hosts sent"""

    def __init__(self, script, record_path):
        self.script = script
        self.record_path = record_path
        self.recorded = []
        self.lock = threading.Lock()
        model = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def answer(self, status, kind, body):
                data = body.encode()
                self.send_response(status)
                self.send_header("Content-Type", kind)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                model.record(self.path, None)
                if self.path.rstrip("/").endswith("/models"):
                    self.answer(200, "application/json",
                                json.dumps({"object": "list", "data": [{"id": "stub-model", "object": "model"}]}))
                else:
                    self.answer(404, "application/json", json.dumps({"error": f"no route {self.path}"}))

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                try:
                    body = json.loads(raw or b"{}")
                except ValueError:
                    body = {"unparsed": raw.decode(errors="replace")}
                path = self.path.split("?", 1)[0]
                model.record(path, body)
                if path == "/v1/messages/count_tokens":
                    self.answer(200, "application/json", json.dumps({"input_tokens": 1}))
                elif path in ROUTES:
                    kind, text = ROUTES[path](model.script(path, body), body)
                    self.answer(200, kind, text)
                else:
                    self.answer(404, "application/json", json.dumps({"error": f"no route {path}"}))

        self.server = Server(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]

    def record(self, path, body):
        entry = {"seq": len(self.recorded) + 1, "time": time.time(), "path": path, "body": body}
        with self.lock:
            entry["seq"] = len(self.recorded) + 1
            self.recorded.append(entry)
            with open(self.record_path, "a", encoding="utf-8") as f:
                f.write(json.dumps(entry, ensure_ascii=False) + "\n")

    def requests(self, path=None):
        with self.lock:
            return [entry for entry in self.recorded if path is None or entry["path"] == path]

    def start(self):
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        return self

    def stop(self):
        self.server.shutdown()
        self.server.server_close()


if __name__ == "__main__":
    model = FakeModel(lambda path, request: Text("stub reply"), sys.argv[2])
    model.server.server_close()
    model.server = Server(("127.0.0.1", int(sys.argv[1])), model.server.RequestHandlerClass)
    print(f"listening on 127.0.0.1:{sys.argv[1]}, recording to {sys.argv[2]}", flush=True)
    model.server.serve_forever()
