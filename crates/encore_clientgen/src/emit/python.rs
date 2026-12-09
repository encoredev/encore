//! Python emission conventions shared by the three spec backends: file
//! header (module docstring form), the imports of the Encore SDK, the
//! `AsyncClient` shell (its `__init__`, closing, and the module's default
//! client), the error handling of the httpx-based clients, the
//! names a module reserves, and class-name composition. Also the
//! `__init__.py` of a service's package, which imports its modules lazily.

use crate::{Context, SpecKind};

use super::{CodeWriter, pascal, py_ident, write_py_doc};

/// Module-level names every generated module uses besides its imports: the
/// builtins its code calls, `AsyncClient`, and `Client`, kept free for a sync
/// client. A spec name allocated in a module's pool never shadows them.
pub(crate) const RESERVED: &[&str] = &[
    "AsyncClient",
    "Client",
    "ErrCode",
    "Any",
    // Builtins the generated code calls.
    "bool",
    "bytes",
    "dict",
    "float",
    "int",
    "isinstance",
    "list",
    "max",
    "str",
    "super",
    "BaseException",
    "RuntimeError",
    "StopIteration",
    "ValueError",
];

/// The names `AsyncClient` itself defines, which an operation's method must
/// not take.
pub(crate) const CLIENT_MEMBERS: &[&str] = &["aclose"];

/// A Python class name for a spec-declared type: PascalCase first, then
/// keyword-escaped (the reverse order would strip the escape again).
pub(crate) fn class_ident(name: &str) -> String {
    py_ident(&pascal(name))
}

/// Writes the standard file prologue: the DO-NOT-EDIT line, a module
/// docstring holding `doc` plus a uniform `Requires:` line, and
/// `from __future__ import annotations`. Imports follow at the call site.
pub(crate) fn write_file_header(w: &mut CodeWriter, cx: &Context<'_>, doc: &str, requires: &str) {
    w.line(format!("# {}", cx.header));
    write_py_doc(w, &format!("{doc}\n\nRequires: {requires}."));
    w.blank();
    w.line("from __future__ import annotations");
    w.blank();
}

/// The `Requires:` line of a module of `kind`: what it needs installed
/// besides the Encore SDK, and how to install it.
pub(crate) fn requires(kind: SpecKind) -> &'static str {
    match kind {
        SpecKind::OpenApi | SpecKind::GraphQl | SpecKind::Encore => {
            "httpx (pip install 'encore-dev[httpx]')"
        }
        SpecKind::Grpc => "connectrpc 0.13 and protobuf-py 0.7 (pip install 'encore-dev[grpc]')",
    }
}

/// Writes the imports of the Encore SDK. The SDK is the CLI's own version,
/// which `encore run`, `test` and `build` keep it at, so it has
/// `encore.internal.clients`.
pub(crate) fn write_sdk_imports(w: &mut CodeWriter) {
    w.line("from encore.internal import clients as _clients");
    w.line("from encore import env as _env");
    w.line("from encore.errs import ErrCode");
    w.blank();
}

/// Writes the `__init__` of an `AsyncClient` with its settings; `doc`
/// describes the `http_client` it takes, and an httpx-based one also takes
/// a `transport`. The settings are only kept: the base URL is looked up on
/// the first call, so a module-level client imports where the service is
/// unknown, as under `encore test`. `extra` writes the rest of the body.
pub(crate) fn write_client_init(
    w: &mut CodeWriter,
    http_client_type: &str,
    http_client_doc: &str,
    extra: impl FnOnce(&mut CodeWriter),
) {
    let httpx = http_client_type == "httpx.AsyncClient";
    w.open("def __init__(");
    w.line("self,");
    w.line("base_url: str | None = None,");
    w.line("*,");
    w.line("timeout: float | None = None,");
    w.line("headers: Mapping[str, str] | None = None,");
    w.line(format!("http_client: {http_client_type} | None = None,"));
    if httpx {
        w.line("transport: httpx.AsyncBaseTransport | None = None,");
    }
    w.close(") -> None:");
    w.with_indent(|w| {
        let transport_doc = if httpx {
            "\n    transport: An httpx transport to send the calls through, as a\n        \
             retrying or instrumented one, under the SDK's, which adds their\n        \
             Request Context. The client closes the connections it opens."
        } else {
            ""
        };
        write_py_doc(
            w,
            &format!(
                "Make a client with its own settings; each one left out keeps the default.\n\
                 \n\
                 Args:\n    \
                 base_url: The service's base URL. Defaults to the one Encore gives\n        \
                 it, looked up on the first call.\n    \
                 timeout: How long a call may take, in seconds, unless it sets its\n        \
                 own. Defaults to no limit.\n    \
                 headers: Headers sent with every call, under those it sets.\n    \
                 http_client: {http_client_doc}{transport_doc}"
            ),
        );
        if httpx {
            w.line("if http_client is not None and transport is not None:");
            w.line("    raise ValueError(\"an AsyncClient takes an http_client or a transport, not both\")");
        }
        w.line("self._base_url = base_url.rstrip(\"/\") if base_url is not None else None");
        w.line("self._timeout = timeout");
        w.line("self._headers = dict(headers) if headers is not None else {}");
        w.line("self._http_client = http_client");
        if httpx {
            w.line("self._transport = transport");
            w.line("self._own_http: httpx.AsyncClient | None = None");
        }
        w.line("self._closed = False");
        extra(w);
    });
    w.blank();
}

