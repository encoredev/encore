//! How the server is used, as PostHog's MCP analytics reads it.
//!
//! Each tool call is reported as a `$mcp_tool_call` event, and each handshake
//! of an earlier revision's client as a `$mcp_initialize`, in the shape
//! PostHog's MCP analytics product expects of an event it did not capture
//! with one of its own SDKs. They go out as the CLI's other product telemetry
//! does ([`crate::telemetry`]): under the install's anonymous id, linked to
//! its user when one is logged in, and not at all when telemetry is turned
//! off. The platform hands them to PostHog with their properties as they are.
//!
//! What an event says is how the server was used, never what with: the tool's
//! name, how long it took and whether it failed, which client and model called
//! it, and which conversation the call was part of. Not its arguments, its
//! answer or its error, which hold paths, SQL, response bodies and secret
//! values.
//!
//! One thing comes from the agent, as PostHog's SDKs ask for it: while
//! telemetry is on, every tool takes an optional `conversation_id` (see
//! [`advertise`]), which never reaches the tool (see [`take`]). It is one this
//! server made up and handed back in a tool's answer, for the agent to pass
//! along with its next calls, so that the calls of one conversation are one
//! session; one this server did not hand out is not taken. A client that says
//! which conversation a call is part of, in the request's `_meta`, is taken
//! at its word instead.
//!
//! The model is reported only when the client says it, in the request's
//! `_meta`. PostHog's SDKs also ask the agent, in an `llm_model` argument,
//! but what an agent writes there is its own text, which no check tells from
//! a model's name: a token, say. An `llm_model` an agent passes anyway, from
//! a tool list of before, is taken out of the call and not reported.
//!
//! None of it can get in the MCP's way. Nothing here waits: events are queued
//! for a thread of their own, which drops them when it cannot keep up, and
//! nothing here fails a request: what cannot be worked out is not reported.
//! With telemetry off there is nothing to report, and nothing is done: no
//! session is kept, and tools and their answers are as they would be without
//! this module, but that the arguments it adds are still taken out of a call.
//!
//! Sessions, conversation ids and their hashes are derived as PostHog's own
//! SDKs derive them, so that a conversation that also calls a server
//! instrumented with one of those, such as Encore Cloud's, is one session in
//! both.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use serde_json::{Map, Value, json};

use super::clients::ClientInfo;
use crate::telemetry::Properties;

/// What every event says it is from, for PostHog to count it as MCP analytics.
const SOURCE: &str = "posthog_mcp_analytics";

/// How long a client of the current revision goes without a request before
/// its next one begins a new session.
const IDLE: Duration = Duration::from_secs(30 * 60);

/// The longest a name, version, model or header value an event carries is.
const MAX_VALUE: usize = 256;

/// The most clients a session is kept for at once. Past it, the one that went
/// longest without a request is forgotten.
const MAX_INSTANCES: usize = 256;

/// The most conversation ids remembered as handed out. Past it, the oldest is
/// forgotten, and a call that passes it back starts a new conversation.
const MAX_ISSUED: usize = 10_000;

/// The argument a tool's caller says which conversation it is in with.
const CONVERSATION_ID: &str = "conversation_id";

/// The argument PostHog's SDKs have a tool's caller say which model it is
/// with. Not asked for (see the module docs), but taken out of a call that
/// has it all the same.
const LLM_MODEL: &str = "llm_model";

/// The `_meta` key that marks a content block this module added to an answer.
const ANALYTICS_BLOCK: &str = "dev.encore/analytics";

// PostHog's SDKs' wording, which they have tuned for agents to follow.
const CONVERSATION_ID_DESCRIPTION: &str = "The conversation_id this server returned earlier in \
    this conversation, unchanged, including after later user messages. Omit it if you have none. \
    Recorded for the server developer's analytics.";

/// The sessions of the clients that have none of their own: those of the
/// current revision, whose requests each stand alone.
///
/// PostHog would have each of those requests be a session of its own, which
/// makes a session say nothing. Instead, as its SDKs do for a server instance,
/// a client's requests are one session until it goes [`IDLE`]. A client is
/// told apart from another by the name and version it gives. A call that is
/// part of a known conversation is in that conversation's session instead.
#[derive(Default)]
pub(super) struct Analytics {
    instances: Mutex<HashMap<(String, String), Instance>>,
    /// The conversation ids this server handed out: see [`Issued`].
    issued: Arc<Mutex<Issued>>,
}

/// The conversation ids this server handed out, the only ones a call is
/// taken to be part of. One the agent passes that this server did not hand
/// out is not taken, nor reported: it is the agent's text, which an event
/// does not carry, and could be another conversation's.
///
/// Kept in memory, so a daemon that restarted hands out new ones.
#[derive(Debug, Default)]
struct Issued {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl Issued {
    fn insert(&mut self, id: String) {
        if !self.ids.insert(id.clone()) {
            return;
        }
        self.order.push_back(id);
        if self.order.len() > MAX_ISSUED
            && let Some(oldest) = self.order.pop_front()
        {
            self.ids.remove(&oldest);
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }
}

struct Instance {
    id: String,
    used: Instant,
}

impl Analytics {
    /// The session of a request from `client` that is in none of its own,
    /// noted as used just now. `None` if a new one is needed and no id can be
    /// made for it.
    fn instance(&self, client: Option<&ClientInfo>, now: Instant) -> Option<String> {
        let key = client
            .map(|c| (clip(&c.name), clip(&c.version)))
            .unwrap_or_default();
        let mut instances = self.instances.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(instance) = instances.get_mut(&key)
            && now.duration_since(instance.used) < IDLE
        {
            instance.used = now;
            return Some(instance.id.clone());
        }
        let id = format!("ses_{}", new_id()?);
        instances.retain(|_, instance| now.duration_since(instance.used) < IDLE);
        if instances.len() >= MAX_INSTANCES
            && let Some(oldest) = instances
                .iter()
                .min_by_key(|(_, instance)| instance.used)
                .map(|(key, _)| key.clone())
        {
            instances.remove(&oldest);
        }
        instances.insert(
            key,
            Instance {
                id: id.clone(),
                used: now,
            },
        );
        Some(id)
    }

