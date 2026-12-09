//! `encore gen openapi`: an OpenAPI document of the app's HTTP APIs (parser
//! ADR 0024), from the checkout's parse. The parser makes the document
//! ([`encore_parser::api_document`]); this writes it to the command's stdout,
//! as JSON or YAML, and what it leaves out to its stderr.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use encore_lib::svcset;
use encore_parser::api_document::{self, Request};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::clients::{CommandStream, Tx, errline, exit_msg, out_msg};
use super::parser::Snapshot;
use super::workspace::Registry;

/// What `encore gen openapi` asks for.
pub struct Params {
    pub app_root: PathBuf,
    /// The services to describe.
    pub service_set: svcset::Expr,
    /// The gateway to describe them through; `None` for their own APIs.
    pub gateway: Option<String>,
    /// Whether to write YAML rather than JSON.
    pub yaml: bool,
    /// Whether to render diagnostics with ANSI color.
    pub color: bool,
}

/// Runs `encore gen openapi`, streaming the document and its notes.
pub fn start(workspaces: Arc<Registry>, params: Params) -> CommandStream {
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        let code = run(&workspaces, params, &tx).await;
        let _ = tx.send(Ok(exit_msg(code))).await;
    });
    Box::pin(ReceiverStream::new(rx))
}

async fn run(workspaces: &Arc<Registry>, params: Params, tx: &Tx) -> i32 {
    let Params {
        app_root,
        service_set,
        gateway,
        yaml,
        color,
    } = params;
    let parsed = match workspaces.read(&app_root, Snapshot::of).await {
        Ok(snapshot) => {
            let app_root = app_root.clone();
            tokio::task::spawn_blocking(move || {
                anyhow::ensure!(
                    !snapshot.empty,
                    "no source files found in {}",
                    app_root.display()
                );
                let rendered =
                    super::parser::render(&snapshot.output, snapshot.files, &app_root, color);
                Ok((snapshot.output.metadata, rendered))
            })
            .await
            .context("parser task panicked")
            .and_then(|r| r)
        }
        Err(status) => Err(anyhow::anyhow!("{}", status.message())),
    };
    let (meta, rendered) = match parsed {
        Ok(parts) => parts,
        Err(e) => {
            errline(tx, format!("error: {e:#}")).await;
            return 1;
        }
    };
    if rendered.error_count > 0 {
        let mut msg = rendered.diagnostics.join("\n");
        if let Some(footer) = &rendered.footer {
            msg.push_str(footer);
        }
        errline(tx, msg).await;
        return 1;
    }
    let services: BTreeSet<String> = match svcset::eval(&service_set, &rendered.meta.data) {
        Ok(names) => names.into_iter().collect(),
        Err(e) => {
            errline(tx, format!("error: invalid service selection: {e}")).await;
            return 1;
        }
    };
    if services.is_empty() {
        errline(tx, "error: no services selected").await;
        return 1;
    }

    let title = title(&app_root);
    let made = api_document::document(
        &meta,
        &Request {
            title: &title,
            services: &services,
            gateway: gateway.as_deref(),
        },
    );
    let made = match made {
        Ok(made) => made,
        Err(e) => {
            errline(tx, format!("error: {e}")).await;
            return 1;
        }
    };
    for note in &made.notes {
        errline(tx, format!("note: {note}")).await;
    }
    let text = match yaml {
        true => serde_yaml_ng::to_string(&made.document).map_err(anyhow::Error::from),
        false => serde_json::to_string_pretty(&made.document)
            .map(|json| json + "\n")
            .map_err(anyhow::Error::from),
    };
    match text {
        Ok(text) => {
            // In pieces, as a document may be longer than the API's message.
            for chunk in text.as_bytes().chunks(OUTPUT_CHUNK) {
                if tx
                    .send(Ok(out_msg(chunk.to_vec(), Vec::new())))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            0
        }
        Err(e) => {
            errline(tx, format!("error: write the document: {e:#}")).await;
            1
        }
    }
}

/// The most of the document one output message carries: well below the
/// daemon API's message limit ([`super::api::MAX_MESSAGE_BYTES`]).
const OUTPUT_CHUNK: usize = 1024 * 1024;

/// The document's title: the app's id, or its directory's name for an app
/// that has none yet.
fn title(app_root: &std::path::Path) -> String {
    encore_lib::manifest::AppManifest::load(app_root)
        .ok()
        .map(|m| m.app_id)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            app_root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "app".to_string())
}