/// Writes `AsyncClient`'s `async with` support and `aclose`, which close the
/// client and never the connections it shares; `owns_http` closes the httpx
/// client it made over a transport of the caller's.
pub(crate) fn write_client_close(w: &mut CodeWriter, owns_http: bool) {
    w.line("async def __aenter__(self) -> AsyncClient:");
    w.line("    return self");
    w.blank();
    w.line("async def __aexit__(self, *exc_info: Any) -> None:");
    w.line("    await self.aclose()");
    w.blank();
    w.open("async def aclose(self) -> None:");
    write_py_doc(
        w,
        if owns_http {
            "Close the client: calling with it again raises.\n\
             \n\
             The connections it shares stay open for other clients, as does an\n\
             http_client it was given; those it opened over a transport it was\n\
             given close."
        } else {
            "Close the client: calling with it again raises.\n\
             \n\
             The connections it used stay open for other clients, as does an\n\
             http_client it was given."
        },
    );
    w.line("self._closed = True");
    if owns_http {
        w.line("if self._own_http is not None:");
        w.line("    await self._own_http.aclose()");
    }
    w.close("");
    w.line("def _check_open(self) -> None:");
    w.with_indent(|w| {
        w.line("if self._closed:");
        w.with_indent(|w| {
            w.line("raise RuntimeError(\"Cannot send a request, as the client has been closed.\")")
        });
    });
    w.blank();
}

/// Writes the base URL lookup of `AsyncClient`: its own, or the service's,
/// looked up on the first call, which raises, as `encore.env.service` does,
/// when the runtime knows no such service. `encore.env.service` takes a
/// literal, as Encore reads the dependency from it.
pub(crate) fn write_client_base_url(w: &mut CodeWriter, cx: &Context<'_>) {
    w.line("def _base(self) -> str:");
    w.with_indent(|w| {
        w.line("if self._base_url is None:");
        w.with_indent(|w| {
            w.line(format!(
                "self._base_url = _env.service({:?}).url",
                cx.service_name
            ));
        });
        w.line("return self._base_url");
    });
    w.blank();
}

/// Writes the module's default client, which its functions call with,
/// made on the first call.
pub(crate) fn write_default_client(w: &mut CodeWriter) {
    w.line("_default: AsyncClient | None = None");
    w.blank();
    w.blank();
    w.line("def _default_client() -> AsyncClient:");
    w.with_indent(|w| {
        w.line("global _default");
        w.line("if _default is None:");
        w.line("    _default = AsyncClient()");
        w.line("return _default");
    });
    w.blank();
    w.blank();
}

/// Writes the error handling of an httpx-based client: the `CallError` an
/// error answer means, from Encore's `{"code", "message"}` body or else its
/// HTTP status (as Encore's Go SDK reads one, and 502 as unavailable: what
/// Encore's proxy and gateway answer when the service can't be reached), and
/// the one a call that got no answer raises.
pub(crate) fn write_http_errors(w: &mut CodeWriter) {
    w.line("# The Encore error code an error answer without Encore's error body means.");
    w.open("_STATUS_CODES = {");
    for (status, code) in [
        (400, "INVALID_ARGUMENT"),
        (401, "UNAUTHENTICATED"),
        (403, "PERMISSION_DENIED"),
        (404, "NOT_FOUND"),
        (408, "DEADLINE_EXCEEDED"),
        (409, "ALREADY_EXISTS"),
        (429, "RESOURCE_EXHAUSTED"),
        (499, "CANCELED"),
        (500, "INTERNAL"),
        (501, "UNIMPLEMENTED"),
        (502, "UNAVAILABLE"),
        (503, "UNAVAILABLE"),
        (504, "DEADLINE_EXCEEDED"),
    ] {
        w.line(format!("{status}: ErrCode.{code},"));
    }
    w.close("}");
    w.blank();
    w.blank();
    w.line("def _call_error(response: httpx.Response) -> _clients.CallError:");
    w.line(
        r#"    """The error an error answer means."""
    code, message = None, None
    try:
        body = response.json()
    except ValueError:
        body = None
    if isinstance(body, dict) and isinstance(body.get("code"), str):
        try:
            code = ErrCode(body["code"].lower())
        except ValueError:
            pass
        if isinstance(body.get("message"), str):
            message = body["message"]
    if code is None:
        code = _STATUS_CODES.get(response.status_code, ErrCode.UNKNOWN)
    if message is None:
        message = response.text or response.reason_phrase
    status = response.status_code if response.status_code >= 400 else None
    return _clients.CallError(code, message, status)"#,
    );
    w.blank();
    w.blank();
    w.open(
        "def _no_answer(method: str, url: str, error: httpx.RequestError) -> _clients.CallError:",
    );
    w.line("\"\"\"The error a call that got no answer raises.\"\"\"");
    w.line("code = ErrCode.DEADLINE_EXCEEDED if isinstance(error, httpx.TimeoutException) else ErrCode.UNAVAILABLE");
    w.line("return _clients.CallError(code, f\"{method} {url}: {str(error) or type(error).__name__}\", 0)");
    w.close("");
    w.blank();
}