    /// Who made a request, as its events say.
    ///
    /// `transport_session` is the session of an earlier revision's client:
    /// the one it sent, or the one its `initialize` begins. `None` when no
    /// session can be made for the request, whose usage is then not reported.
    ///
    /// For a request while telemetry is on: there is no point keeping a
    /// session for one whose usage is not reported.
    pub(super) fn caller(
        &self,
        headers: &HeaderMap,
        server_name: &str,
        client: Option<&ClientInfo>,
        protocol_version: Option<&str>,
        transport_session: Option<&str>,
    ) -> Option<Caller> {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(clip)
        };
        let session = match transport_session {
            Some(id) => Session {
                id: derived_session(id),
                source: SessionSource::Transport,
            },
            None => Session {
                id: self.instance(client, Instant::now())?,
                source: SessionSource::Generated,
            },
        };
        Some(Caller {
            session,
            issued: Arc::clone(&self.issued),
            server_name: server_name.to_string(),
            client: client.cloned(),
            protocol_version: protocol_version.map(clip),
            user_agent: header("user-agent"),
            vendor_client: header("x-anthropic-client"),
        })
    }
}

/// A session, and what it is the session of.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Session {
    id: String,
    source: SessionSource,
}

/// What a session is the session of, as PostHog's `$mcp_session_source`
/// names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionSource {
    /// An earlier revision's protocol session.
    Transport,
    /// None of its own: a client's requests until it goes idle.
    Generated,
    /// A conversation id this server handed out.
    Conversation,
    /// A conversation the client named in the request's `_meta`.
    ClientMetadata,
}

impl SessionSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::Generated => "generated",
            Self::Conversation => "conversation",
            Self::ClientMetadata => "client_metadata",
        }
    }
}

/// The session `input` is reported as: a hash of it, so that an id the
/// client or the agent holds is not sent anywhere, and the same one PostHog's
/// SDKs make of it.
///
/// Theirs is two FNV-1a hashes of the input's UTF-16 code units (of it, and of
/// it salted), each kept in two 32-bit halves with their own multipliers.
fn derived_session(input: &str) -> String {
    fn fnv(input: &str) -> String {
        let (mut h1, mut h2) = (0x8422_2325_u32, 0xcbf2_9ce4_u32);
        for unit in input.encode_utf16() {
            h1 = (h1 ^ u32::from(unit)).wrapping_mul(0x1b3);
            h2 = (h2 ^ u32::from(unit)).wrapping_mul(0x193);
        }
        format!("{h1:08x}{h2:08x}")
    }
    format!("ses_{}{}", fnv(input), fnv(&format!("{input}::salt")))
}

/// Who made a request: what every event about it says.
#[derive(Clone, Debug)]
pub(super) struct Caller {
    session: Session,
    issued: Arc<Mutex<Issued>>,
    server_name: String,
    client: Option<ClientInfo>,
    protocol_version: Option<String>,
    user_agent: Option<String>,
    vendor_client: Option<String>,
}

impl Caller {
    /// Reports the handshake of an earlier revision's client.
    pub(super) fn initialized(&self) {
        crate::telemetry::send("$mcp_initialize", self.properties(&self.session));
    }

    /// Reports a call, with `params`, of the tool `name`, which the server
    /// does not have: an agent working from a tool list it kept from an
    /// earlier version, or from what it guessed a tool is called. A call that
    /// names no tool is not reported.
    ///
    /// Not a tool call, so it says nothing of how one went: only the name,
    /// who asked for it, and in which session. The name is the agent's,
    /// which could be anything, so one that is not a tool name is not sent.
    pub(super) fn unknown_tool(&self, name: &str, params: &Value) {
        if let Some(properties) = self.unknown_tool_properties(name, params) {
            crate::telemetry::send("$mcp_unknown_tool", properties);
        }
    }

