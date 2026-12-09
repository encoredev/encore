"""Check native command encoding against an independent RESP server.

The emulator does not implement RedisJSON or every Redis command. This checks
those bindings' wire contracts without claiming to test server implementations.
"""

import os
import pickle
import socketserver
import subprocess
import sys
import threading
import time

from encore.internal.runtime import _native
from runtime_config import runtime_config


def resp(value):
    if value is None:
        return b"$-1\r\n"
    if isinstance(value, int):
        return f":{value}\r\n".encode()
    if isinstance(value, bytes):
        return f"${len(value)}\r\n".encode() + value + b"\r\n"
    if isinstance(value, list):
        return f"*{len(value)}\r\n".encode() + b"".join(map(resp, value))
    raise TypeError(value)


def cases():
    # method, positional args, keyword args, wire arguments, reply, Python result
    result = []

    def case(method, args, kwargs, wire, reply, expected):
        result.append((method, args, kwargs, wire, reply, expected))

    case(
        "json_get",
        ["doc"],
        {"paths": ["$.a", "$.b"]},
        [b"JSON.GET", b"wire/doc", b"$.a", b"$.b"],
        b'{"a":1}',
        b'{"a":1}',
    )
    case(
        "json_mget",
        [["a", "b"], "$"],
        {},
        [b"JSON.MGET", b"wire/a", b"wire/b", b"$"],
        [b"[1]", None],
        [b"[1]", None],
    )
    for name, reply in [
        ("type", [b"object"]),
        ("strlen", [3, None]),
        ("objkeys", [[b"a", b"b"]]),
        ("objlen", [2]),
        ("arrlen", [3]),
        ("delete", 1),
        ("forget", 1),
        ("clear", 1),
        ("toggle", [1, 0, None]),
    ]:
        command = "DEL" if name == "delete" else name.upper()
        case(
            f"json_{name}",
            ["doc"],
            {},
            [f"JSON.{command}".encode(), b"wire/doc", b"$"],
            reply,
            reply,
        )
    case(
        "json_set",
        ["doc", "$", '{"a":1}'],
        {"condition": "NX"},
        [b"JSON.SET", b"wire/doc", b"$", b'{"a":1}', b"NX"],
        b"OK",
        b"OK",
    )
    case(
        "json_mset",
        [[("a", "$", "1"), ("b", "$.x", "2")]],
        {},
        [b"JSON.MSET", b"wire/a", b"$", b"1", b"wire/b", b"$.x", b"2"],
        b"OK",
        None,
    )
    for name in ["numincrby", "nummultby"]:
        case(
            f"json_{name}",
            ["doc", "$.a", 2.5],
            {},
            [f"JSON.{name.upper()}".encode(), b"wire/doc", b"$.a", b"2.5"],
            b"[5]",
            b"[5]",
        )
    case(
        "json_strappend",
        ["doc", "$", '"hello"'],
        {},
        [b"JSON.STRAPPEND", b"wire/doc", b"$", b'"hello"'],
        [5],
        [5],
    )
    case(
        "json_arrappend",
        ["doc", "$", ["1", '"x"']],
        {},
        [b"JSON.ARRAPPEND", b"wire/doc", b"$", b"1", b'"x"'],
        [2],
        [2],
    )
    case(
        "json_arrinsert",
        ["doc", "$", 0, ["1", "2"]],
        {},
        [b"JSON.ARRINSERT", b"wire/doc", b"$", b"0", b"1", b"2"],
        [2],
        [2],
    )
    case(
        "json_arrindex",
        ["doc", "$", '"x"'],
        {"start": 1, "stop": 3},
        [b"JSON.ARRINDEX", b"wire/doc", b"$", b'"x"', b"1", b"3"],
        [2],
        [2],
    )
    case(
        "json_arrpop",
        ["doc"],
        {},
        [b"JSON.ARRPOP", b"wire/doc", b"$", b"-1"],
        [b'"x"', None],
        [b'"x"', None],
    )
    case(
        "json_arrtrim",
        ["doc", "$", 1, 2],
        {},
        [b"JSON.ARRTRIM", b"wire/doc", b"$", b"1", b"2"],
        [2],
        [2],
    )
    case(
        "json_merge",
        ["doc", "$", '{"b":2}'],
        {},
        [b"JSON.MERGE", b"wire/doc", b"$", b'{"b":2}'],
        b"OK",
        b"OK",
    )
    case(
        "generic_scan",
        [0],
        {"pattern": "user:*", "count": 10},
        [b"SCAN", b"0", b"MATCH", b"wire/user:*", b"COUNT", b"10"],
        [b"4", [b"wire/user:1"]],
        (4, [b"user:1"]),
    )
    case(
        "set_sscan",
        ["set", 0],
        {},
        [b"SSCAN", b"wire/set", b"0"],
        [b"0", [b"wire/member"]],
        (0, [b"wire/member"]),
    )
    case(
        "string_mset",
        [[("a", b"hello"), ("b", b"world")]],
        {},
        [b"MSET", b"wire/a", b"hello", b"wire/b", b"world"],
        b"OK",
        None,
    )
    case(
        "generic_copy",
        ["a", "b"],
        {"replace": True},
        [b"COPY", b"wire/a", b"wire/b", b"REPLACE"],
        1,
        True,
    )
    case(
        "bitmap_bitop",
        ["OR", "out", ["a", "b"]],
        {},
        [b"BITOP", b"OR", b"wire/out", b"wire/a", b"wire/b"],
        3,
        3,
    )
    case(
        "sorted_set_zunionstore",
        ["out", ["a", "b"]],
        {"weights": [2.0, 3.0], "aggregate": "MAX"},
        [
            b"ZUNIONSTORE",
            b"wire/out",
            b"2",
            b"wire/a",
            b"wire/b",
            b"WEIGHTS",
            b"2",
            b"3",
            b"AGGREGATE",
            b"MAX",
        ],
        2,
        2,
    )
    case(
        "sorted_set_zrandmember",
        ["z"],
        {"count": 1, "withscores": True},
        [b"ZRANDMEMBER", b"wire/z", b"1", b"WITHSCORES"],
        [b"a", b"2.5"],
        [(b"a", 2.5)],
    )
    case(
        "geo_geohash",
        ["geo", [b"member"]],
        {},
        [b"GEOHASH", b"wire/geo", b"member"],
        [b"sqc8b49rny0"],
        [b"sqc8b49rny0"],
    )
    case(
        "geo_geosearch",
        ["geo"],
        {"member": b"member", "radius": 10.0, "unit": "km", "withdist": True},
        [
            b"GEOSEARCH",
            b"wire/geo",
            b"FROMMEMBER",
            b"member",
            b"BYRADIUS",
            b"10",
            b"km",
            b"WITHDIST",
        ],
        [[b"member", b"0"]],
        [[b"member", b"0"]],
    )
    case(
        "geo_geosearchstore",
        ["out", "geo"],
        {
            "longitude": 1.0,
            "latitude": 2.0,
            "width": 3.0,
            "height": 4.0,
            "storedist": True,
        },
        [
            b"GEOSEARCHSTORE",
            b"wire/out",
            b"wire/geo",
            b"FROMLONLAT",
            b"1",
            b"2",
            b"BYBOX",
            b"3",
            b"4",
            b"m",
            b"STOREDIST",
        ],
        1,
        1,
    )
    case(
        "geo_georadius",
        ["geo", 1.0, 2.0, 3.0],
        {"store": "out"},
        [b"GEORADIUS", b"wire/geo", b"1", b"2", b"3", b"m", b"STORE", b"wire/out"],
        1,
        1,
    )
    case(
        "stream_xread",
        [[("stream", "0-0")]],
        {},
        [b"XREAD", b"STREAMS", b"wire/stream", b"0-0"],
        [[b"wire/stream", [[b"1-0", [b"wire/field", b"value"]]]]],
        [[b"stream", [[b"1-0", [b"wire/field", b"value"]]]]],
    )
    case(
        "stream_xreadgroup",
        ["group", "consumer", [("stream", ">")]],
        {"noack": True, "count": 1},
        [
            b"XREADGROUP",
            b"GROUP",
            b"group",
            b"consumer",
            b"COUNT",
            b"1",
            b"NOACK",
            b"STREAMS",
            b"wire/stream",
            b">",
        ],
        [[b"wire/stream", []]],
        [[b"stream", []]],
    )
    case(
        "stream_xgroup_create",
        ["stream", "group"],
        {"mkstream": True},
        [b"XGROUP", b"CREATE", b"wire/stream", b"group", b"$", b"MKSTREAM"],
        b"OK",
        None,
    )
    case(
        "pubsub_publish",
        ["channel", b"hello"],
        {},
        [b"PUBLISH", b"wire/channel", b"hello"],
        1,
        1,
    )
    for grouped in (False, True):
        for reply in (None, [[b"wire/stream", [[b"1-0", [b"field", b"value"]]]]]):
            method = "stream_xreadgroup" if grouped else "stream_xread"
            args = ["group", "consumer"] if grouped else []
            args.append([("stream", ">" if grouped else "0-0")])
            wire = (
                [b"XREADGROUP", b"GROUP", b"group", b"consumer"]
                if grouped
                else [b"XREAD"]
            )
            wire += [b"BLOCK", b"1", b"STREAMS", b"wire/stream"]
            wire.append(b">" if grouped else b"0-0")
            expected = (
                None
                if reply is None
                else [[b"stream", [[b"1-0", [b"field", b"value"]]]]]
            )
            case(method, args, {"block_ms": 1}, wire, reply, expected)
    # Both blocking commands must survive the client's default 500 ms timeout,
    # whether Redis waits indefinitely or has its own finite BLOCK duration.
    for grouped in (False, True):
        for block_ms in (0, 1000):
            method = "stream_xreadgroup" if grouped else "stream_xread"
            args = ["group", "consumer"] if grouped else []
            args.append([("delayed", ">" if grouped else "$")])
            wire = (
                [b"XREADGROUP", b"GROUP", b"group", b"consumer"]
                if grouped
                else [b"XREAD"]
            )
            wire += [b"BLOCK", str(block_ms).encode(), b"STREAMS", b"wire/delayed"]
            wire.append(b">" if grouped else b"$")
            reply = [[b"wire/delayed", [[b"1-0", [b"field", b"value"]]]]]
            expected = [[b"delayed", [[b"1-0", [b"field", b"value"]]]]]
            case(method, args, {"block_ms": block_ms}, wire, reply, expected)
    for command in ("geohash", "geopos"):
        case(
            f"geo_{command}",
            ["places", []],
            {},
            [command.upper().encode(), b"wire/places"],
            [],
            [],
        )
    return result


