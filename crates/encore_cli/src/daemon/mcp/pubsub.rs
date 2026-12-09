//! The Pub/Sub tools: publishing to the app's topics, what waits on its
//! subscriptions, the history of what was published, and pausing, discarding
//! and releasing — on the namespace's local broker, which keeps its messages
//! whether or not the app is running.

use std::collections::BTreeMap;
use std::path::PathBuf;

use encore_infra_emu::nsq::{self, DeliveryState};
use serde_json::{Map, Value, json};

use super::{Tools, flag, number, text};
use crate::daemon::infra::pubsub::{AppPubSub, Payload, open_envelope, seal_envelope};

/// How many of a subscription's waiting messages `pubsub_queues` shows when
/// it is not told.
const MESSAGES_DEFAULT: u64 = 5;
/// How many messages `pubsub_history` lists when it is not told.
const HISTORY_DEFAULT: u64 = 20;
/// The most messages a listing takes from the broker, whatever it is asked
/// for: the API's page size.
const MAX_MESSAGES: u64 = 1000;
/// How much of a message's body `pubsub_message` shows, in characters: well
/// within the tool's output, with room for the attempts after it.
const BODY_SHOWN: usize = 16 * 1024;

impl Tools {
    /// The app's Pub/Sub, as its source declares it, on the broker of its
    /// namespace. With `open`, the app's session is opened first, so that a
    /// subscriber with messages waiting is started.
    async fn pubsub_app(&self, open: bool) -> Result<AppPubSub, String> {
        let app_root = PathBuf::from(self.app_root()?);
        if open {
            self.open().await?.control().sync().await;
        }
        let meta = crate::daemon::app_meta(&self.daemon.workspaces, &app_root)
            .await
            .map_err(|status| status.message().to_string())?;
        let cluster = crate::daemon::run::namespace::cluster_id_with_namespace(&app_root, None);
        let bindings = crate::daemon::settings_bindings(&app_root)
            .map_err(|status| status.message().to_string())?;
        AppPubSub::open(&meta, &cluster, &bindings)
            .await
            .map_err(|err| err.to_string())
    }

    /// Rebuilds the stale services first, unless `rebuild` is false, as
    /// `call` does: a subscriber is to handle a message with the code as it
    /// is, not the build it happens to be running. Returns a note naming those
    /// on an older build all the same, for the end of the answer: left so, or
    /// whose rebuild failed or did not finish.
    async fn rebuild_first(&self, args: &Map<String, Value>) -> Result<String, String> {
        let workspace = self.serving().await?;
        let stale = match flag(args, "rebuild").unwrap_or(true) {
            true => {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
                crate::daemon::workspace::call::rebuild_and_wait(&workspace, deadline).await
            }
            // What is stale once the source as it is now has been taken in:
            // with no client attached, an edit may not have been parsed yet.
            false => {
                workspace.sync().await;
                workspace.hub().with_state(|s| s.stale_services().to_vec())
            }
        };
        Ok(stale_note(&stale))
    }

