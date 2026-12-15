"""Exercise service lookup through the real native runtime configuration."""

import os
import subprocess
import sys
import textwrap

from runtime_config import runtime_config


def test_service() -> None:
    env = os.environ.copy()
    env.pop("ENCORE_TEST", None)
    env.pop("ENCORE_EXEC", None)
    env["ENCORE_RUNTIME_CONFIG"] = runtime_config(
        services={
            "orders": "http://127.0.0.1:4000/orders",
            "root": "http://127.0.0.1:4000",
            "slash": "https://example.com/prefix/",
            "query": "https://example.com/prefix?key=value#fragment",
        }
    )
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            textwrap.dedent("""\
                from encore import env
                from encore.clients import _propagate
                from encore.env import ServiceMeta

                orders = env.service("orders")
                assert orders == ServiceMeta(
                    name="orders", url="http://127.0.0.1:4000/orders"
                ), orders
                assert _propagate.is_service(orders.url + "/123")
                assert env.service(name="orders") is orders
                class ServiceName(str):
                    __hash__ = None

                assert env.service(ServiceName("orders")) == orders
                assert not _propagate.is_service("https://example.com/prefix")
                assert env.service(name="root").url == "http://127.0.0.1:4000"
                assert env.service("slash").url == "https://example.com/prefix"
                assert (
                    env.service("query").url
                    == "https://example.com/prefix?key=value#fragment"
                )
                try:
                    env.service("missing")
                except RuntimeError as exc:
                    assert str(exc) == "encore: unknown service 'missing'"
                else:
                    raise AssertionError("unknown service did not raise")
                """),
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr
