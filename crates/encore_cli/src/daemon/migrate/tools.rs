//! The migration's own MCP server: the tools an agent session reports, asks
//! and talks to the other sessions with.
//!
//! It is served at `/mcp/migration/<token>`, the token naming the session
//! (see [`store`](super::store)), so no tool takes `app` or `service`: every
//! call is the session's, and a tool refuses what the session may not do. A
//! tool that changes the record answers only to the session whose turn it
//! is. The protocol is the daemon's MCP server's (see `daemon/mcp`); only the
//! tools differ.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::playbook;
use super::record::{
    Blocks, Choice, Fit, Kept, LEAD, MessageKind, Plan, QuestionInfo, QuestionKind, ResourceInfo,
    ServiceInfo, Smoke,
};
use super::runner::{Runner, summary};

pub const SERVER_NAME: &str = "encore-migration";

pub const INSTRUCTIONS: &str = "\
Tools for an Encore migration agent session (migrating an existing backend \
onto the Encore Cloud SDK). Report discovered services, resources, and changes \
through these tools—anything only stated in text is not saved. Calling \
`ask_developer` or `ask_agent` ends your turn. Use `status` to inspect \
migration state and `playbook` for guidance.";

/// A tool call, from the session `session`.
pub async fn call(
    runner: &Arc<Runner>,
    session: &str,
    name: &str,
    args: &Map<String, Value>,
) -> Result<String, String> {
    let args = Value::Object(args.clone());
    match name {
        "status" => Ok(status(runner, session)),
        "playbook" => {
            let record = runner.record();
            let topics = playbook::topics(&record);
            let topic = args["topic"].as_str().unwrap_or(topics[0]);
            playbook::topic(&record, topic).ok_or_else(|| {
                format!(
                    "unknown playbook topic {topic:?}; available topics: {}",
                    topics.join(", ")
                )
            })
        }
        "write_notes" => {
            let notes = text(&args, "notes")?;
            runner.write_notes(session, &notes)?;
            runner.progressed(session);
            Ok("notes written".to_string())
        }
        _ => {
            runner.turn_of(session)?;
            let done = changing(runner, session, name, args).await?;
            runner.progressed(session);
            Ok(done)
        }
    }
}