/// The options every call takes, after its own arguments: a timeout,
/// headers, and an optional ResponseInfo. An operation's parameters are named around them.
pub(crate) const CALL_OPTIONS: [&str; 3] = ["timeout", "headers", "response_info"];

/// The parameters of [`CALL_OPTIONS`], keyword-only. A `timeout` left out is
/// the client's, which `None` is not: that is no limit.
pub(crate) const CALL_OPTION_PARAMS: [&str; 3] = [
    "timeout: float | None | _clients.ClientDefault = _clients.CLIENT_DEFAULT",
    "headers: Mapping[str, str] | None = None",
    "response_info: _clients.ResponseInfo | None = None",
];

/// The arguments a module's function passes [`CALL_OPTIONS`] on with.
pub(crate) const CALL_OPTION_ARGS: [&str; 3] = [
    "timeout=timeout",
    "headers=headers",
    "response_info=response_info",
];

/// What a module's docstring says of [`CALL_OPTIONS`].
pub(crate) const CALL_OPTIONS_DOC: &str = "Every call also takes a timeout, in seconds, headers of its own, and an optional response_info.";

/// Writes `AsyncClient._http`, the httpx client a call is sent with: the
/// one it was given, else one it makes over the transport it was given,
/// under the SDK's, else the one the SDK shares on the running loop.
pub(crate) fn write_http_client(w: &mut CodeWriter) {
    w.open("def _http(self) -> httpx.AsyncClient:");
    w.open("if self._http_client is not None:");
    w.line("return self._http_client");
    w.close("if self._transport is None:");
    w.line("    return _clients.httpx_client()");
    w.open("if self._own_http is None:");
    w.line("self._own_http = _clients.httpx_client_over(self._transport)");
    w.close("return self._own_http");
    w.close("");
}

/// Writes `AsyncClient._request`, which an httpx-based client sends each
/// request with: through the httpx client it was given, else the one the SDK
/// shares on the running loop, and with the call's timeout, else the
/// client's, as a limit on the whole call. httpx's own timeouts limit each
/// read and write, which a slow answer can pass one at a time; they get the
/// same value. With no timeout set at all, a given client keeps its own.
pub(crate) fn write_http_request(w: &mut CodeWriter) {
    w.open("async def _request(");
    w.line("self,");
    w.line("method: str,");
    w.line("url: str,");
    w.line("timeout: float | None | _clients.ClientDefault,");
    w.line("**kwargs: Any,");
    w.close(") -> httpx.Response:");
    w.with_indent(|w| {
        w.line("http = self._http()");
        w.line("limit: Any = timeout");
        w.open("if isinstance(timeout, _clients.ClientDefault):");
        w.line("timeout = self._timeout");
        w.line("limit = timeout if timeout is not None else httpx.USE_CLIENT_DEFAULT");
        // A header or body no request can carry is the caller's error:
        // httpx fails to build the request, or h11 to send it.
        w.close("try:");
        w.line("    built = http.build_request(method, url, timeout=limit, **kwargs)");
        w.line("except (TypeError, ValueError) as error:");
        w.line("    raise _clients.CallError(ErrCode.INVALID_ARGUMENT, f\"{method} {url}: {error}\", 0) from error");
        w.line("request = http.send(built)");
        w.open("try:");
        w.open("if timeout is None:");
        w.line("return await request");
        w.close("return await asyncio.wait_for(request, timeout)");
        w.close("except httpx.LocalProtocolError as error:");
        w.line("    raise _clients.CallError(ErrCode.INVALID_ARGUMENT, f\"{method} {url}: {error}\", 0) from error");
        w.line("except httpx.RequestError as error:");
        w.line("    raise _no_answer(method, url, error) from error");
        w.line("except asyncio.TimeoutError as error:");
        w.with_indent(|w| {
            w.open("raise _clients.CallError(");
            w.line("ErrCode.DEADLINE_EXCEEDED, f\"{method} {url}: no answer within {timeout}s\", 0");
            w.close(") from error");
        });
    });
    w.blank();
}

