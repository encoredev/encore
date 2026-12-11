"""Public secret handles read the runtime by name, as strings."""

from types import SimpleNamespace
from typing import Any
from unittest.mock import Mock

import pytest

from encore import secrets


@pytest.fixture
def secret_runtime(monkeypatch):
    runtime = SimpleNamespace(
        secret=Mock(return_value=SimpleNamespace(get_bytes=lambda: b"value")),
        unset_secrets_read_empty=Mock(return_value=True),
    )
    monkeypatch.setattr(secrets, "runtime", lambda: runtime)
    return runtime


@pytest.mark.parametrize("scope", ["service", "shared", "global"])
def test_every_scope_reads_the_secret_by_name(secret_runtime, scope):
    # A secret name has one scope across the app.
    assert secrets.Secret[str]("ApiKey", scope=scope).value == "value"
    secret_runtime.secret.assert_called_with("ApiKey")


@pytest.mark.parametrize("scope", ["service", "shared", "global"])
def test_a_description_documents_the_secret_without_changing_it(secret_runtime, scope):
    # Read by the parser into the app's metadata; the runtime ignores it.
    described = secrets.Secret[str](
        "ApiKey", scope=scope, description="Issued by Acme Pay."
    )
    assert described.value == "value"
    secret_runtime.secret.assert_called_with("ApiKey")
    with pytest.raises(TypeError):
        secrets.Secret[str]("ApiKey", "Issued by Acme Pay.")  # ty: ignore[too-many-positional-arguments]


def test_the_scope_defaults_to_the_services_own(secret_runtime):
    assert secrets.Secret[str]("ApiKey").value == "value"


def test_an_unknown_scope_is_a_value_error(secret_runtime):
    scope: Any = "app"
    with pytest.raises(ValueError, match="'app'"):
        secrets.Secret[str]("ApiKey", scope=scope)


def test_reading_requires_the_type_argument(secret_runtime):
    with pytest.raises(TypeError):
        _ = secrets.Secret("ApiKey").value


@pytest.mark.parametrize("value_type", [bytes, int, dict])
def test_a_secret_holds_a_str_alone(value_type):
    kind: Any = secrets.Secret
    with pytest.raises(TypeError, match=f"not Secret\\[{value_type.__name__}\\]"):
        kind[value_type]


def test_a_missing_secret_reads_as_empty_locally(secret_runtime):
    # Locally a secret lacks a value until it is set, so a read does not fail.
    secret_runtime.secret.return_value = None
    assert secrets.Secret[str]("ApiKey").value == ""


def test_a_missing_secret_is_a_key_error_outside_local(secret_runtime):
    # Anywhere else a deploy gives each service every secret it uses.
    secret_runtime.secret.return_value = None
    secret_runtime.unset_secrets_read_empty.return_value = False
    with pytest.raises(KeyError, match='secret "ApiKey" is not set'):
        _ = secrets.Secret[str]("ApiKey").value


def test_invalid_utf8_is_a_decode_error(secret_runtime):
    secret_runtime.secret.return_value = SimpleNamespace(get_bytes=lambda: b"\xff")
    with pytest.raises(UnicodeDecodeError):
        _ = secrets.Secret[str]("ApiKey").value


def test_a_named_shared_secret_reads_by_name(secret_runtime):
    secret = secrets.Secret[str].named("SupportEmail")
    assert isinstance(secret, secrets.Secret)
    assert secret.name == "SupportEmail"
    assert secret.value == "value"
    secret_runtime.secret.assert_called_with("SupportEmail")


def test_a_named_shared_secret_requires_the_type_argument(secret_runtime):
    with pytest.raises(TypeError):
        _ = secrets.Secret.named("SupportEmail").value


def test_a_subscripted_secret_still_declares(secret_runtime):
    alias = secrets.Secret[str]
    assert alias == secrets.Secret[str]
    assert alias("ApiKey").value == "value"


def test_the_repr_never_shows_the_value(secret_runtime):
    assert "value" not in repr(secrets.Secret[str]("ApiKey"))


def test_optional_secret_reads_value_when_set(secret_runtime):
    opt = secrets.OptionalSecret[str](
        "OptKey", scope="shared", required_in="production"
    )
    assert opt.name == "OptKey"
    assert opt.value == "value"
    assert "value" not in repr(opt)


def test_optional_secret_reads_none_when_unset_locally_and_deployed(secret_runtime):
    secret_runtime.secret.return_value = None
    assert secrets.OptionalSecret[str]("OptKey").value is None

    secret_runtime.unset_secrets_read_empty.return_value = False
    assert secrets.OptionalSecret[str]("OptKey").value is None


def test_optional_secret_named_reads_by_name(secret_runtime):
    opt = secrets.OptionalSecret[str].named("SharedOpt")
    assert isinstance(opt, secrets.OptionalSecret)
    assert opt.name == "SharedOpt"
    assert opt.value == "value"
    secret_runtime.secret.assert_called_with("SharedOpt")


def test_optional_secret_requires_type_argument(secret_runtime):
    with pytest.raises(TypeError):
        _ = secrets.OptionalSecret("OptKey").value