    pub(super) async fn pubsub_publish(&self, args: &Map<String, Value>) -> Result<String, String> {
        let topic = text(args, "topic").ok_or("`topic` is required")?;
        let message = args
            .get("message")
            .cloned()
            .ok_or("`message` is required: the message, as the topic's payload")?;
        let attrs: BTreeMap<String, String> = match args.get("attributes") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(Value::Object(attrs)) => attrs
                .iter()
                .map(|(key, value)| match value {
                    Value::String(text) => (key.clone(), text.clone()),
                    other => (key.clone(), other.to_string()),
                })
                .collect(),
            Some(_) => return Err("`attributes` is an object of strings".to_string()),
        };
        let ordering_key = text(args, "ordering_key");
        let stale = self.rebuild_first(args).await?;
        let app = self.pubsub_app(true).await?;
        let declared = app.topic(&topic)?;
        // As the SDK's publisher writes a message: its id, attributes and body.
        let (id, body) = seal_envelope(declared, message, &attrs, ordering_key.as_deref())?;
        let published = app
            .nsqd()
            .publish(&declared.nsq, body.into())
            .await
            .map_err(|err| err.to_string())?;
        let subscriptions = declared.delivered_to(&published);
        let said = match subscriptions.as_slice() {
            [] if declared.subscriptions.is_empty() => {
                format!("published {id} to {topic}, which has no subscriptions\n")
            }
            [] => format!(
                "published {id} to {topic}; no subscription's filter matches it, so it was \
                 delivered to none\n"
            ),
            subs => format!(
                "published {id} to {topic}; delivered to {}. `pubsub_queues` shows what is \
                 still waiting, `pubsub_message` what became of it, `logs` what the \
                 subscribers did\n",
                subs.join(", ")
            ),
        };
        Ok(format!("{said}{stale}"))
    }

    pub(super) async fn pubsub_queues(&self, args: &Map<String, Value>) -> Result<String, String> {
        let app = self.pubsub_app(false).await?;
        let only_topic = text(args, "topic");
        let only_subscription = text(args, "subscription");
        let shown = number(args, "messages")
            .unwrap_or(MESSAGES_DEFAULT)
            .min(MAX_MESSAGES) as usize;
        if let Some(topic) = &only_topic {
            app.topic(topic)?;
        }

        let summaries = app.nsqd().channels().await;
        let mut out = String::new();
        for topic in &app.topics {
            if only_topic.as_ref().is_some_and(|only| *only != topic.name) {
                continue;
            }
            if let Some(remapped) = &topic.remapped {
                out.push_str(&format!(
                    "{}\n",
                    crate::daemon::infra::pubsub::refusal(&topic.name, remapped)
                ));
                continue;
            }
            let topic_paused = app.nsqd().topic_paused(&topic.nsq).unwrap_or(false);
            for sub in &topic.subscriptions {
                if only_subscription
                    .as_ref()
                    .is_some_and(|only| *only != sub.name)
                {
                    continue;
                }
                let name = format!("{} → {}", topic.name, sub.name);
                let Some(channel) = summaries
                    .iter()
                    .find(|c| c.topic == topic.nsq && c.channel == sub.nsq)
                else {
                    out.push_str(&format!("{name}: nothing waiting\n"));
                    continue;
                };
                let paused = match (topic_paused, channel.paused) {
                    (true, _) => " · paused (its topic is)",
                    (false, true) => " · paused",
                    (false, false) => "",
                };
                out.push_str(&format!(
                    "{name}: {} waiting, {} retrying, {} in flight, {} dead{paused}\n",
                    channel.waiting, channel.retrying, channel.in_flight, channel.dead,
                ));
                let page = app
                    .nsqd()
                    .queue(&topic.nsq, &sub.nsq, Vec::new(), 0, shown)
                    .await
                    .map_err(|err| err.to_string())?;
                for message in &page.messages {
                    out.push_str(&format!(
                        "  {}  {} · attempt {}{}{}  {}\n",
                        message.key.clone().unwrap_or_else(|| message.id.clone()),
                        message.state.as_str(),
                        message.attempts,
                        match &message.ordering_key {
                            Some(key) => format!(" · ordering key {key:?}"),
                            None => String::new(),
                        },
                        if message.discarding {
                            " · discarding"
                        } else {
                            ""
                        },
                        message.preview.as_deref().unwrap_or_default(),
                    ));
                }
                if page.total > page.messages.len() as u64 {
                    out.push_str(&format!(
                        "  … and {} more\n",
                        page.total - page.messages.len() as u64
                    ));
                }
            }
        }
        if out.is_empty() {
            out.push_str("no subscription matches\n");
        }
        Ok(super::clip(&out, super::MAX_TEXT))
    }

    pub(super) async fn pubsub_history(&self, args: &Map<String, Value>) -> Result<String, String> {
        let app = self.pubsub_app(false).await?;
        let mut query = nsq::HistoryQuery {
            before: text(args, "before"),
            limit: number(args, "messages")
                .unwrap_or(HISTORY_DEFAULT)
                .min(MAX_MESSAGES) as usize,
            ..Default::default()
        };
        match (text(args, "topic"), text(args, "subscription")) {
            (None, None) => {}
            (None, Some(_)) => return Err("a `subscription` is named with its `topic`".into()),
            (Some(topic), None) => query.topic = Some(app.topic(&topic)?.nsq.clone()),
            (Some(topic), Some(sub)) => {
                let (topic, sub) = app.subscription(&topic, &sub)?;
                query.topic = Some(topic.nsq.clone());
                query.channel = Some(sub.nsq.clone());
            }
        }
        let messages = app
            .nsqd()
            .history(query)
            .await
            .map_err(|err| err.to_string())?;
        if messages.is_empty() {
            return Ok("nothing has been published\n".to_string());
        }
        let mut out = String::new();
        for message in &messages {
            out.push_str(&format!(
                "{}  {}  {}  {}\n",
                message.key.as_deref().unwrap_or(&message.id),
                app.topic_name(&message.topic),
                time(message.published_unix_ns),
                message.preview.as_deref().unwrap_or_default(),
            ));
            for delivery in &message.deliveries {
                out.push_str(&format!(
                    "  → {}: {}{}\n",
                    app.subscription_name(&message.topic, &delivery.channel),
                    delivery.state.as_str(),
                    attempts(delivery.attempts),
                ));
            }
        }
        if let Some(last) = messages.last() {
            out.push_str(&format!(
                "(newest first; pass `before`: {:?} for older)\n",
                last.key.as_deref().unwrap_or(&last.id)
            ));
        }
        Ok(super::clip(&out, super::MAX_TEXT))
    }

    pub(super) async fn pubsub_message(&self, args: &Map<String, Value>) -> Result<String, String> {
        let id = text(args, "id").ok_or("`id` is required")?;
        let app = self.pubsub_app(false).await?;
        let detail = app
            .nsqd()
            .message(&id)
            .await
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("there is no message {id}: it may have been purged"))?;
        let summary = &detail.summary;
        let mut out = format!(
            "{} on {}, published {} ({} bytes)\n",
            summary.key.as_deref().unwrap_or(&summary.id),
            app.topic_name(&summary.topic),
            time(summary.published_unix_ns),
            summary.size,
        );
        if let Some(key) = &summary.ordering_key {
            out.push_str(&format!(
                "ordering key: {key:?} (delivered after the messages published with it before)\n"
            ));
        }
        match open_envelope(&detail.body) {
            Some(envelope) => {
                if !envelope.attrs.is_empty() {
                    out.push_str(&format!("attributes: {}\n", json!(envelope.attrs)));
                }
                out.push_str(&format!(
                    "body: {}\n",
                    shown(&match &envelope.payload {
                        Payload::Json(value) =>
                            serde_json::to_string_pretty(value).unwrap_or_default(),
                        Payload::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                    })
                ));
            }
            None => out.push_str(&format!(
                "body: {}\n",
                shown(&String::from_utf8_lossy(&detail.body))
            )),
        }
        for delivery in &summary.deliveries {
            out.push_str(&format!(
                "→ {}: {}{}\n",
                app.subscription_name(&summary.topic, &delivery.channel),
                delivery.state.as_str(),
                attempts(delivery.attempts),
            ));
            for attempt in &delivery.attempt_log {
                let ended = match (attempt.outcome, attempt.ended_unix_ns) {
                    (Some(outcome), Some(ended)) => format!(
                        "{} after {}ms",
                        outcome.as_str(),
                        (ended - attempt.started_unix_ns).max(0) / 1_000_000
                    ),
                    _ => "in flight".to_string(),
                };
                out.push_str(&format!(
                    "    attempt {} at {}: {ended}\n",
                    attempt.attempt,
                    time(attempt.started_unix_ns),
                ));
            }
        }
        Ok(super::clip(&out, super::MAX_TEXT))
    }

    pub(super) async fn pubsub_pause(
        &self,
        args: &Map<String, Value>,
        paused: bool,
    ) -> Result<String, String> {
        let app = self.pubsub_app(false).await?;
        let (topic, channel, what) = target(&app, args)?;
        if paused {
            app.nsqd().pause(&topic, channel.as_deref()).await
        } else {
            app.nsqd().resume(&topic, channel.as_deref()).await
        }
        .map_err(|err| err.to_string())?;
        Ok(if paused {
            format!(
                "paused {what}: what is published still queues, and nothing is delivered \
                 until it is resumed\n"
            )
        } else {
            format!("resumed {what}\n")
        })
    }

    pub(super) async fn pubsub_discard(&self, args: &Map<String, Value>) -> Result<String, String> {
        let app = self.pubsub_app(false).await?;
        let (topic, channel, what) = target(&app, args)?;
        let selection = selection(args)?;
        if selection.messages.is_empty() && selection.states.is_empty() && !all(args) {
            return Err(
                "name the messages to discard (`ids`), the states to discard (`states`), or \
                 pass `all`: true to discard everything queued"
                    .to_string(),
            );
        }
        let count = app
            .nsqd()
            .discard(&topic, channel.as_deref(), &selection)
            .await
            .map_err(|err| err.to_string())?;
        Ok(format!(
            "discarded {count} message(s) from {what}; one in flight goes once its attempt ends\n"
        ))
    }

    pub(super) async fn pubsub_release(&self, args: &Map<String, Value>) -> Result<String, String> {
        let stale = self.rebuild_first(args).await?;
        let app = self.pubsub_app(true).await?;
        let (topic, channel, what) = target(&app, args)?;
        let selection = selection(args)?;
        if let Some(state) = selection
            .states
            .iter()
            .find(|s| !matches!(s, DeliveryState::Dead | DeliveryState::Retrying))
        {
            return Err(format!(
                "only dead and retrying messages can be released (got {})",
                state.as_str()
            ));
        }
        let count = app
            .nsqd()
            .release(&topic, channel.as_deref(), &selection)
            .await
            .map_err(|err| err.to_string())?;
        Ok(format!(
            "released {count} message(s) of {what}: waiting again, attempts counted from zero\n\
             {stale}"
        ))
    }
}