async fn changing(
    runner: &Arc<Runner>,
    session: &str,
    name: &str,
    args: Value,
) -> Result<String, String> {
    match name {
        "service_found" => {
            let info: ServiceInfo = parse(args)?;
            let name = info.name.clone();
            runner.keep_as(session, |r| r.service_found(session, info))?;
            Ok(format!("service {name} recorded"))
        }
        "resource_found" => {
            let info: ResourceArgs = parse(args)?;
            let events = runner.keep_as(session, |r| r.resource_found(session, info.into()))?;
            let id = events.iter().find_map(|e| match e {
                super::record::Event::ResourceFound { resource } => Some(resource.id.clone()),
                _ => None,
            });
            Ok(format!("resource {} recorded", id.unwrap_or_default()))
        }
        "propose_plan" => {
            let plan: Plan = parse(args)?;
            runner.keep_as(session, |r| r.propose_plan(session, plan))?;
            Ok("Plan submitted to the developer for approval. End your turn.".to_string())
        }
        "ask_developer" => {
            let ask: AskArgs = parse(args)?;
            let question = QuestionInfo {
                irreversible: ask.irreversible,
                replaces: None,
                id: String::new(),
                kind: QuestionKind::Agent,
                session: String::new(),
                service: None,
                resource: ask.resource,
                title: ask.title,
                body: ask.body,
                options: ask
                    .options
                    .into_iter()
                    .map(|o| Choice {
                        id: String::new(),
                        label: o.label,
                        detail: o.detail,
                        suggested: o.suggested,
                    })
                    .collect(),
                blocks: match ask.blocks.as_deref() {
                    Some("migration") => Blocks::Migration,
                    _ if session == LEAD => Blocks::Migration,
                    _ => Blocks::Service,
                },
            };
            let events = runner.keep_as(session, |r| r.ask_developer(session, question))?;
            let id = asked_id(&events);
            Ok(format!(
                "Question sent to the developer ({id}). End your turn; their answer will arrive \
                 in your next prompt."
            ))
        }
        "ask_agent" | "tell" => {
            let to = text(&args, "to")?;
            let message = text(&args, "text")?;
            let kind = match name {
                "ask_agent" => MessageKind::Ask,
                _ => MessageKind::Tell,
            };
            let events = runner.keep_as(session, |r| r.send(session, &to, kind, message))?;
            let id = match events.first() {
                Some(super::record::Event::MessageSent { message }) => message.id.clone(),
                _ => String::new(),
            };
            Ok(match kind {
                MessageKind::Ask => format!(
                    "Question sent to the {to} session ({id}). End your turn; their reply will arrive \
                     in your next prompt."
                ),
                MessageKind::Tell => format!("Message sent to the {to} session ({id})."),
            })
        }
        "reply" => {
            let id = text(&args, "id")?;
            let reply = text(&args, "text")?;
            runner.keep_as(session, |r| r.reply(session, &id, reply))?;
            Ok(format!("Replied to {id}."))
        }
        "record_change" => {
            let change: ChangeArgs = parse(args)?;
            runner
                .record_change(session, change.resource, change.summary, change.files)
                .await
        }
        "check" => {
            let why = args["why"].as_str().unwrap_or("change").to_string();
            runner.check(session, &why).await
        }
        "keep_resource" => {
            let keep: KeepArgs = parse(args)?;
            runner.keep_as(session, |r| {
                r.keep(session, &keep.resource, keep.status, keep.why)
            })?;
            Ok(format!("{} marked as kept", keep.resource))
        }
        "set_smoke" => {
            let smoke: SmokeArgs = parse(args)?;
            runner.keep_as(session, |r| r.set_smoke(session, smoke.requests))?;
            Ok("smoke requests set".to_string())
        }
        "advance" => {
            // A v1 upgrade's check is of the recorded tree: nothing may have
            // changed since.
            if super::record::is_v1(&runner.record()) {
                runner.recorded(session).await?;
            }
            let events = runner.keep_as(session, |r| r.advance(session))?;
            let stage = events.iter().find_map(|e| match e {
                super::record::Event::StageChanged { stage, .. } => Some(stage.name()),
                _ => None,
            });
            Ok(format!(
                "{session} advanced to {}. Summarize your work and end your turn.",
                stage.unwrap_or("moved on")
            ))
        }
        other => Err(format!("unknown tool {other:?}")),
    }
}

fn asked_id(events: &[super::record::Event]) -> String {
    events
        .iter()
        .find_map(|e| match e {
            super::record::Event::QuestionAsked { question } => Some(question.id.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn status(runner: &Runner, session: &str) -> String {
    let record = runner.record();
    let mut out = summary(&record, session);
    let mine: Vec<String> = record
        .open_questions()
        .filter(|q| q.info.session == session)
        .map(|q| format!("- {}: {}", q.info.id, q.info.title))
        .collect();
    if !mine.is_empty() {
        out.push_str(&format!(
            "\n## Unanswered questions for the developer\n\n{}\n",
            mine.join("\n")
        ));
    }
    let asked: Vec<String> = record
        .messages
        .iter()
        .filter(|m| m.info.to == session && m.awaiting_reply())
        .map(|m| format!("- {} from {}: {}", m.info.id, m.info.from, m.info.text))
        .collect();
    if !asked.is_empty() {
        out.push_str(&format!(
            "\n## Questions waiting for your reply\n\n{}\n",
            asked.join("\n")
        ));
    }
    out
}

fn parse<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))
}

fn text(args: &Value, key: &str) -> Result<String, String> {
    args[key]
        .as_str()
        .map(str::to_string)
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| format!("`{key}` is required"))
}

#[derive(Deserialize)]
struct ResourceArgs {
    service: String,
    kind: String,
    #[serde(default)]
    library: String,
    #[serde(default)]
    locations: Vec<String>,
    encore_kind: Option<String>,
    encore_name: Option<String>,
    fit: Fit,
    #[serde(default)]
    why: String,
}

impl From<ResourceArgs> for ResourceInfo {
    fn from(a: ResourceArgs) -> Self {
        ResourceInfo {
            id: String::new(),
            service: a.service,
            kind: a.kind,
            library: a.library,
            locations: a.locations,
            encore_kind: a.encore_kind,
            encore_name: a.encore_name,
            fit: a.fit,
            why: a.why,
        }
    }
}

