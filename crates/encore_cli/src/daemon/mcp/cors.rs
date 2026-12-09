//! `cors_check`: the CORS policy and CSRF check a gateway is served with by
//! `encore run`, and how a request a page would send fares against them,
//! through the API's `Cors` handlers, which the dev dashboard calls too.

use std::path::Path;

use encore_daemon_api as v3;
use serde_json::{Map, Value, json};

use super::{Tools, flag, said, text};
use crate::daemon::api::workspace_at;

impl Tools {
    pub(super) async fn cors_check(&self, args: &Map<String, Value>) -> Result<String, String> {
        let workspace = workspace_at(Path::new(&self.app_root()?));
        let gateway = text(args, "gateway").unwrap_or_default();
        let Some(origin) = text(args, "origin") else {
            let listed = self
                .api
                .cors_list(v3::ListCorsRequest {
                    workspace,
                    ..Default::default()
                })
                .await
                .map_err(said)?;
            let policies: Vec<&v3::CorsPolicy> = listed
                .gateways
                .iter()
                .filter(|p| gateway.is_empty() || p.gateway == gateway)
                .collect();
            if policies.is_empty() {
                return Err(match listed.gateways.is_empty() {
                    true => "this app declares no gateways".to_string(),
                    false => format!(
                        "gateway {gateway:?} not found; available gateways: {}",
                        listed
                            .gateways
                            .iter()
                            .map(|p| p.gateway.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                });
            }
            let mut out = as_of(&listed.app_url, listed.serving);
            for policy in policies {
                out.push('\n');
                out.push_str(&describe(policy));
            }
            out.push_str(
                "\nPass an `origin` (and optionally `method`, `headers`, and `credentials`) to \
                 simulate how a browser handles a request from that page.\n",
            );
            return Ok(out);
        };

        let headers = match args.get("headers") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Object(headers)) => headers
                .iter()
                .map(|(name, value)| v3::HttpHeader {
                    name: name.clone(),
                    value: match value {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    },
                    ..Default::default()
                })
                .collect(),
            Some(_) => {
                return Err("`headers` must be an object mapping header names to values".into());
            }
        };
        let simulated = self
            .api
            .cors_simulate(v3::SimulateCorsRequest {
                workspace,
                gateway,
                origin,
                method: text(args, "method").unwrap_or_default(),
                headers,
                credentials: flag(args, "credentials").unwrap_or(false),
                private_network: flag(args, "private_network").unwrap_or(false),
                path: text(args, "path").unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        Ok(simulation(&simulated))
    }
}

/// What the policies are as of.
fn as_of(app_url: &str, serving: bool) -> String {
    match serving {
        true => format!("Active session serving the app at {app_url}.\n"),
        false => {
            format!(
                "No session is running. Showing how `encore run` would serve the app at {app_url}.\n"
            )
        }
    }
}

/// `policy`, in words.
fn describe(policy: &v3::CorsPolicy) -> String {
    let mut out = format!(
        "gateway {} ({}, {})\n",
        policy.gateway,
        policy.file,
        if policy.declared {
            "declared policy"
        } else {
            "default policy"
        }
    );
    let csrf = policy.csrf.as_option().cloned().unwrap_or_default();
    out.push_str(&match csrf.off {
        true => "  CSRF check: off\n".to_string(),
        false => {
            let list = |entries: &[String]| match entries.is_empty() {
                true => "none".to_string(),
                false => entries.join(", "),
            };
            format!(
                "  CSRF check: on, refusing unsafe requests from pages of other origins unless \
                 the CORS policy allows them\n    trusted origins: {}\n    exempt paths: {}\n",
                list(&csrf.trusted_origins),
                list(&csrf.insecure_bypass_patterns),
            )
        }
    });
    if policy.off {
        out.push_str(
            "  CORS disabled: the gateway does not handle preflight requests or add CORS headers; \
             services handle CORS themselves\n",
        );
        return out;
    }
    let line = |label: &str, entries: &[v3::CorsEntry], skip_always: bool| {
        let shown: Vec<String> = entries
            .iter()
            .filter(|e| !(skip_always && is(e, v3::CorsSource::CORS_SOURCE_ALWAYS)))
            .filter(|e| !is(e, v3::CorsSource::CORS_SOURCE_RUN))
            .map(|e| match e.value.as_str() {
                "*" => format!("any ({})", source(e)),
                value => format!("{value} ({})", source(e)),
            })
            .collect();
        let run = entries
            .iter()
            .any(|e| is(e, v3::CorsSource::CORS_SOURCE_RUN));
        let mut text = shown.join(", ");
        if run {
            if !text.is_empty() {
                text.push_str(", ");
            }
            text.push_str("local run origins (localhost, 127.0.0.1, [::1] on any port)");
        }
        if text.is_empty() {
            text = "none".into();
        }
        format!("  {label}: {text}\n")
    };
    out.push_str(&line(
        "origins with credentials",
        &policy.origins_with_credentials,
        false,
    ));
    out.push_str(&line(
        "origins without credentials",
        &policy.origins_without_credentials,
        false,
    ));
    out.push_str(&line("headers allowed", &policy.allowed_headers, true));
    out.push_str(&line("headers exposed", &policy.exposed_headers, true));
    out.push_str("  (plus headers always allowed and exposed by default)\n");
    out.push_str(&format!(
        "  private network access: {}\n",
        if policy.private_network_access {
            "allowed"
        } else {
            "not allowed"
        }
    ));
    out
}

fn is(entry: &v3::CorsEntry, source: v3::CorsSource) -> bool {
    entry.source.as_known() == Some(source)
}

/// Where `entry` comes from, in words.
fn source(entry: &v3::CorsEntry) -> String {
    use v3::CorsSource::*;
    match entry.source.as_known() {
        Some(CORS_SOURCE_DECLARED) => "declared".into(),
        Some(CORS_SOURCE_LOCAL) => "local settings".into(),
        Some(CORS_SOURCE_FRONTEND) => format!("frontend {}", entry.frontend),
        Some(CORS_SOURCE_RUN) => "local run".into(),
        Some(CORS_SOURCE_DEFAULT) => "default".into(),
        Some(CORS_SOURCE_ENDPOINTS) => "endpoints".into(),
        Some(CORS_SOURCE_ALWAYS) => "always".into(),
        _ => "unknown".into(),
    }
}

/// `simulated`, in words: the verdict, then each request the browser sends.
fn simulation(simulated: &v3::SimulateCorsResponse) -> String {
    let policy = simulated.policy.as_option().cloned().unwrap_or_default();
    let mut out = as_of(&simulated.app_url, simulated.serving);
    out.push_str(&csrf_verdict(
        &simulated.csrf.as_option().cloned().unwrap_or_default(),
    ));
    if simulated.off {
        out.push_str(&format!(
            "CORS is disabled on gateway {}: it does not add CORS headers or answer preflight \
             requests, so the service's own headers determine whether the browser allows the \
             response.\n",
            policy.gateway
        ));
        return out;
    }
    out.push_str(&match simulated.allowed {
        true => format!(
            "Allowed: gateway {} allows the page to read the response.\n",
            policy.gateway
        ),
        false => format!(
            "Blocked: the browser prevents the page from reading the response ({}).\n",
            simulated.refusal
        ),
    });
    for (what, exchange) in [
        ("preflight", simulated.preflight.as_option()),
        ("request", simulated.request.as_option()),
    ] {
        let Some(exchange) = exchange else {
            continue;
        };
        out.push_str(&format!("\n{what}: {}\n  sent:\n", exchange.method));
        for h in &exchange.request_headers {
            out.push_str(&format!("    {}: {}\n", h.name, h.value));
        }
        out.push_str("  answered:\n");
        if exchange.response_headers.is_empty() {
            out.push_str("    (no CORS headers)\n");
        }
        for h in &exchange.response_headers {
            out.push_str(&format!("    {}: {}\n", h.name, h.value));
        }
        if !exchange.refusal.is_empty() {
            out.push_str(&format!("  refused: {}\n", exchange.refusal));
        }
    }
    if simulated.preflight.as_option().is_none() {
        out.push_str("\n(no preflight needed: simple CORS request)\n");
    }
    if !simulated.allowed {
        out.push('\n');
        out.push_str(&describe(&policy));
    }
    out
}

/// What the gateway's CSRF check makes of the request, in words.
fn csrf_verdict(verdict: &v3::CsrfVerdict) -> String {
    use v3::CsrfOutcome::*;
    let detail = &verdict.detail;
    match verdict.outcome.as_known() {
        Some(CSRF_OUTCOME_REFUSED) => format!(
            "CSRF: refused: the gateway answers 403 before the service sees the request ({detail}). \
             Allow the origin in the gateway's CORS policy, list it in csrf.trusted_origins, or \
             exempt the path in csrf.insecure_bypass_patterns.\n"
        ),
        Some(CSRF_OUTCOME_TRUSTED_ORIGIN) => {
            "CSRF: passes: the origin is in csrf.trusted_origins.\n".to_string()
        }
        Some(CSRF_OUTCOME_ALLOWED_BY_CORS) => {
            "CSRF: passes: the CORS policy allows the origin for what the request carries.\n"
                .to_string()
        }
        Some(CSRF_OUTCOME_EXEMPT) => {
            format!("CSRF: passes: the path is exempt by the pattern {detail:?}.\n")
        }
        _ => format!("CSRF: not checked: {detail}.\n"),
    }
}

pub(super) fn tools() -> Vec<Value> {
    vec![json!({
        "name": "cors_check",
        "description": "Inspect the effective local CORS policy and CSRF check for each gateway in `encore run`, showing allowed origins (with and without credentials), allowed and exposed headers, where each rule comes from (declared policy, `local` settings, linked frontends, local run origins, or endpoints), and the CSRF check's trusted origins and exempt paths. When `origin` is provided, simulates a browser request (including any preflight request), shows the gateway's response headers, explains why the browser blocks it if rejected, and says whether the gateway's CSRF check refuses it (403) before the service sees it. Useful for debugging frontend CORS errors, 403s on cross-origin POSTs, or verifying policy changes.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "gateway": { "type": "string", "description": "Gateway name. If omitted, lists all gateways (or uses the app's only gateway when `origin` is set)." },
                "origin": { "type": "string", "description": "Page origin to simulate, e.g. \"http://localhost:5173\" or \"https://app.example.com\". If omitted, only returns the policies." },
                "method": { "type": "string", "description": "HTTP method to simulate. Defaults to GET." },
                "headers": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Request headers set by the page, e.g. {\"content-type\": \"application/json\", \"authorization\": \"Bearer …\"}." },
                "credentials": { "type": "boolean", "description": "Whether the request includes credentials such as cookies (`credentials: \"include\"` or `withCredentials`). Defaults to false." },
                "private_network": { "type": "boolean", "description": "Whether the request comes from a public page to this machine (Private Network Access). Defaults to false." },
                "path": { "type": "string", "description": "The request's path, which the CSRF check's exempt paths are matched against, e.g. \"/auth/saml/acs\". Defaults to \"/\"." }
            },
            "additionalProperties": false
        },
        "annotations": { "readOnlyHint": true, "openWorldHint": false },
    })]
}