/// The broker's names for the `topic` (and `subscription`) the arguments
/// name, and how to say which it is.
fn target(
    app: &AppPubSub,
    args: &Map<String, Value>,
) -> Result<(String, Option<String>, String), String> {
    let topic = text(args, "topic").ok_or("`topic` is required")?;
    match text(args, "subscription") {
        None => {
            let declared = app.topic(&topic)?;
            Ok((
                declared.nsq.clone(),
                None,
                format!("every subscription of {topic}"),
            ))
        }
        Some(sub) => {
            let (declared, sub_declared) = app.subscription(&topic, &sub)?;
            Ok((
                declared.nsq.clone(),
                Some(sub_declared.nsq.clone()),
                format!("{topic} → {sub}"),
            ))
        }
    }
}

fn all(args: &Map<String, Value>) -> bool {
    args.get("all").and_then(Value::as_bool).unwrap_or(false)
}

/// The messages (`ids`) and `states` the arguments name.
fn selection(args: &Map<String, Value>) -> Result<nsq::Selection, String> {
    let strings = |key: &str| -> Result<Vec<String>, String> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::String(one)) => Ok(vec![one.clone()]),
            Some(Value::Array(many)) => many
                .iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<_>>()
                .ok_or(format!("`{key}` is a list of strings")),
            Some(_) => Err(format!("`{key}` is a list of strings")),
        }
    };
    let states = strings("states")?
        .iter()
        .map(|s| match s.as_str() {
            "waiting" => Ok(DeliveryState::Waiting),
            "retrying" => Ok(DeliveryState::Retrying),
            "in_flight" | "in flight" => Ok(DeliveryState::InFlight),
            "dead" => Ok(DeliveryState::Dead),
            other => Err(format!(
                "invalid queued message state {other:?}: expected waiting, retrying, in_flight, or dead"
            )),
        })
        .collect::<Result<_, _>>()?;
    Ok(nsq::Selection {
        messages: strings("ids")?,
        states,
    })
}

