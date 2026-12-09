"""Code the app's services share, outside any service's directory, in a
directory whose name has a space."""


def greet(name: str) -> str:
    """A greeting for name."""
    return f"Hello, {name}!"