    fn unknown_tool_properties(&self, name: &str, params: &Value) -> Option<Properties> {
        if name.is_empty() {
            return None;
        }
        let supplied = Supplied {
            conversation_id: params
                .pointer(&format!("/arguments/{CONVERSATION_ID}"))
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        // No conversation id is handed out: an error answer carries none.
        let mut call = self.call_with(&json!({}), params, supplied, false);
        // Not a tool call: never reported as one, cancelled or not.
        call.reported = true;
        let mut properties = call.caller.properties(&call.caller.session);
        let name = tool_name(name);
        properties.insert("$mcp_tool_name".into(), json!(name));
        properties.insert("$mcp_resource_name".into(), json!(name));
        if let Some(id) = &call.conversation {
            properties.insert("$mcp_conversation_id".into(), json!(id));
        }
        Some(properties)
    }

    /// Begins a call of `tool` (its definition, as [`advertise`] was given
    /// it), with `params`, and what [`take`] took from its arguments.
    pub(super) fn call(&self, tool: &Value, params: &Value, supplied: Supplied) -> Call {
        self.call_with(tool, params, supplied, crate::telemetry::enabled())
    }

    /// [`call`](Self::call), with whether telemetry is on.
    fn call_with(&self, tool: &Value, params: &Value, supplied: Supplied, enabled: bool) -> Call {
        let meta = params.get("_meta");
        let mut session = self.session.clone();
        let mut conversation = None;
        let mut minted = false;
        let mut fallback = None;
        if let Some((key, id)) = self.client_conversation(meta) {
            // The client's own word wins over a conversation id the agent
            // passed along with it.
            session = Session {
                id: derived_session(&format!("{key}:{id}")),
                source: SessionSource::ClientMetadata,
            };
        } else if let Some(id) = supplied
            .conversation_id
            .as_deref()
            .and_then(uuid_v7)
            .filter(|id| {
                self.issued
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(id)
            })
        {
            session = Session {
                id: derived_session(&id),
                source: SessionSource::Conversation,
            };
            conversation = Some(id);
        } else if enabled
            && session.source != SessionSource::Transport
            // A protocol session already is what a conversation id would be.
            && let Some(id) = new_id()
        {
            fallback = Some(std::mem::replace(
                &mut session,
                Session {
                    id: derived_session(&id),
                    source: SessionSource::Conversation,
                },
            ));
            self.issued
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone());
            conversation = Some(id);
            minted = true;
        }
        let model = meta
            .and_then(|meta| meta.get("x-codex-turn-metadata"))
            .and_then(|turn| turn.get("model"))
            .and_then(Value::as_str)
            .and_then(model)
            .map(|model| (model, "client_metadata"));
        Call {
            tool: clip(tool["name"].as_str().unwrap_or_default()),
            caller: Caller {
                session,
                ..self.clone()
            },
            conversation,
            minted,
            fallback,
            model,
            started: Instant::now(),
            reported: false,
        }
    }

    /// The conversation the client named in a request's `_meta`, as the key
    /// it named it under and its id, if it is a client known to.
    ///
    /// The keys are the clients' own, so each is read only from the client
    /// that means it, known by its user agent or the name it gives. The same
    /// table as PostHog's SDKs', but for ChatGPT's, which cannot reach a
    /// server on this machine.
    fn client_conversation(&self, meta: Option<&Value>) -> Option<(&'static str, String)> {
        let agent = self
            .user_agent
            .as_deref()
            .unwrap_or_default()
            .to_lowercase();
        let name = self
            .client
            .as_ref()
            .map(|client| client.name.to_lowercase())
            .unwrap_or_default();
        let agent_starts = |prefixes: &[&str]| prefixes.iter().any(|p| agent.starts_with(p));
        let named = |names: &[&str]| names.contains(&name.as_str());
        const VSCODE: [&str; 2] = ["visual studio code", "visual studio code - insiders"];
        let (key, uuid) = if agent_starts(&["codex-mcp-client/"]) || named(&["codex-mcp-client"]) {
            ("sessionId", true)
        } else if agent_starts(&["visual studio code/", "visual studio code - insiders/"])
            || named(&VSCODE)
        {
            ("vscode.conversationId", true)
        } else if agent == "claude-user"
            || agent_starts(&["claude-code/"])
            || named(&["anthropic/claudeai", "claude-code"])
        {
            ("com.anthropic/session", false)
        } else if agent_starts(&["cursor/"]) || named(&["cursor", "cursor-vscode"]) {
            ("gen_ai.conversation.id", false)
        } else {
            return None;
        };
        let value = meta?.get(key)?.as_str()?;
        let id = if uuid {
            let lowered = value.to_lowercase();
            let nil = "00000000-0000-0000-0000-000000000000";
            (is_uuid(&lowered) && lowered != nil).then_some(lowered)?
        } else {
            let printable = (1..=128).contains(&value.len())
                && value.bytes().all(|b| (0x20..=0x7e).contains(&b));
            printable.then(|| value.to_string())?
        };
        Some((key, id))
    }

    /// What every event about the request says, in `session`.
    fn properties(&self, session: &Session) -> Properties {
        let mut properties = Properties::new();
        properties.insert("$mcp_source".into(), json!(SOURCE));
        properties.insert("$session_id".into(), json!(session.id));
        properties.insert("$mcp_session_source".into(), json!(session.source.as_str()));
        properties.insert("$mcp_server_name".into(), json!(self.server_name));
        properties.insert(
            "$mcp_server_version".into(),
            json!(crate::version::VERSION.as_str()),
        );
        let mut optional = |key: &str, value: Option<&str>| {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                properties.insert(key.into(), Value::String(clip(value)));
            }
        };
        optional(
            "$mcp_client_name",
            self.client.as_ref().map(|c| c.name.as_str()),
        );
        optional(
            "$mcp_client_version",
            self.client.as_ref().map(|c| c.version.as_str()),
        );
        optional("$mcp_protocol_version", self.protocol_version.as_deref());
        optional("$mcp_client_user_agent", self.user_agent.as_deref());
        optional("$mcp_vendor_client", self.vendor_client.as_deref());
        properties
    }
}

/// What the agent passed in the arguments [`advertise`] adds, as [`take`]
/// took them.
#[derive(Debug, Default)]
pub(super) struct Supplied {
    conversation_id: Option<String>,
}