#[cfg(test)]
mod tests {
    use tokio_stream::StreamExt as _;

    use super::*;
    use crate::daemon::pb::command_message::Msg;

    const USERS_OPENAPI: &str = r#"
openapi: 3.0.3
info: { title: Users, version: "1.0" }
paths:
  /users/{id}:
    get:
      operationId: getUser
      parameters: [{ name: id, in: path, required: true, schema: { type: string } }]
      responses: { "200": { description: A user. } }
"#;

    fn write(root: &std::path::Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// Runs the command on the app at `root`, as `(code, stdout, stderr)`.
    async fn generate(
        root: &std::path::Path,
        services: &str,
        gateway: Option<&str>,
        yaml: bool,
    ) -> (i32, String, String) {
        let config = encore_lib::settings::ResolvedSettings::for_app(root).unwrap();
        let mut stream = start(
            Registry::for_tests(),
            Params {
                app_root: root.to_path_buf(),
                service_set: config.parse_service_set(services).unwrap(),
                gateway: gateway.map(str::to_string),
                yaml,
                color: false,
            },
        );
        let (mut stdout, mut stderr, mut code) = (Vec::new(), Vec::new(), None);
        while let Some(msg) = stream.next().await {
            match msg.unwrap().msg {
                Some(Msg::Output(out)) => {
                    stdout.extend(out.stdout);
                    stderr.extend(out.stderr);
                }
                Some(Msg::Exit(exit)) => code = Some(exit.code),
                None => {}
            }
        }
        (
            code.expect("an exit"),
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    /// Drives `encore gen openapi` below the RPC: parse, selection, the
    /// document on stdout and what it leaves out on stderr.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_document_is_stdout_and_its_notes_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "encore.app.json", r#"{ "id": "openapi-test" }"#);
        write(
            root,
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go", "api": {
                "specs": [
                    { "type": "openapi", "spec": "openapi.yaml" },
                    { "type": "graphql", "name": "graph", "schema": "schema.graphql" }
                ],
                "expose": [{ "gateway": "api", "src": "/v1/users/{id}", "dst": "/users/{id}" }]
            } }"#,
        );
        write(root, "users/openapi.yaml", USERS_OPENAPI);
        write(root, "users/schema.graphql", "type Query { a: Int }");
        write(root, "gateway/encore.gateway.json", r#"{ "name": "api" }"#);

        let (code, stdout, stderr) = generate(root, "all()", None, false).await;
        assert_eq!(code, 0, "{stderr}");
        let doc: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(doc["info"]["title"], "openapi-test");
        assert_eq!(
            doc["paths"]["/users/{id}"]["get"]["operationId"],
            "users.getUser"
        );
        assert!(
            stderr.contains(r#"note: users: its GraphQL API "graph" is left out"#),
            "{stderr}"
        );

        // Through the gateway, as YAML.
        let (code, stdout, stderr) = generate(root, "users", Some("api"), true).await;
        assert_eq!(code, 0, "{stderr}");
        let doc: serde_json::Value = serde_yaml_ng::from_str(&stdout).unwrap();
        assert!(
            doc["paths"]["/v1/users/{id}"]["get"].is_object(),
            "{stdout}"
        );

        // An unknown gateway fails, naming the known.
        let (code, stdout, stderr) = generate(root, "all()", Some("nope"), false).await;
        assert_eq!(code, 1);
        assert!(stdout.is_empty());
        assert!(stderr.contains("(it has: api)"), "{stderr}");
    }
}