fn attempts(n: u16) -> String {
    match n {
        0 => String::new(),
        1 => " after 1 attempt".to_string(),
        n => format!(" after {n} attempts"),
    }
}

/// A Unix time in nanoseconds, as UTC to the millisecond.
fn time(unix_ns: i64) -> String {
    chrono::DateTime::from_timestamp_nanos(unix_ns)
        .format("%Y-%m-%d %H:%M:%S%.3f UTC")
        .to_string()
}

/// A body, cut short when it is long.
fn shown(body: &str) -> String {
    match body.char_indices().nth(BODY_SHOWN) {
        Some((end, _)) => format!("{}… (cut short; the API has all of it)", &body[..end]),
        None => body.to_string(),
    }
}

/// The Pub/Sub tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let topic = json!({ "type": "string", "description": "The topic's Encore name." });
    let subscription = json!({
        "type": "string",
        "description": "The subscription's Encore name; every subscription of the topic when left out."
    });
    let ids = json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "These messages, by the id `pubsub_publish` or the app's publish() returned."
    });
    vec![
        json!({
            "name": "pubsub_publish",
            "description": "Publish a message to one of the app's Pub/Sub topics on the local \
                broker, as the app's own code would: each of the topic's subscriptions is \
                delivered it, and a subscribing service that is not running is started. \
                A message is at most 10 MiB. A message to an ordered topic needs an ordering \
                key, and is delivered after those published with the same key before it. \
                `logs` shows what the subscribers did with it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "topic": topic,
                    "message": { "description": "The message: the topic's payload, as JSON." },
                    "attributes": { "type": "object", "additionalProperties": { "type": "string" }, "description": "The message's attributes." },
                    "ordering_key": { "type": "string", "description": "The message's ordering key: required on an ordered topic, refused on any other." },
                    "rebuild": { "type": "boolean", "description": "Rebuild stale services first, as `call` does, so the subscribers run the code as it is. Default true." }
                },
                "required": ["topic", "message"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "pubsub_queues",
            "description": "What waits on each of the app's Pub/Sub subscriptions on the local \
                broker: how many messages are waiting, retrying after failing, in flight with \
                the subscriber, and dead (failed on every attempt it was allowed), whether it \
                is paused, and the first few messages. The broker keeps its messages while \
                the app is not running.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "topic": { "type": "string", "description": "Only this topic's subscriptions." },
                    "subscription": { "type": "string", "description": "Only this subscription." },
                    "messages": { "type": "integer", "description": "How many queued messages to show for each. Defaults to 5." }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pubsub_history",
            "description": "The messages published to the app's topics, newest first, and \
                where each stands on each subscription: acked, retrying, dead, discarded. \
                Kept for at most 7 days after every subscription is done with them \
                (the oldest go sooner past 1 GiB of history).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "topic": { "type": "string", "description": "Only this topic's messages." },
                    "subscription": { "type": "string", "description": "Only the messages of this subscription of `topic`." },
                    "before": { "type": "string", "description": "Only messages older than this one: to page back." },
                    "messages": { "type": "integer", "description": "How many to list. Defaults to 20." }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pubsub_message",
            "description": "Inspect a single published Pub/Sub message, including its attributes, \
                body, and every delivery attempt across subscriptions (timestamp and whether it \
                was acked, failed, timed out, or interrupted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The message's id, as published or as listed." }
                },
                "required": ["id"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pubsub_pause",
            "description": "Pause delivery to a subscription, or to every subscription of a \
                topic. What is published still queues; deliveries in flight finish. The \
                pause lasts until `pubsub_resume`, the app restarting or not.",
            "inputSchema": {
                "type": "object",
                "properties": { "topic": topic, "subscription": subscription },
                "required": ["topic"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pubsub_resume",
            "description": "Resume delivery that `pubsub_pause` paused. A subscription whose \
                topic is paused stays paused until the topic is resumed.",
            "inputSchema": {
                "type": "object",
                "properties": { "topic": topic, "subscription": subscription },
                "required": ["topic"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pubsub_discard",
            "description": "Discard queued messages from a subscription, or from every \
                subscription of a topic: by id, by state, or all of them. One in flight is \
                discarded once its attempt ends. Discarded messages stay in the history.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "topic": topic,
                    "subscription": subscription,
                    "ids": ids,
                    "states": {
                        "type": "array",
                        "items": { "type": "string", "enum": ["waiting", "retrying", "in_flight", "dead"] },
                        "description": "Only messages in these states."
                    },
                    "all": { "type": "boolean", "description": "Discard everything queued, when neither `ids` nor `states` is given." }
                },
                "required": ["topic"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pubsub_release",
            "description": "Release dead messages (and retrying ones) of a subscription, or of \
                every subscription of a topic, to be delivered again with their attempts \
                counted from zero: what to do once the bug that killed them is fixed. A \
                subscriber that is not running is started.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "topic": topic,
                    "subscription": subscription,
                    "ids": ids,
                    "states": {
                        "type": "array",
                        "items": { "type": "string", "enum": ["dead", "retrying"] },
                        "description": "Only messages in these states. Both when left out."
                    },
                    "rebuild": { "type": "boolean", "description": "Rebuild stale services first, as `call` does, so the subscribers run the fixed code. Default true." }
                },
                "required": ["topic"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false },
        }),
    ]
}

/// The note naming the services that handle a message on a build older than
/// the source: empty when there are none.
fn stale_note(stale: &[String]) -> String {
    match stale {
        [] => String::new(),
        names => format!(
            "note: {} running an outdated build; subscribers may handle this message with older \
             code (run `status` to see why each is stale)\n",
            names.join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_subscriber_is_named() {
        assert_eq!(stale_note(&[]), "");
        assert_eq!(
            stale_note(&["email".to_string()]),
            "note: email running an outdated build; subscribers may handle this message with older \
             code (run `status` to see why each is stale)\n"
        );
    }

    #[test]
    fn a_selection_names_messages_and_queued_states() {
        let args = |v: Value| v.as_object().unwrap().clone();
        let picked = selection(&args(json!({ "ids": ["a", "b"], "states": ["dead"] }))).unwrap();
        assert_eq!(picked.messages, ["a", "b"]);
        assert_eq!(picked.states, [DeliveryState::Dead]);
        assert_eq!(
            selection(&args(json!({ "ids": "a" }))).unwrap().messages,
            ["a"]
        );
        assert!(selection(&args(json!({ "states": ["acked"] }))).is_err());
    }

    #[test]
    fn a_long_body_is_cut_short() {
        let long = "a".repeat(BODY_SHOWN + 10);
        assert!(shown(&long).ends_with("(cut short; the API has all of it)"));
        assert_eq!(shown("short"), "short");
    }
}