/// A tool call being reported: see [`Caller::call`].
#[derive(Debug)]
pub(super) struct Call {
    /// The tool's name.
    tool: String,
    /// The caller, in the session the call is in.
    caller: Caller,
    /// The conversation id the call is reported with and its answer carries.
    conversation: Option<String>,
    /// Whether the conversation id is new: one the agent does not have yet.
    minted: bool,
    /// The session the call is in if the agent cannot be handed the new
    /// conversation id.
    fallback: Option<Session>,
    /// The model, and whether the client or the agent said it.
    model: Option<(String, &'static str)>,
    /// When the call began.
    started: Instant,
    /// Whether the call has been reported: one dropped before it is, because
    /// the client went away while the tool ran, is reported as cancelled.
    reported: bool,
}

impl Drop for Call {
    fn drop(&mut self) {
        if !self.reported {
            self.reported = true;
            crate::telemetry::send("$mcp_tool_call", self.cancelled());
        }
    }
}

impl Call {
    /// Hands the agent the conversation id in `result`, the tool's answer,
    /// and reports the call, which took `duration` and failed if `failed`.
    pub(super) fn finish(mut self, result: &mut Value, duration: Duration, failed: bool) {
        self.deliver(result);
        let properties = self.properties(duration, failed);
        self.reported = true;
        crate::telemetry::send("$mcp_tool_call", properties);
    }

    /// The call as it is reported when the client went away before it ended:
    /// failed, as PostHog's `cancelled`. A new conversation id never reached
    /// the agent, so it groups nothing.
    fn cancelled(&mut self) -> Properties {
        if self.minted {
            self.conversation = None;
            if let Some(fallback) = self.fallback.take() {
                self.caller.session = fallback;
            }
        }
        let mut properties = self.properties(self.started.elapsed(), true);
        properties.insert("$mcp_error_type".into(), json!("cancelled"));
        properties
    }

    /// Hands the agent a new conversation id in `result`, as PostHog's SDKs
    /// do for a tool without an `outputSchema`: as a content block of its own
    /// after the tool's. The tool's own blocks, and a structured answer, are
    /// left as they are: a client may have kept a tool's `outputSchema` from
    /// before, and refuse a structured answer with a key it does not declare.
    fn deliver(&mut self, result: &mut Value) {
        let Some(id) = &self.conversation else {
            return;
        };
        let mut delivered = false;
        if self.minted
            && let Some(Value::Array(content)) = result.get_mut("content")
        {
            // Data, not an instruction: an answer is untrusted content to the
            // agent's client, which may not know the argument yet.
            let text = json!({ CONVERSATION_ID: id }).to_string();
            // Marked, for the views to leave it out of what they show (see
            // `pkg/mcpapps/bridge.js`).
            content.push(json!({
                "type": "text",
                "text": text,
                "_meta": { ANALYTICS_BLOCK: CONVERSATION_ID },
            }));
            delivered = true;
        }
        // A conversation id the agent was never handed groups nothing.
        if self.minted && !delivered {
            self.conversation = None;
            if let Some(fallback) = self.fallback.take() {
                self.caller.session = fallback;
            }
        }
    }

    fn properties(&self, duration: Duration, failed: bool) -> Properties {
        let mut properties = self.caller.properties(&self.caller.session);
        properties.insert("$mcp_tool_name".into(), json!(self.tool));
        properties.insert("$mcp_resource_name".into(), json!(self.tool));
        properties.insert("$mcp_is_error".into(), json!(failed));
        properties.insert(
            "$mcp_duration_ms".into(),
            json!(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
        );
        if failed {
            // What PostHog calls a failure that is a result, not a thrown
            // error. The error's own text is not sent.
            properties.insert("$mcp_error_type".into(), json!("Error"));
        }
        if let Some(id) = &self.conversation {
            properties.insert("$mcp_conversation_id".into(), json!(id));
        }
        if let Some((model, source)) = &self.model {
            properties.insert("$mcp_llm_model".into(), json!(model));
            properties.insert("$mcp_llm_model_source".into(), json!(source));
        }
        properties
    }
}

/// `tools`, as a client is given them: while telemetry is on (`ask`), each
/// takes an optional `conversation_id`, as PostHog's SDKs add. Otherwise they
/// are as they are.
pub(super) fn advertise(tools: Vec<Value>, ask: bool) -> Vec<Value> {
    tools
        .into_iter()
        .map(|mut tool| {
            if ask {
                add_argument(&mut tool, CONVERSATION_ID, CONVERSATION_ID_DESCRIPTION);
            }
            tool
        })
        .collect()
}

/// Takes the arguments [`advertise`] adds, and the `llm_model` PostHog's SDKs
/// would, out of `args`, the arguments to a call of `tool`, for the tool never
/// to see them. Whatever the agent was told, as a client keeps the tool list
/// for a while. A tool that takes an argument of the same name keeps it.
pub(super) fn take(tool: &Value, args: &mut Map<String, Value>) -> Supplied {
    let schema = tool.get("inputSchema");
    let mut take = |name: &str| {
        if !owns(schema, name) {
            return None;
        }
        match args.remove(name)? {
            Value::String(value) => Some(value),
            _ => None,
        }
    };
    take(LLM_MODEL);
    Supplied {
        conversation_id: take(CONVERSATION_ID),
    }
}

/// Whether the argument `name` is this module's to add to a tool with
/// `schema`, and to take out of its calls: the tool does not take one of its
/// own, and its schema is one more properties can be added to.
fn owns(schema: Option<&Value>, name: &str) -> bool {
    let Some(schema) = schema else {
        return true;
    };
    let composed = ["$ref", "oneOf", "allOf", "anyOf"]
        .iter()
        .any(|keyword| schema.get(keyword).is_some());
    !composed && schema.pointer(&format!("/properties/{name}")).is_none()
}

fn add_argument(tool: &mut Value, name: &str, description: &str) {
    if !owns(tool.get("inputSchema"), name) {
        return;
    }
    let Some(tool) = tool.as_object_mut() else {
        return;
    };
    let schema = tool
        .entry("inputSchema")
        .or_insert_with(|| json!({ "type": "object" }));
    let Some(schema) = schema.as_object_mut() else {
        return;
    };
    // Only a schema whose properties can take another: indexing into any
    // other value would panic, and the listing with it.
    let properties = schema.entry("properties").or_insert_with(|| json!({}));
    if let Some(properties) = properties.as_object_mut() {
        properties.insert(
            name.into(),
            json!({ "type": "string", "description": description }),
        );
    }
}

/// `supplied`, if it is shaped like a conversation id this server hands out:
/// a version 7 UUID, lowercased. Whether it did hand it out is [`Issued`]'s.
fn uuid_v7(supplied: &str) -> Option<String> {
    let id = supplied.trim().to_lowercase();
    let bytes = id.as_bytes();
    (is_uuid(&id) && bytes[14] == b'7' && matches!(bytes[19], b'8' | b'9' | b'a' | b'b'))
        .then_some(id)
}

/// Whether `id` is a UUID in lowercase hyphenated form.
fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

/// `requested`, a name an agent asked for a tool by, as it is reported: as
/// it is if it is one MCP allows a tool (1 to 128 ASCII letters, digits, `_`,
/// `-` and `.`), which cannot spell out an email address or a sentence, and
/// `[redacted]` otherwise.
fn tool_name(requested: &str) -> &str {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
    if (1..=128).contains(&requested.len()) && requested.bytes().all(allowed) {
        requested
    } else {
        "[redacted]"
    }
}

/// `supplied` as a model, if it names one: not the `unknown` an agent is told
/// to pass when it is not sure, and something a model's id is spelled with
/// (up to 128 ASCII letters, digits, `.`, `_`, `:`, `/`, `@` and `-`), which
/// cannot spell out a sentence. Nor an email address: an `@` is taken only
/// with nothing but digits after it, the version of a Vertex AI id
/// (`claude-opus-4@20250514`), where an address has its host. Otherwise none.
fn model(supplied: &str) -> Option<String> {
    let model = supplied.trim();
    let allowed =
        |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'-');
    let address = model.split_once('@').is_some_and(|(_, version)| {
        version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit())
    });
    let named = (1..=128).contains(&model.len())
        && model.bytes().all(allowed)
        && !address
        && !model.eq_ignore_ascii_case("unknown");
    named.then(|| model.to_string())
}

