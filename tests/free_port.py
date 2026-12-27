"""A port for what a script starts later: a hub, or the server of a host."""
import itertools
import os
import socket

# scripts that start side by side have process ids side by side: this keeps their numbers apart
numbers = itertools.count(os.getpid() * 97)


def free_port(host="127.0.0.1"):
    """a free port that the system hands to nobody else before it is used. It gives out ports from 32768
    (Linux) or 49152 (macOS, Windows) up, so one picked by binding port 0 can go to someone else once it
    is let go: it went to the model server of the same test. The Rust suite, which may run beside a
    script, takes its ports from 20000 up, and fetch refuses port 10080"""
    for number in itertools.islice(numbers, 9000):
        port = 11000 + number % 9000
        with socket.socket() as probe:
            try:
                probe.bind((host, port))
            except OSError:
                continue
        return port
    raise OSError(f"no free port on {host}")