#[derive(Deserialize)]
struct AskArgs {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    options: Vec<OptionArgs>,
    resource: Option<String>,
    blocks: Option<String>,
    #[serde(default)]
    irreversible: bool,
}

#[derive(Deserialize)]
struct OptionArgs {
    label: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    suggested: bool,
}

#[derive(Deserialize)]
struct ChangeArgs {
    resource: Option<String>,
    summary: String,
    #[serde(default)]
    files: Vec<String>,
}

#[derive(Deserialize)]
struct KeepArgs {
    resource: String,
    #[serde(default = "kept")]
    status: Kept,
    why: String,
}

fn kept() -> Kept {
    Kept::Kept
}

#[derive(Deserialize)]
struct SmokeArgs {
    requests: Vec<Smoke>,
}

/// The tools, as `tools/list` describes them.
pub fn tools() -> Vec<Value> {
    let read_only = json!({ "readOnlyHint": true, "openWorldHint": false });
    let writes = json!({ "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false });
    let smoke = json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "method": { "type": "string", "description": "Defaults to GET." },
                "path": { "type": "string", "description": "Starts with '/'." },
                "body": { "description": "A string is sent as is; anything else as JSON." },
                "status": { "type": "integer", "description": "Expected HTTP status code." }
            },
            "required": ["path", "status"]
        }
    });
    vec![
        json!({
            "name": "status",
            "description": "Get current migration status for this session: services and stages, this \
                service's resources (fit and status), smoke requests, unrecorded file changes, \
                open questions for the developer, and agent questions awaiting your reply.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": read_only,
        }),
        json!({
            "name": "playbook",
            "description": "Migration guidance. `fit`: compatibility matrix for Encore infrastructure \
                types (`compatible`, `incompatible`, `none`). `sdk`: Encore Cloud SDK API \
                references by language. `v1` (upgrading an Encore v1 app): every rule, a v1 construct \
                and its v2 form.",
            "inputSchema": {
                "type": "object",
                "properties": { "topic": { "type": "string", "enum": playbook::ALL_TOPICS } }
            },
            "annotations": read_only,
        }),
        json!({
            "name": "service_found",
            "description": "Lead only. Report a service: a separately started process that serves \
                requests or consumes messages.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "A short identifier: letters, digits, '-', '_'." },
                    "root": { "type": "string", "description": "Its directory, relative to the app root." },
                    "language": { "type": "string", "description": "typescript, go, python, rust, or the language it is in." },
                    "framework": { "type": "string" },
                    "start": { "type": "string", "description": "The command it is started with today." },
                    "port": { "type": "integer" },
                    "depends_on": { "type": "array", "items": { "type": "string" }, "description": "The services it calls." },
                    "cannot": { "type": "string", "description": "Reason if this service cannot be migrated (e.g. unsupported language or frontend)." },
                    "domain": { "type": "string", "description": "Short product domain name (e.g. accounts, checkout, catalog) shared by related services." }
                },
                "required": ["name", "root", "language"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "resource_found",
            "description": "Report an infrastructure resource used by a service, along with its Encore \
                counterpart and compatibility fit (use `playbook` with topic `fit` to evaluate).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "service": { "type": "string" },
                    "kind": { "type": "string", "description": "What it is today: postgres, kafka, s3, redis, env-secret, cron, elasticsearch, …" },
                    "library": { "type": "string", "description": "The client library it is used through." },
                    "locations": { "type": "array", "items": { "type": "string" }, "description": "file:line where it is set up and used." },
                    "encore_kind": { "type": "string", "enum": ["database", "topic", "bucket", "redis", "secret", "config", "cron"] },
                    "encore_name": { "type": "string", "description": "The name it gets in Encore." },
                    "fit": { "type": "string", "enum": ["compatible", "incompatible", "none"] },
                    "why": { "type": "string", "description": "What makes the fit what it is." }
                },
                "required": ["service", "kind", "fit"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "propose_plan",
            "description": "Lead only. Propose migration phases (services in a phase migrate in \
                parallel in separate git worktrees, then merge and verify together), deferred \
                services, and smoke requests. Creates an approval question for the developer; end \
                your turn afterward.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "phases": {
                        "type": "array",
                        "description": "In the order they run: those the others depend on first.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "services": { "type": "array", "items": { "type": "string" } },
                                "why": { "type": "string", "description": "Why these go together, in a line." }
                            },
                            "required": ["services"]
                        }
                    },
                    "later": { "type": "array", "items": { "type": "string" } },
                    "smoke": { "type": "object", "additionalProperties": smoke }
                },
                "required": ["phases"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "ask_developer",
            "description": "Ask the developer to make a decision—such as an incompatible resource \
                migration (include `resource`), data migration/deletion, or a failing baseline. \
                Provide 2–4 options with one marked suggested (free-text answers are always \
                allowed). Ends your turn; the answer arrives in your next prompt.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "The question, in a line." },
                    "body": { "type": "string", "description": "Markdown: what the code relies on, what Encore does instead, what each option means." },
                    "options": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string" },
                                "detail": { "type": "string" },
                                "suggested": { "type": "boolean" }
                            },
                            "required": ["label"]
                        }
                    },
                    "resource": { "type": "string", "description": "The resource it is about, by id." },
                    "blocks": { "type": "string", "enum": ["service", "migration"], "description": "What waits for the answer. Defaults to this service." },
                    "irreversible": { "type": "boolean", "description": "Set to true if acting on the answer is irreversible (e.g. copying or deleting data), preventing the developer from changing their answer later." }
                },
                "required": ["title", "options"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "ask_agent",
            "description": "Send a question to another session (`\"lead\"` for app-wide questions, or a \
                service name). Ends your turn; the reply arrives in your next prompt.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["to", "text"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "reply",
            "description": "Reply to a question from another session by message ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["id", "text"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "tell",
            "description": "Send a one-way notification to another session (e.g. a shared payload \
                change it should know about on its next turn).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["to", "text"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "record_change",
            "description": "Record a code change after making it and before running `check`. The \
                daemon detects modified files automatically. Include `resource` when migrating a \
                resource; omit for initial run setup. The lead session uses this for phase \
                integration changes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "resource": { "type": "string" },
                    "summary": { "type": "string", "description": "What changed, and why, in a sentence or two." },
                    "files": { "type": "array", "items": { "type": "string" }, "description": "Only in a checkout that is not a git repository: the files you changed." }
                },
                "required": ["summary"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "check",
            "description": "Run a daemon verification check on your service: starts it, runs smoke \
                requests, and checks that tests pass at least as well as the baseline. Use \
                `baseline` before swapping resources, `change` after a recorded change, and \
                `verify` before finishing. Upgrading an Encore v1 app: `setup` (lead) once the \
                app-wide setup is done, `parses` once a service is ported.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "why": { "type": "string", "enum": ["baseline", "change", "verify", "parses", "setup"] }
                },
                "required": ["why"]
            },
            "annotations": { "readOnlyHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "keep_resource",
            "description": "Mark a service resource as `kept` (leave unchanged—no Encore counterpart \
                or developer decision) or `skipped` (unused, omit from migration).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "resource": { "type": "string" },
                    "status": { "type": "string", "enum": ["kept", "skipped"] },
                    "why": { "type": "string" }
                },
                "required": ["resource", "why"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "set_smoke",
            "description": "Replace your service's smoke requests.",
            "inputSchema": {
                "type": "object",
                "properties": { "requests": smoke },
                "required": ["requests"]
            },
            "annotations": writes,
        }),
        json!({
            "name": "advance",
            "description": "Advance your service to the next stage: running → swapping (after \
                baseline passes) → verifying (once all resources are migrated, kept, or skipped) \
                → done (after verify passes). Returns an error explaining what is missing if not \
                ready.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": writes,
        }),
        json!({
            "name": "write_notes",
            "description": "Replace your persistent notes for future turns (provided at the start of \
                each turn).",
            "inputSchema": {
                "type": "object",
                "properties": { "notes": { "type": "string", "description": "Markdown." } },
                "required": ["notes"]
            },
            "annotations": writes,
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_a_name_a_description_and_a_schema() {
        for tool in tools() {
            let name = tool["name"].as_str().unwrap();
            assert!(!tool["description"].as_str().unwrap().is_empty(), "{name}");
            assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
        }
    }
}