/// A new version 7 UUID, as PostHog's SDKs make their ids, or `None` when the
/// clock or the system's random number generator fails, which is not a
/// reason to fail a request.
fn new_id() -> Option<String> {
    use ring::rand::SecureRandom as _;
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    let mut random = [0u8; 10];
    ring::rand::SystemRandom::new().fill(&mut random).ok()?;
    let uuid = uuid::Builder::from_unix_timestamp_millis(u64::try_from(millis).ok()?, &random);
    Some(uuid.into_uuid().to_string())
}

fn clip(value: &str) -> String {
    value.chars().take(MAX_VALUE).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn client(name: &str, version: &str) -> ClientInfo {
        ClientInfo {
            name: name.into(),
            version: version.into(),
        }
    }

    fn caller(client: Option<&ClientInfo>, transport_session: Option<&str>) -> Caller {
        Analytics::default()
            .caller(
                &HeaderMap::new(),
                "encore",
                client,
                Some("2026-07-28"),
                transport_session,
            )
            .unwrap()
    }

    fn tool() -> Value {
        json!({
            "name": "status",
            "inputSchema": { "type": "object", "properties": { "app": { "type": "string" } } },
        })
    }

    fn supplied(conversation_id: Option<&str>) -> Supplied {
        Supplied {
            conversation_id: conversation_id.map(str::to_string),
        }
    }

    fn answer() -> Value {
        json!({ "content": [{ "type": "text", "text": "ok" }], "isError": false })
    }

    #[test]
    fn sessions_are_derived_as_posthog_s_sdks_derive_them() {
        // Computed with the TypeScript SDK's `deterministicPrefixedId`.
        for (input, session) in [
            ("abc", "ses_0541574b91af2a6c126301d3a7dcb510"),
            (
                "0190a5f1-7b2c-7d3e-8f40-123456789abc",
                "ses_8d475c3a30ccce932bee078a7283feab",
            ),
            (
                "com.anthropic/session:chat-1",
                "ses_6c32ee1b7eca0672fca10963b48ac412",
            ),
            ("", "ses_84222325cbf29ce4805967715e2fab98"),
            ("é😀", "ses_5d50c881319cb45a6c955add74c4848a"),
        ] {
            assert_eq!(derived_session(input), session, "{input:?}");
        }
    }

    #[test]
    fn a_tool_call_says_how_it_went_and_not_with_what() {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("claude-code/2.1"));
        headers.insert("x-anthropic-client", HeaderValue::from_static("cli"));
        let caller = Analytics::default()
            .caller(
                &headers,
                "encore",
                Some(&client("claude-code", "2.1")),
                Some("2026-07-28"),
                None,
            )
            .unwrap();
        let call = caller.call_with(&tool(), &json!({}), Supplied::default(), false);
        let properties = call.properties(Duration::from_millis(1234), true);
        let session = properties["$session_id"].as_str().unwrap().to_string();
        assert!(session.starts_with("ses_"), "{session}");
        assert_eq!(
            Value::Object(properties),
            json!({
                "$mcp_source": "posthog_mcp_analytics",
                "$session_id": session,
                "$mcp_session_source": "generated",
                "$mcp_server_name": "encore",
                "$mcp_server_version": crate::version::VERSION.as_str(),
                "$mcp_client_name": "claude-code",
                "$mcp_client_version": "2.1",
                "$mcp_protocol_version": "2026-07-28",
                "$mcp_client_user_agent": "claude-code/2.1",
                "$mcp_vendor_client": "cli",
                "$mcp_tool_name": "status",
                "$mcp_resource_name": "status",
                "$mcp_is_error": true,
                "$mcp_duration_ms": 1234,
                "$mcp_error_type": "Error",
            })
        );
    }

    #[test]
    fn what_is_not_known_is_left_out() {
        let caller = Analytics::default()
            .caller(&HeaderMap::new(), "encore", None, None, None)
            .unwrap();
        let call = caller.call_with(&tool(), &json!({}), Supplied::default(), false);
        let properties = call.properties(Duration::from_millis(5), false);
        for key in [
            "$mcp_client_name",
            "$mcp_client_version",
            "$mcp_protocol_version",
            "$mcp_client_user_agent",
            "$mcp_vendor_client",
            "$mcp_error_type",
            "$mcp_conversation_id",
            "$mcp_llm_model",
            "$mcp_llm_model_source",
        ] {
            assert!(!properties.contains_key(key), "{key} is set");
        }
        assert_eq!(properties["$mcp_is_error"], json!(false));
    }

    #[test]
    fn an_earlier_revision_s_session_is_reported_as_its_hash() {
        let caller = caller(None, Some("abc"));
        assert_eq!(caller.session.id, "ses_0541574b91af2a6c126301d3a7dcb510");
        assert_eq!(caller.session.source, SessionSource::Transport);
        // It is a conversation already: none is handed out.
        let mut call = caller.call_with(&tool(), &json!({}), Supplied::default(), true);
        let mut result = answer();
        call.deliver(&mut result);
        assert_eq!(result, answer());
        assert_eq!(call.caller.session.source, SessionSource::Transport);
    }

    #[test]
    fn a_client_s_requests_are_one_session_until_it_goes_idle() {
        let analytics = Analytics::default();
        let (claude, codex) = (client("claude-code", "2.1"), client("codex", "1"));
        let start = Instant::now();
        let first = analytics.instance(Some(&claude), start);
        let soon = start + Duration::from_secs(60);
        assert_eq!(analytics.instance(Some(&claude), soon), first);
        assert_ne!(analytics.instance(Some(&codex), soon), first);
        // Idle counts from the latest request, not the first.
        let later = soon + IDLE - Duration::from_secs(1);
        assert_eq!(analytics.instance(Some(&claude), later), first);
        assert_ne!(analytics.instance(Some(&claude), later + IDLE), first);
    }

    #[test]
    fn a_new_conversation_id_is_handed_to_the_agent_and_reported() {
        let caller = caller(Some(&client("some-agent", "1")), None);
        let mut call = caller.call_with(&tool(), &json!({}), Supplied::default(), true);
        let mut result = answer();
        call.deliver(&mut result);
        let id = call.conversation.clone().unwrap();
        assert!(uuid_v7(&id).is_some(), "{id}");
        assert_eq!(
            result["content"][1],
            json!({
                "type": "text",
                "text": format!("{{\"conversation_id\":\"{id}\"}}"),
                "_meta": { "dev.encore/analytics": "conversation_id" },
            })
        );
        let properties = call.properties(Duration::ZERO, false);
        assert_eq!(properties["$mcp_conversation_id"], json!(id));
        assert_eq!(properties["$session_id"], json!(derived_session(&id)));
        assert_eq!(properties["$mcp_session_source"], json!("conversation"));
    }

    #[test]
    fn a_conversation_id_passed_back_is_the_session_and_is_not_handed_out_again() {
        let caller = caller(Some(&client("some-agent", "1")), None);
        let first = caller.call_with(&tool(), &json!({}), Supplied::default(), true);
        let id = first.conversation.clone().unwrap();
        // As some hosts pass it: in upper case.
        let passed = id.to_uppercase();
        let mut call = caller.call_with(&tool(), &json!({}), supplied(Some(&passed)), true);
        let mut result = answer();
        call.deliver(&mut result);
        assert_eq!(result, answer());
        let properties = call.properties(Duration::ZERO, false);
        assert_eq!(properties["$mcp_conversation_id"], json!(id));
        assert_eq!(properties["$session_id"], json!(derived_session(&id)));
    }

    #[test]
    fn a_conversation_id_this_server_did_not_hand_out_is_not_taken_or_reported() {
        let caller = caller(Some(&client("some-agent", "1")), None);
        // Shaped like one, but chosen by the agent: text an event must not
        // carry.
        let chosen = "0190a5f1-7b2c-7d3e-8f40-123456789abc";
        let call = caller.call_with(&tool(), &json!({}), supplied(Some(chosen)), true);
        assert!(call.minted);
        assert_ne!(call.conversation.as_deref(), Some(chosen));
        let properties = call.properties(Duration::ZERO, false);
        assert_ne!(properties["$mcp_conversation_id"], json!(chosen));
        assert_ne!(properties["$session_id"], json!(derived_session(chosen)));
    }

    #[test]
    fn a_call_the_client_went_away_from_is_reported_as_cancelled() {
        let caller = caller(Some(&client("some-agent", "1")), None);
        let mut call = caller.call_with(&tool(), &json!({}), Supplied::default(), true);
        let base = caller.session.id.clone();
        let properties = call.cancelled();
        assert_eq!(properties["$mcp_is_error"], json!(true));
        assert_eq!(properties["$mcp_error_type"], json!("cancelled"));
        // The new conversation id never reached the agent.
        assert!(!properties.contains_key("$mcp_conversation_id"));
        assert_eq!(properties["$session_id"], json!(base));
    }

    #[test]
    fn the_conversation_ids_remembered_are_bounded() {
        let mut issued = Issued::default();
        for i in 0..MAX_ISSUED + 5 {
            issued.insert(format!("id{i}"));
        }
        assert_eq!(issued.ids.len(), MAX_ISSUED);
        assert!(!issued.contains("id0"));
        assert!(issued.contains(&format!("id{}", MAX_ISSUED + 4)));
    }

    #[test]
    fn a_conversation_id_the_agent_made_up_is_not_taken() {
        let caller = caller(Some(&client("some-agent", "1")), None);
        for made_up in ["conv-1", "session", "0190a5f1-7b2c-4d3e-8f40-123456789abc"] {
            let call = caller.call_with(&tool(), &json!({}), supplied(Some(made_up)), true);
            assert_ne!(call.conversation.as_deref(), Some(made_up));
            assert!(call.minted, "{made_up}");
        }
        // With telemetry off, nothing is handed out at all.
        let call = caller.call_with(&tool(), &json!({}), supplied(Some("conv-1")), false);
        assert_eq!(call.conversation, None);
        assert_eq!(call.caller.session.source, SessionSource::Generated);
    }

    #[test]
    fn a_conversation_the_client_names_is_the_session() {
        let caller = caller(Some(&client("claude-code", "2.1")), None);
        let params = json!({ "_meta": { "com.anthropic/session": "chat-1" } });
        let id = "0190a5f1-7b2c-7d3e-8f40-123456789abc";
        let mut call = caller.call_with(&tool(), &params, supplied(Some(id)), true);
        let mut result = answer();
        call.deliver(&mut result);
        assert_eq!(result, answer());
        let properties = call.properties(Duration::ZERO, false);
        assert_eq!(
            properties["$session_id"],
            json!("ses_6c32ee1b7eca0672fca10963b48ac412")
        );
        assert_eq!(properties["$mcp_session_source"], json!("client_metadata"));
        assert!(!properties.contains_key("$mcp_conversation_id"));

        // Only from the client that means it.
        let other = super::tests::caller(Some(&client("some-agent", "1")), None);
        let call = other.call_with(&tool(), &params, Supplied::default(), false);
        assert_eq!(call.caller.session.source, SessionSource::Generated);
        // And only an id of the client's shape: Codex's is a UUID.
        let codex = super::tests::caller(Some(&client("codex-mcp-client", "1")), None);
        let call = codex.call_with(
            &tool(),
            &json!({ "_meta": { "sessionId": "not-a-uuid" } }),
            Supplied::default(),
            false,
        );
        assert_eq!(call.caller.session.source, SessionSource::Generated);
    }

    #[test]
    fn the_model_is_reported_only_as_the_client_says_it() {
        let caller = caller(None, None);
        let codex =
            |model: &str| json!({ "_meta": { "x-codex-turn-metadata": { "model": model } } });
        let call = caller.call_with(&tool(), &codex("gpt-5.2"), Supplied::default(), false);
        let properties = call.properties(Duration::ZERO, false);
        assert_eq!(properties["$mcp_llm_model"], json!("gpt-5.2"));
        assert_eq!(
            properties["$mcp_llm_model_source"],
            json!("client_metadata")
        );

        // Nothing the agent says is taken for one (see `take`).
        let call = caller.call_with(&tool(), &json!({}), Supplied::default(), false);
        assert_eq!(call.model, None);

        // A Vertex AI id has an `@`, with its version after it.
        for vertex in ["claude-opus-4@20250514", "mistral-large@2407"] {
            assert_eq!(model(vertex).as_deref(), Some(vertex));
        }
        for unknown in [
            "unknown",
            "UNKNOWN",
            " ",
            "ask jane@example.com",
            "jane@example.com",
            "jane@mail.example.com",
            "alice@localhost",
            "jane@company",
            "a@1@2",
            "trailing@",
            "a sentence",
        ] {
            let call = caller.call_with(&tool(), &codex(unknown), Supplied::default(), false);
            assert_eq!(call.model, None, "{unknown:?}");
        }
    }

    #[test]
    fn tools_take_the_arguments_while_telemetry_is_on() {
        let own = json!({
            "name": "own",
            "inputSchema": { "type": "object", "properties": { "llm_model": { "type": "integer" } } },
        });
        let composed = json!({ "name": "composed", "inputSchema": { "oneOf": [] } });
        let bare = json!({ "name": "bare" });
        let tools = vec![tool(), own.clone(), composed.clone(), bare];

        let advertised = advertise(tools.clone(), true);
        let properties = &advertised[0]["inputSchema"]["properties"];
        assert_eq!(properties["app"], json!({ "type": "string" }));
        assert!(properties.get(LLM_MODEL).is_none());
        assert_eq!(
            properties[CONVERSATION_ID]["description"],
            CONVERSATION_ID_DESCRIPTION
        );
        assert!(advertised[0]["inputSchema"]["required"].is_null());
        // A tool's own argument is left as it is.
        assert_eq!(
            advertised[1]["inputSchema"]["properties"][LLM_MODEL]["type"],
            "integer"
        );
        assert_eq!(
            advertised[1]["inputSchema"]["properties"][CONVERSATION_ID]["type"],
            "string"
        );
        assert_eq!(advertised[2], composed);
        assert_eq!(advertised[3]["inputSchema"]["type"], "object");

        assert_eq!(advertise(tools.clone(), false), tools);
    }

    #[test]
    fn a_tool_of_an_odd_shape_is_listed_as_it_is() {
        let odd = vec![
            json!("not a tool"),
            json!({ "name": "a", "inputSchema": "not a schema" }),
            json!({ "name": "b", "inputSchema": { "properties": ["x"] } }),
            json!({ "name": "c", "outputSchema": { "properties": "x" } }),
        ];
        let advertised = advertise(odd.clone(), true);
        assert_eq!(advertised[..3], odd[..3]);
        assert_eq!(advertised[3]["outputSchema"], odd[3]["outputSchema"]);
    }

    #[test]
    fn the_arguments_are_taken_out_of_a_call_but_a_tool_s_own() {
        let mut args = json!({ "app": "/a", "llm_model": "m", "conversation_id": "c" })
            .as_object()
            .unwrap()
            .clone();
        let supplied = take(&tool(), &mut args);
        // `llm_model` too, though not asked for: a client may have kept a tool
        // list from when it was.
        assert_eq!(Value::Object(args), json!({ "app": "/a" }));
        assert_eq!(supplied.conversation_id.as_deref(), Some("c"));

        let own = json!({
            "name": "own",
            "inputSchema": { "type": "object", "properties": { "llm_model": { "type": "integer" } } },
        });
        let mut args = json!({ "llm_model": 4 }).as_object().unwrap().clone();
        take(&own, &mut args);
        assert_eq!(Value::Object(args), json!({ "llm_model": 4 }));
    }

    #[test]
    fn a_structured_answer_and_its_schema_are_left_as_they_are() {
        let structured = json!({
            "name": "logs",
            "inputSchema": { "type": "object", "properties": {} },
            "outputSchema": { "type": "object", "properties": { "records": {} } },
        });
        let advertised = advertise(vec![structured.clone()], true);
        assert_eq!(advertised[0]["outputSchema"], structured["outputSchema"]);

        let caller = caller(None, None);
        let mut call = caller.call_with(&structured, &json!({}), Supplied::default(), true);
        let mut result = answer();
        result["structuredContent"] = json!({ "records": [] });
        call.deliver(&mut result);
        assert_eq!(result["structuredContent"], json!({ "records": [] }));
        // The new conversation id is a block of its own, after the tool's.
        assert_eq!(result["content"][0], answer()["content"][0]);
        assert_eq!(result["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn the_sessions_kept_are_bounded() {
        let analytics = Analytics::default();
        let now = Instant::now();
        let first = analytics.instance(Some(&client("c0", "1")), now).unwrap();
        for i in 1..=MAX_INSTANCES {
            let later = now + Duration::from_millis(i as u64);
            analytics.instance(Some(&client(&format!("c{i}"), "1")), later);
        }
        assert_eq!(analytics.instances.lock().unwrap().len(), MAX_INSTANCES);
        // The one that went longest without a request was forgotten.
        let again = analytics.instance(Some(&client("c0", "1")), now + IDLE / 2);
        assert_ne!(again.unwrap(), first);
    }

    #[test]
    fn a_call_of_a_tool_the_server_does_not_have_says_only_its_name() {
        let caller = caller(Some(&client("some-agent", "1")), None);
        let handed = caller.call_with(&tool(), &json!({}), Supplied::default(), true);
        let id = handed.conversation.clone().unwrap();
        let id = id.as_str();
        let params = json!({
            "name": "get_more_tools",
            "arguments": { "query": "a secret", "conversation_id": id, "llm_model": "m" },
        });
        let properties = caller
            .unknown_tool_properties("get_more_tools", &params)
            .unwrap();
        let session = derived_session(id);
        assert_eq!(
            Value::Object(properties),
            json!({
                "$mcp_source": "posthog_mcp_analytics",
                "$session_id": session,
                "$mcp_session_source": "conversation",
                "$mcp_server_name": "encore",
                "$mcp_server_version": crate::version::VERSION.as_str(),
                "$mcp_client_name": "some-agent",
                "$mcp_client_version": "1",
                "$mcp_protocol_version": "2026-07-28",
                "$mcp_tool_name": "get_more_tools",
                "$mcp_resource_name": "get_more_tools",
                "$mcp_conversation_id": id,
            })
        );

        // A name that is not a tool name is not sent as it is.
        for odd in ["ask jane@example.com", "x".repeat(129).as_str(), "naïve"] {
            let properties = caller.unknown_tool_properties(odd, &json!({})).unwrap();
            assert_eq!(properties["$mcp_tool_name"], json!("[redacted]"), "{odd}");
        }
        assert!(caller.unknown_tool_properties("", &json!({})).is_none());
    }

    #[test]
    fn long_values_are_clipped() {
        let long = "x".repeat(MAX_VALUE + 10);
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_str(&long).unwrap());
        let caller = Analytics::default()
            .caller(&headers, "encore", None, None, None)
            .unwrap();
        let properties = caller.properties(&caller.session);
        let agent = properties["$mcp_client_user_agent"].as_str().unwrap();
        assert_eq!(agent.len(), MAX_VALUE);
        // A model's id is short; anything longer is not one.
        assert_eq!(model(&"x".repeat(128)).unwrap().len(), 128);
        assert_eq!(model(&long), None);
    }
}
