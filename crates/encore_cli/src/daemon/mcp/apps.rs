//! MCP Apps: tools whose results a host that supports them shows as an
//! interactive view rather than as text (the `io.modelcontextprotocol/ui`
//! extension, revision 2026-01-26).
//!
//! A tool says which view shows it (`_meta.ui.resourceUri` in `tools/list`),
//! the host reads the view's HTML from the server as a `ui://` resource, and
//! renders it in a sandboxed frame. The view gets the tool's input and
//! result from the host, and talks to the server only through it: it can
//! call this server's tools, nothing else. A host that does not support apps
//! shows the tool's text; the view reads the result's `structuredContent`,
//! which for a tool with an `outputSchema` is the same object as its text.
//!
//! The views are plain HTML with their script inline, written for this and
//! bundled into the binary: no build step, and nothing fetched from anywhere.
//! Each is put together with the shared parts in `pkg/mcpapps/`: the styles,
//! in the look of Encore's dashboards (the webapp's colours and shapes), which
//! take the host's light or dark mode and fonts where it gives them, and the
//! script that speaks the protocol to the host. Encore Cloud's views are built
//! on copies of the same two files, so that a view looks and behaves the same
//! whichever server it comes from.
//!
//! - `traces_list` and `traces_get`: the list of recent traces to pick one
//!   from, or a trace as a waterfall.
//! - `metrics_list` and `metrics_get`: the metrics, each with its trend, to
//!   pick one from, or a metric's series as charts.
//! - `secrets_list`: the app's secrets and whether each has a value, with a
//!   form to set one. A value typed there goes to the server through the
//!   host, not through the conversation: the model never sees it.
//! - `config_ask` and `env_ask`: a form asking the developer for one value,
//!   whose place — the config, layer and path, or the variable and `.env`
//!   file — the agent chose. The form writes it with `config_set` or
//!   `env_set`, and then says so in the conversation (a config value with
//!   what it is; a variable's value not), for the agent to go on.
//! - `validate` and `validation_get`: a validation run's tests, and each
//!   one's browser recording played back beside what the app did for it.
//!   The view reads a recording's data through `validation_recording`, a
//!   tool the host shows the view alone, and plays it in the recording
//!   viewer `encore test` writes for a test (`encore_browser`), which comes
//!   in the view's page, replayer and all.

use serde_json::{Value, json};

/// The extension's identifier, under `capabilities.extensions`.
pub(super) const EXTENSION: &str = "io.modelcontextprotocol/ui";
/// What a view is served as.
const MIME_TYPE: &str = "text/html;profile=mcp-app";

pub(super) const TRACE: &str = "ui://encore/trace";
pub(super) const SECRETS: &str = "ui://encore/secrets";
pub(super) const METRICS: &str = "ui://encore/metrics";
pub(super) const VALIDATION: &str = "ui://encore/validation";
pub(super) const ASK: &str = "ui://encore/ask";

const COMMON_CSS: &str = include_str!("../../../../../pkg/mcpapps/common.css");
const BRIDGE_JS: &str = include_str!("../../../../../pkg/mcpapps/bridge.js");
const TRACE_HTML: &str = include_str!("apps/trace.html");
const SECRETS_HTML: &str = include_str!("apps/secrets.html");
const METRICS_HTML: &str = include_str!("apps/metrics.html");
const VALIDATION_HTML: &str = include_str!("apps/validation.html");
const ASK_HTML: &str = include_str!("apps/ask.html");

/// Where a view's page takes the shared styles and script.
const SHARED: &str = "<!-- encore:shared -->";
/// Where the validation view takes the recording viewer, as a string.
const VIEWER: &str = "/*{{viewer}}*/\"\"";

/// A view: its URI, name, what it is for, and its page.
struct View {
    uri: &'static str,
    name: &'static str,
    description: &'static str,
    page: &'static str,
}

