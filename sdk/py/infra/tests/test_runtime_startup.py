"""Verify import-time initialization using the real native runtime."""

import os
import subprocess
import sys


def test_import_initializes_shared_runtime() -> None:
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            """
import encore
from encore import storage
from encore.storage import objects
import encore.storage.objects as object_storage
from encore.storage.objects import Bucket
assert encore.storage.objects is storage.objects is objects is object_storage
assert Bucket is objects.Bucket
from concurrent.futures import ThreadPoolExecutor
from encore.internal.runtime import _native, _runtime, runtime
assert isinstance(_runtime, _native.Runtime)
with ThreadPoolExecutor(max_workers=8) as pool:
    handles = list(pool.map(lambda _: runtime(), range(32)))
assert all(handle is _runtime for handle in handles)
# Resource declarations defer handle lookup despite the eager runtime.
bucket = encore.storage.objects.Bucket("test-bucket")
assert bucket._handle._app._value is None
assert isinstance(bucket._impl, _native.Bucket)
assert bucket._impl is bucket._impl
database = encore.storage.postgres.Database("test-db")
assert database._handle._app._value is None
assert isinstance(database._handle.get(), _native.PostgresHandle)
assert database._handle.get() is database._handle.get()
assert encore.pubsub.Topic("events")._handle._value is None
for resource in [encore.secrets.Secret[str]("ApiKey"), encore.secrets.Secret[str]("SharedKey", scope="shared"), encore.secrets.Secret[str]("GlobalKey", scope="global")]:
    assert resource._handle._value is None

""",
        ],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 0, result.stderr


def test_invalid_configuration_fails_during_import() -> None:
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("ENCORE_")
    }
    env["ENCORE_RUNTIME_CONFIG"] = "not-a-valid-runtime-config"
    result = subprocess.run(
        [sys.executable, "-c", "import encore; print('application started')"],
        env=env,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode != 0
    assert "failed to initialize the Encore runtime" in result.stderr
    assert "application started" not in result.stdout