/// What the `http_client` argument of an httpx-based `AsyncClient` says.
pub(crate) const HTTPX_CLIENT_DOC: &str = "An httpx.AsyncClient to send the calls with, in place of the\n        \
     connections the SDK shares, which stays yours to close. Make it with\n        \
     transport=encore.clients.httpx.AsyncTransport() for its calls to\n        \
     carry their Request Context.";

/// The module name of an `api` entry in its service's Python package: the
/// entry's name, keyword-escaped.
pub(crate) fn module_name(api_name: &str) -> String {
    py_ident(api_name)
}

/// The `__init__.py` of the package holding `service_name`'s clients, with
/// one module per `(api name, kind)` entry of `modules`. The modules are
/// imported on first attribute access (PEP 562), so using one needs only the
/// libraries that module uses installed; a missing library is an ImportError
/// naming what the module needs. Type checkers see plain imports instead.
pub(crate) fn write_package_init(
    w: &mut CodeWriter,
    cx: &Context<'_>,
    modules: &[(String, SpecKind)],
) {
    let mut modules: Vec<(String, SpecKind)> = modules
        .iter()
        .map(|(name, kind)| (module_name(name), *kind))
        .collect();
    modules.sort();

    w.line(format!("# {}", cx.header));
    let mut doc = format!(
        "Generated clients for calling the {} service: a module per API.\n\
         \n\
         Each module is imported when first used, so only what it needs must be\n\
         installed:\n",
        cx.service_name
    );
    for (name, kind) in &modules {
        doc.push_str(&format!(
            "\n- {name}: {}, {}",
            kind.display_name(),
            requires(*kind)
        ));
    }
    write_py_doc(w, &doc);
    w.blank();
    w.line("import importlib as _importlib");
    w.line("import typing as _typing");
    w.blank();
    let names: Vec<&str> = modules.iter().map(|(n, _)| n.as_str()).collect();
    w.line(format!(
        "__all__ = [{}]",
        names
            .iter()
            .map(|n| format!("{n:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    w.blank();
    w.open("if _typing.TYPE_CHECKING:");
    w.line(format!("from . import {}", names.join(", ")));
    w.close("else:");
    w.with_indent(|w| {
        w.line("# What each module needs installed besides the Encore SDK.");
        w.open("_REQUIRES = {");
        for (name, kind) in &modules {
            w.line(format!("{name:?}: {:?},", requires(*kind)));
        }
        w.close("}");
        w.blank();
        w.open("def __getattr__(name: str) -> _typing.Any:");
        w.line("requires = _REQUIRES.get(name)");
        w.open("if requires is None:");
        w.line("raise AttributeError(f\"module {__name__!r} has no attribute {name!r}\")");
        w.close("module = f\"{__name__}.{name}\"");
        w.open("try:");
        w.line("return _importlib.import_module(module)");
        w.close("except ModuleNotFoundError as error:");
        w.with_indent(|w| {
            w.open("if error.name == module:");
            w.line("raise");
            w.close("raise ImportError(f\"{module} needs {requires}: {error}\") from error");
        });
        w.close("");
        w.open("def __dir__() -> list[str]:");
        w.line("return sorted([*globals(), *_REQUIRES])");
        w.close("");
    });
}

/// The body of the `clients` package of a Python service, which holds a
/// package per service of `packages` that it calls: each imported when first
/// used, so `from encore_gen import clients` gives `clients.catalog`, as
/// `from encore_gen.clients import catalog` does. Type checkers see plain
/// imports instead.
pub(crate) fn write_clients_init(w: &mut CodeWriter, packages: &[&str]) {
    let mut packages = packages.to_vec();
    packages.sort();
    packages.dedup();
    write_py_doc(
        w,
        "Generated clients for calling the services this one lists: a package each.\n\
         \n\
         Each package is imported when first used.",
    );
    w.blank();
    w.line("import importlib as _importlib");
    w.line("import typing as _typing");
    w.blank();
    w.line(format!(
        "__all__ = [{}]",
        packages
            .iter()
            .map(|n| format!("{n:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    w.blank();
    w.open("if _typing.TYPE_CHECKING:");
    w.line(format!("from . import {}", packages.join(", ")));
    w.close("else:");
    w.with_indent(|w| {
        w.blank();
        w.open("def __getattr__(name: str) -> _typing.Any:");
        w.open("if name not in __all__:");
        w.line("raise AttributeError(f\"module {__name__!r} has no attribute {name!r}\")");
        w.close("return _importlib.import_module(f\"{__name__}.{name}\")");
        w.close("");
        w.open("def __dir__() -> list[str]:");
        w.line("return sorted([*globals(), *__all__])");
        w.close("");
    });
}
