# Encore Cloud SDK for Python

The Python SDK is published on [PyPI as `encore-dev`](https://pypi.org/project/encore-dev/)
and imported as `encore`. It provides infrastructure resources for Python
applications: SQL databases, Pub/Sub, object storage, Redis, cron jobs, metrics,
and secrets.

Requires Python 3.9 or later and the [Encore CLI](https://encore.dev/docs/quick-start).
Install the SDK version that matches the CLI's runtime.

**pip**

```sh
python -m pip install "encore-dev==$(encore version)"
```

**uv**

```sh
uv add "encore-dev==$(encore version)"
```

Run your application with `encore run` to provide the runtime and configuration
required by the SDK.

See the [package documentation](infra/README.md) for resource declarations,
API usage, and application lifecycle guidance.
