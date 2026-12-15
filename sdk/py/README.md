# Encore Cloud SDK for Python

The Python SDK is published on [PyPI as `encore-dev`](https://pypi.org/project/encore-dev/)
and imported as `encore`. It provides infrastructure resources for Python
applications: SQL databases, Pub/Sub, object storage, Redis, cron jobs, metrics,
and secrets.

Requires Python 3.9 or later. Install the package, allowing prerelease versions:

```sh
python -m pip install --pre encore-dev
```

Or add it to a uv project:

```sh
uv add --prerelease=allow encore-dev
```

Run your application with `encore run` to provide the runtime and configuration
required by the SDK.

See the [package documentation](infra/README.md) for resource declarations,
API usage, and application lifecycle guidance.