const VIEWS: &[View] = &[
    View {
        uri: TRACE,
        name: "Trace waterfall",
        description: "Timeline of a trace's spans, or a list of recent traces to inspect.",
        page: TRACE_HTML,
    },
    View {
        uri: METRICS,
        name: "Metrics",
        description: "The app's metrics with their trends, or one metric's series as charts.",
        page: METRICS_HTML,
    },
    View {
        uri: VALIDATION,
        name: "Validation run",
        description: "Tests and outcomes from a validation run, with each browser recording \
                      synced alongside what the app did during the test.",
        page: VALIDATION_HTML,
    },
    View {
        uri: SECRETS,
        name: "Secrets",
        description: "The app's secrets, whether each is set for local development, and a form \
                      to set values on this machine.",
        page: SECRETS_HTML,
    },
    View {
        uri: ASK,
        name: "Value",
        description: "A form asking the developer for a config value or environment variable \
                      and writing it to the target file.",
        page: ASK_HTML,
    },
];

/// What a tool shown by the view at `uri` says of it in `tools/list`.
pub(super) fn tool_meta(uri: &str) -> Value {
    json!({ "ui": { "resourceUri": uri } })
}

/// The views, as `resources/list` lists them.
pub(super) fn resources() -> Vec<Value> {
    VIEWS
        .iter()
        .map(|view| {
            json!({
                "uri": view.uri,
                "name": view.name,
                "description": view.description,
                "mimeType": MIME_TYPE,
            })
        })
        .collect()
}

/// The view at `uri`, as `resources/read` answers with it.
pub(super) fn read(uri: &str) -> Option<Value> {
    let view = VIEWS.iter().find(|view| view.uri == uri)?;
    Some(json!({
        "contents": [{
            "uri": view.uri,
            "mimeType": MIME_TYPE,
            "text": page(view.page),
            // No network, no frames: the host's default policy is all a view
            // needs, since everything it shows comes through the host.
            "_meta": { "ui": { "prefersBorder": true } },
        }]
    }))
}

/// A view's page, with the shared styles and script put in.
fn page(view: &str) -> String {
    let page = view.replacen(
        SHARED,
        &format!("<style>\n{COMMON_CSS}</style>\n<script>\n{BRIDGE_JS}</script>"),
        1,
    );
    if !page.contains(VIEWER) {
        return page;
    }
    // A string in a script: no `<` in it, which could end the script.
    let viewer = serde_json::to_string(&encore_browser::viewer::template())
        .unwrap_or_default()
        .replace('<', "\\u003c");
    page.replacen(VIEWER, &viewer, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_view_is_a_whole_page_with_the_shared_parts_in_it() {
        for view in VIEWS {
            assert!(view.page.contains(SHARED), "{}", view.uri);
            let page = page(view.page);
            assert!(page.starts_with("<!doctype html>"), "{}", view.uri);
            assert!(!page.contains(SHARED), "{}", view.uri);
            assert!(page.contains("ui/initialize"), "{}", view.uri);
            // Nothing is fetched from anywhere: by the view's own page and
            // shared parts. (The recording viewer's replayer names
            // `@import`, as the pages it plays back have them.)
            for own in [view.page, COMMON_CSS, BRIDGE_JS] {
                assert!(!own.contains("src=\"http"), "{}", view.uri);
                assert!(!own.contains("@import"), "{}", view.uri);
            }
        }
    }

    #[test]
    fn a_view_is_read_by_its_uri() {
        let read = read(TRACE).unwrap();
        assert_eq!(read["contents"][0]["mimeType"], MIME_TYPE);
        assert!(
            read["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("waterfall")
        );
        assert!(
            super::read(METRICS).unwrap()["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("<svg")
        );
        assert!(super::read("ui://encore/nope").is_none());
        // The validation view has the recording viewer in it, as a string
        // nothing in the page's script ends.
        let validation = super::read(VALIDATION).unwrap()["contents"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!validation.contains(VIEWER));
        assert!(validation.contains("rrwebReplay"));
        let script = &validation[validation.find("const VIEWER").unwrap()..];
        let script = &script[..script.find("</script>").unwrap()];
        assert!(script.contains("/*{{data}}*/null"));
        assert_eq!(resources().len(), VIEWS.len());
    }
}
