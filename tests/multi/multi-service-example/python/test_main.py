"""A minimal test, exercising `encore test`'s derived `uv run pytest` command.

The service's endpoints need daemon-provisioned infrastructure to respond, so
this only smoke-tests that the app module imports (which initializes the Encore
runtime in test mode).
"""

def test_app_imports() -> None:
    import main

    assert main.app.title is not None