def test_command_protocol_and_prefixes():
    scenarios = cases()
    failures = []
    received = []

    class Handler(socketserver.StreamRequestHandler):
        def handle(self):
            while line := self.rfile.readline():
                assert line.startswith(b"*")
                args = []
                for _ in range(int(line[1:])):
                    size = self.rfile.readline()
                    assert size.startswith(b"$")
                    args.append(self.rfile.read(int(size[1:])))
                    assert self.rfile.read(2) == b"\r\n"
                if args[0] == b"CLIENT":
                    self.wfile.write(b"+OK\r\n")
                elif args[0] == b"PING":
                    self.wfile.write(b"+PONG\r\n")
                else:
                    index = len(received)
                    received.append(args)
                    if index >= len(scenarios) or args != scenarios[index][3]:
                        failures.append((index, args))
                        self.wfile.write(b"-ERR unexpected command\r\n")
                    else:
                        if b"wire/delayed" in args:
                            time.sleep(0.75)
                        self.wfile.write(resp(scenarios[index][4]))

    class Server(socketserver.ThreadingTCPServer):
        daemon_threads = True

    with Server(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            env = dict(os.environ)
            env["ENCORE_RUNTIME_CONFIG"] = runtime_config(
                redis_host=f"127.0.0.1:{server.server_address[1]}"
            )
            env["ENCORE_PYTHON_RUNTIME_LIB"] = _native.__file__
            child = subprocess.run(
                [
                    sys.executable,
                    "-c",
                    """
import asyncio, pickle, sys
from encore.internal.runtime import runtime
scenarios = pickle.loads(sys.stdin.buffer.read())
async def main():
    db = runtime().redis_database("wire")
    for method, args, kwargs, wire, reply, expected in scenarios:
        actual = await getattr(db, method)(*args, **kwargs)
        assert actual == expected, (method, actual, expected)
asyncio.run(main())
""",
                ],
                input=pickle.dumps(scenarios),
                env=env,
                capture_output=True,
                timeout=30,
            )
            assert not failures, failures
            assert child.returncode == 0, child.stderr.decode()
            assert len(received) == len(scenarios)
        finally:
            server.shutdown()
            thread.join(timeout=2)


def test_cancelled_blocking_reads_close_connections():
    """Cancellation closes blocked sockets without poisoning the command pool."""
    started = threading.Event()
    closed = threading.Event()
    failures = []

    class Handler(socketserver.StreamRequestHandler):
        def handle(self):
            while line := self.rfile.readline():
                assert line.startswith(b"*")
                args = []
                for _ in range(int(line[1:])):
                    size = self.rfile.readline()
                    args.append(self.rfile.read(int(size[1:])))
                    assert self.rfile.read(2) == b"\r\n"
                command = args[0]
                if command == b"CLIENT":
                    self.wfile.write(b"+OK\r\n")
                elif command == b"PING":
                    self.wfile.write(b"+PONG\r\n")
                elif command == b"GET":
                    if args[1] == b"wire/started":
                        self.wfile.write(resp(b"yes" if started.is_set() else b"no"))
                    elif args[1] == b"wire/closed":
                        self.wfile.write(resp(b"yes" if closed.is_set() else b"no"))
                    elif args[1] == b"wire/reset":
                        started.clear()
                        closed.clear()
                        self.wfile.write(resp(b"OK"))
                    else:
                        failures.append(args)
                        self.wfile.write(b"-ERR unexpected key\r\n")
                elif command in (b"XREAD", b"XREADGROUP"):
                    assert b"BLOCK" in args
                    assert args[-3:-1] == [b"STREAMS", b"wire/events"]
                    assert args[-1] == (b">" if command == b"XREADGROUP" else b"$")
                    started.set()
                    # Do not reply: emulate Redis holding a BLOCK command open.
                    # A reused socket would send PING/GET here instead of EOF.
                    extra = self.rfile.read(1)
                    if extra:
                        failures.append(("blocked connection was reused", extra))
                    else:
                        closed.set()
                    return
                else:
                    failures.append(args)
                    self.wfile.write(b"-ERR unexpected command\r\n")

    class Server(socketserver.ThreadingTCPServer):
        daemon_threads = True

    with Server(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            env = dict(os.environ)
            env["ENCORE_RUNTIME_CONFIG"] = runtime_config(
                redis_host=f"127.0.0.1:{server.server_address[1]}"
            )
            env["ENCORE_PYTHON_RUNTIME_LIB"] = _native.__file__
            child = subprocess.run(
                [
                    sys.executable,
                    "-c",
                    """
import asyncio
from encore.storage.redis import Database

async def main():
    db = Database("wire")
    async def wait_for(key):
        while await db.string.get(key) != b"yes":
            await asyncio.sleep(0.01)
    for grouped in (False, True):
        for block_ms in (0, 10000):
            await db.string.get("reset")
            streams = [("events", ">" if grouped else "$")]
            read = (db.stream.xreadgroup("group", "consumer", *streams,
                                          block_ms=block_ms) if grouped else
                    db.stream.xread(*streams, block_ms=block_ms))
            task = asyncio.create_task(read)
            try:
                # Also verifies pooled commands work while the read is blocked.
                await asyncio.wait_for(wait_for("started"), 3)
                await asyncio.sleep(0.75)
                assert not task.done(), "blocking read ended before cancellation"
            finally:
                task.cancel()
                try:
                    await task
                except asyncio.CancelledError:
                    pass
            await asyncio.wait_for(wait_for("closed"), 3)
asyncio.run(main())
""",
                ],
                env=env,
                capture_output=True,
                timeout=30,
            )
            assert not failures, failures
            assert child.returncode == 0, child.stderr.decode()
        finally:
            server.shutdown()
            thread.join(timeout=2)
