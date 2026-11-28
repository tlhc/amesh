/* amesh-plugin:opencode:v1 */
export default {
  id: "amesh",
  setup(ctx) {
    const watches = new Map();
    let closed = false;

    async function Watch(sessionID, view) {
      const request = new AbortController();
      view.request = request;
      try {
        const waiting = ctx.data.session
          .family(sessionID)
          .some((id) => (ctx.data.session.permission.list(id) ?? []).length > 0);
        const state = waiting
          ? "wait"
          : ctx.data.session.status(sessionID) === "running"
            ? "work"
            : "idle";
        await ctx.client.rpc.call(
          {
            rpcID: "amesh",
            method: "join",
            input: { sessionID, state, watch: true },
            location: { directory: view.directory },
          },
          { signal: request.signal },
        );
        if (request.signal.aborted) return;
        view.attempts = 0;
        view.retryAt = performance.now() + 1000;
      } catch (error) {
        if (request.signal.aborted) return;
        const terminal = error?.type === "stopped" || error?.type === "location";
        if (!view.attempts || terminal)
          ctx.ui.toast.show({
            variant: "error",
            message: `amesh: ${error?.message || error?.type || "could not join this session"}`,
          });
        view.retryAt = terminal
          ? Infinity
          : performance.now() +
            Math.min(30000, 1000 * 2 ** Math.min(view.attempts++, 5));
      } finally {
        if (view.request === request) view.request = undefined;
      }
    }

    function Refresh() {
      if (closed) return;
      const route = ctx.ui.router.current();
      const foreground =
        route.type === "session" && ctx.data.session.root(route.sessionID);
      if (foreground && !watches.has(foreground)) {
        const info = ctx.data.session.get(foreground);
        if (info && !info.parentID)
          watches.set(foreground, {
            directory: info.location.directory,
            attempts: 0,
            retryAt: 0,
          });
      }
      const open = ctx.ui.tabs?.enabled()
        ? new Set(ctx.ui.tabs.list().map((tab) => tab.sessionID))
        : undefined;
      for (const [id, view] of watches) {
        if (open && id !== foreground && !open.has(id)) {
          view.request?.abort();
          watches.delete(id);
        } else if (!view.request && performance.now() >= view.retryAt) {
          void Watch(id, view);
        }
      }
    }

    const unlisten = ctx.data.listen(({ details: event }) => {
      if (event.type !== "server.connected" && event.type !== "location.shutdown")
        return;
      for (const view of watches.values()) {
        if (event.type === "location.shutdown" && event.location?.directory !== view.directory)
          continue;
        if (event.type === "server.connected" && view.retryAt === Infinity)
          continue;
        view.request?.abort();
        view.request = undefined;
        view.attempts = 0;
        view.retryAt = 0;
      }
    });
    const timer = setInterval(Refresh, 500);
    timer.unref?.();
    Refresh();
    return () => {
      closed = true;
      clearInterval(timer);
      unlisten();
      for (const view of watches.values()) view.request?.abort();
      watches.clear();
    };
  },
};
