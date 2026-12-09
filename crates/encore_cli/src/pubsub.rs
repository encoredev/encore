//! `encore pubsub`: the app's local Pub/Sub broker — what waits on each
//! subscription, what became of each message, and pausing, discarding and
//! releasing — whether or not the app is running.

use std::collections::HashMap;

use clap::{Args, Subcommand, ValueEnum};
use encore_daemon_api as v3;
use v3::{PubSubAttemptOutcome, PubSubMessageState};

use crate::{api_error, daemon_api, find_app_root, human_bytes, print_table, runtime, workspace};

#[derive(Subcommand)]
pub enum PubSubCommands {
    /// List topics and subscriptions
    ///
    /// Lists the app's topics and subscriptions along with pending message
    /// counts for each.
    #[command(alias = "ls")]
    List {
        #[command(flatten)]
        ns: Namespace,
    },
    /// List pending messages for a subscription
    Queue {
        /// Topic name
        topic: String,
        /// Subscription name
        subscription: String,
        /// Only include messages in these states
        #[arg(long = "state", value_enum)]
        states: Vec<QueuedState>,
        /// Maximum number of messages to list
        #[arg(short, long, default_value_t = 100)]
        limit: u32,
        #[command(flatten)]
        ns: Namespace,
    },
    /// List published message history
    ///
    /// Lists published messages newest first along with their delivery status.
    History {
        /// Only include messages from this topic
        topic: Option<String>,
        /// Only include messages for this subscription
        subscription: Option<String>,
        /// Only include messages published before this message ID
        #[arg(long)]
        before: Option<String>,
        /// Maximum number of messages to list
        #[arg(short, long, default_value_t = 20)]
        limit: u32,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Show details for a single message
    ///
    /// Displays a message's attributes, JSON body, and delivery attempt log.
    Show {
        /// Message ID
        id: String,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Publish a message to a topic
    Publish {
        /// Topic name
        topic: String,
        /// Message payload as JSON
        message: String,
        /// Message attribute as `key=value` (repeatable)
        #[arg(long = "attr")]
        attrs: Vec<String>,
        /// Ordering key (required for ordered topics)
        #[arg(long)]
        ordering_key: Option<String>,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Pause message delivery
    ///
    /// Pauses delivery to a subscription, or to all subscriptions on a topic.
    /// Newly published messages continue to queue until resumed.
    Pause {
        /// Topic name
        topic: String,
        /// Subscription name (defaults to all subscriptions on the topic)
        subscription: Option<String>,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Resume message delivery
    Resume {
        /// Topic name
        topic: String,
        /// Subscription name (defaults to all subscriptions on the topic)
        subscription: Option<String>,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Discard queued messages
    ///
    /// Deletes queued messages. In-flight messages are discarded once their
    /// current attempt finishes.
    Discard {
        /// Topic name
        topic: String,
        /// Subscription name (defaults to all subscriptions on the topic)
        subscription: Option<String>,
        #[command(flatten)]
        pick: Pick,
        /// Discard all queued messages when no `--id` or `--state` filter is given
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Redeliver dead or retrying messages
    ///
    /// Requeues dead (and retrying) messages for delivery with their attempt
    /// count reset to zero.
    Release {
        /// Topic name
        topic: String,
        /// Subscription name (defaults to all subscriptions on the topic)
        subscription: Option<String>,
        #[command(flatten)]
        pick: Pick,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Purge completed message history
    ///
    /// Removes history for messages that all subscriptions have finished
    /// processing.
    Purge {
        /// Only purge history for this topic
        topic: Option<String>,
        #[command(flatten)]
        ns: Namespace,
    },
}

#[derive(Args)]
pub struct Namespace {
    /// Infra namespace whose broker to use (defaults to the workspace's namespace)
    #[arg(short, long)]
    namespace: Option<String>,
}

#[derive(Args)]
pub struct Pick {
    /// Message ID to target (repeatable)
    #[arg(long = "id")]
    ids: Vec<String>,
    /// Only target messages in this state (repeatable)
    #[arg(long = "state", value_enum)]
    states: Vec<QueuedState>,
}

/// A state a queued message is in.
#[derive(Clone, Copy, ValueEnum)]
pub enum QueuedState {
    Waiting,
    Retrying,
    InFlight,
    Dead,
}

impl QueuedState {
    fn proto(self) -> buffa::EnumValue<PubSubMessageState> {
        match self {
            QueuedState::Waiting => PubSubMessageState::PUB_SUB_MESSAGE_STATE_WAITING,
            QueuedState::Retrying => PubSubMessageState::PUB_SUB_MESSAGE_STATE_RETRYING,
            QueuedState::InFlight => PubSubMessageState::PUB_SUB_MESSAGE_STATE_IN_FLIGHT,
            QueuedState::Dead => PubSubMessageState::PUB_SUB_MESSAGE_STATE_DEAD,
        }
        .into()
    }
}

/// Runs an `encore pubsub` subcommand.
pub fn run(cmd: PubSubCommands) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let pubsub = &api.pubsub;
        match cmd {
            PubSubCommands::List { ns } => {
                let topics = pubsub
                    .list_topics(v3::ListPubSubTopicsRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.ListTopics", err))?
                    .into_owned()
                    .topics;
                if topics.is_empty() {
                    println!("this application has no Pub/Sub topics");
                    return Ok(());
                }
                let mut rows = Vec::new();
                for topic in &topics {
                    if topic.subscriptions.is_empty() {
                        rows.push(vec![topic.name.clone(), "-".into(), String::new()]);
                    }
                    for sub in &topic.subscriptions {
                        let paused = if topic.paused {
                            "paused (topic)"
                        } else if sub.paused {
                            "paused"
                        } else {
                            ""
                        };
                        rows.push(vec![
                            topic.name.clone(),
                            sub.name.clone(),
                            sub.service.clone(),
                            sub.waiting.to_string(),
                            sub.retrying.to_string(),
                            sub.in_flight.to_string(),
                            sub.dead.to_string(),
                            paused.to_string(),
                        ]);
                    }
                }
                print_table(
                    &[
                        "TOPIC",
                        "SUBSCRIPTION",
                        "SERVICE",
                        "WAITING",
                        "RETRYING",
                        "IN FLIGHT",
                        "DEAD",
                        "",
                    ],
                    rows,
                );
            }
            PubSubCommands::Queue {
                topic,
                subscription,
                states,
                limit,
                ns,
            } => {
                let page = pubsub
                    .list_queued(v3::ListQueuedPubSubMessagesRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        topic,
                        subscription,
                        states: states.into_iter().map(QueuedState::proto).collect(),
                        limit,
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.ListQueued", err))?
                    .into_owned();
                if page.messages.is_empty() {
                    println!("nothing is queued");
                    return Ok(());
                }
                // An ordering key column only for an ordered topic's messages.
                let ordered = page.messages.iter().any(|m| m.ordering_key.is_some());
                let rows = page
                    .messages
                    .iter()
                    .map(|m| {
                        let mut state = state(m.state).to_string();
                        if m.discarding {
                            state.push_str(" (discarding)");
                        }
                        let mut row = vec![m.id.clone()];
                        if ordered {
                            row.push(m.ordering_key.clone().unwrap_or_default());
                        }
                        row.extend([
                            state,
                            m.attempts.to_string(),
                            time(m.published_unix_ms),
                            human_bytes(m.size),
                            m.preview.clone(),
                        ]);
                        row
                    })
                    .collect();
                let mut header = vec!["ID"];
                if ordered {
                    header.push("ORDERING KEY");
                }
                header.extend(["STATE", "ATTEMPTS", "PUBLISHED", "SIZE", "MESSAGE"]);
                print_table(&header, rows);
                if page.total > page.messages.len() as u64 {
                    println!("… and {} more", page.total - page.messages.len() as u64);
                }
            }
            PubSubCommands::History {
                topic,
                subscription,
                before,
                limit,
                ns,
            } => {
                let messages = pubsub
                    .history(v3::PubSubHistoryRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        topic: topic.unwrap_or_default(),
                        subscription: subscription.unwrap_or_default(),
                        before: before.unwrap_or_default(),
                        limit,
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.History", err))?
                    .into_owned()
                    .messages;
                if messages.is_empty() {
                    println!("nothing has been published");
                    return Ok(());
                }
                let (header, rows) = history_table(&messages);
                print_table(&header, rows);
            }
            PubSubCommands::Show { id, ns } => {
                let message = pubsub
                    .get_message(v3::GetPubSubMessageRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        id,
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.GetMessage", err))?
                    .into_owned();
                let summary = message.summary.as_option().cloned().unwrap_or_default();
                println!(
                    "{} on {}, published {} ({})",
                    summary.id,
                    summary.topic,
                    time(summary.published_unix_ms),
                    human_bytes(summary.size)
                );
                if let Some(key) = &summary.ordering_key {
                    println!("ordering key {key}");
                }
                let mut attrs: Vec<(&String, &String)> = message.attrs.iter().collect();
                attrs.sort();
                for (key, value) in attrs {
                    println!("  {key} = {value}");
                }
                match serde_json::from_slice::<serde_json::Value>(&message.body) {
                    Ok(json) => println!(
                        "{}",
                        serde_json::to_string_pretty(&json).unwrap_or_default()
                    ),
                    Err(_) => println!("{}", String::from_utf8_lossy(&message.body)),
                }
                for delivery in &summary.deliveries {
                    println!("→ {}: {}", delivery.subscription, state(delivery.state));
                    for attempt in &delivery.attempt_log {
                        let ended = match attempt.ended_unix_ms {
                            Some(ended) => format!(
                                "{} after {}ms",
                                outcome(attempt.outcome),
                                ended.saturating_sub(attempt.started_unix_ms)
                            ),
                            None => "in flight".to_string(),
                        };
                        println!(
                            "    attempt {} at {}: {ended}",
                            attempt.attempt,
                            time(attempt.started_unix_ms)
                        );
                    }
                }
            }
            PubSubCommands::Publish {
                topic,
                message,
                attrs,
                ordering_key,
                ns,
            } => {
                serde_json::from_str::<serde_json::Value>(&message)
                    .map_err(|err| anyhow::anyhow!("message must be valid JSON: {err}"))?;
                let attrs = attrs
                    .iter()
                    .map(|attr| {
                        attr.split_once('=')
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .ok_or_else(|| {
                                anyhow::anyhow!("invalid attribute {attr:?}: expected key=value")
                            })
                    })
                    .collect::<anyhow::Result<HashMap<_, _>>>()?;
                let published = pubsub
                    .publish(v3::PublishPubSubMessageRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        topic: topic.clone(),
                        body: message.into_bytes(),
                        attrs,
                        ordering_key,
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.Publish", err))?
                    .into_owned();
                match published.subscriptions.as_slice() {
                    [] => println!("published {} to {topic} (no subscriptions)", published.id),
                    subs => println!(
                        "published {} to {topic} (delivering to {})",
                        published.id,
                        subs.join(", ")
                    ),
                }
            }
            PubSubCommands::Pause {
                topic,
                subscription,
                ns,
            } => {
                pubsub
                    .pause(v3::PausePubSubRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        topic: topic.clone(),
                        subscription: subscription.clone().unwrap_or_default(),
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.Pause", err))?;
                println!(
                    "paused {}: newly published messages will still queue",
                    target(&topic, &subscription)
                );
            }
            PubSubCommands::Resume {
                topic,
                subscription,
                ns,
            } => {
                pubsub
                    .resume(v3::ResumePubSubRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        topic: topic.clone(),
                        subscription: subscription.clone().unwrap_or_default(),
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.Resume", err))?;
                println!("resumed {}", target(&topic, &subscription));
            }
            PubSubCommands::Discard {
                topic,
                subscription,
                pick,
                all,
                ns,
            } => {
                if pick.ids.is_empty() && pick.states.is_empty() && !all {
                    anyhow::bail!("specify what to discard using --id, --state, or --all");
                }
                let discarded = pubsub
                    .discard(v3::DiscardPubSubMessagesRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        topic: topic.clone(),
                        subscription: subscription.clone().unwrap_or_default(),
                        ids: pick.ids,
                        states: pick.states.into_iter().map(QueuedState::proto).collect(),
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.Discard", err))?
                    .into_owned();
                println!(
                    "discarded {} message(s) from {}",
                    discarded.count,
                    target(&topic, &subscription)
                );
            }
            PubSubCommands::Release {
                topic,
                subscription,
                pick,
                ns,
            } => {
                let released = pubsub
                    .release(v3::ReleasePubSubMessagesRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        topic: topic.clone(),
                        subscription: subscription.clone().unwrap_or_default(),
                        ids: pick.ids,
                        states: pick.states.into_iter().map(QueuedState::proto).collect(),
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.Release", err))?
                    .into_owned();
                println!(
                    "released {} message(s) for {}",
                    released.count,
                    target(&topic, &subscription)
                );
            }
            PubSubCommands::Purge { topic, ns } => {
                let purged = pubsub
                    .purge(v3::PurgePubSubHistoryRequest {
                        workspace: workspace(&app_root, ns.namespace),
                        topic: topic.unwrap_or_default(),
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("PubSub.Purge", err))?
                    .into_owned();
                println!("purged history for {} message(s)", purged.count);
            }
        }
        anyhow::Ok(())
    })
}

/// The header and rows `encore pubsub history` prints for `messages`.
fn history_table(messages: &[v3::PubSubMessageSummary]) -> (Vec<&'static str>, Vec<Vec<String>>) {
    // An ordering key column only for an ordered topic's messages.
    let ordered = messages.iter().any(|m| m.ordering_key.is_some());
    let rows = messages
        .iter()
        .map(|m| {
            let deliveries: Vec<String> = m
                .deliveries
                .iter()
                .map(|d| format!("{}: {}", d.subscription, state(d.state)))
                .collect();
            let mut row = vec![m.id.clone(), m.topic.clone()];
            if ordered {
                row.push(m.ordering_key.clone().unwrap_or_default());
            }
            row.extend([
                time(m.published_unix_ms),
                deliveries.join(", "),
                m.preview.clone(),
            ]);
            row
        })
        .collect();
    let mut header = vec!["ID", "TOPIC"];
    if ordered {
        header.push("ORDERING KEY");
    }
    header.extend(["PUBLISHED", "DELIVERIES", "MESSAGE"]);
    (header, rows)
}

fn target(topic: &str, subscription: &Option<String>) -> String {
    match subscription {
        Some(sub) => format!("{topic} → {sub}"),
        None => format!("all subscriptions of {topic}"),
    }
}

fn state(state: buffa::EnumValue<PubSubMessageState>) -> &'static str {
    match state.as_known() {
        Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_WAITING) => "waiting",
        Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_RETRYING) => "retrying",
        Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_IN_FLIGHT) => "in flight",
        Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_DEAD) => "dead",
        Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_ACKED) => "acked",
        Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_DISCARDED) => "discarded",
        Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_EXPIRED) => "expired",
        _ => "unknown",
    }
}

fn outcome(outcome: buffa::EnumValue<PubSubAttemptOutcome>) -> &'static str {
    match outcome.as_known() {
        Some(PubSubAttemptOutcome::PUB_SUB_ATTEMPT_OUTCOME_ACKED) => "acked",
        Some(PubSubAttemptOutcome::PUB_SUB_ATTEMPT_OUTCOME_FAILED) => "failed",
        Some(PubSubAttemptOutcome::PUB_SUB_ATTEMPT_OUTCOME_TIMED_OUT) => "timed out",
        Some(PubSubAttemptOutcome::PUB_SUB_ATTEMPT_OUTCOME_INTERRUPTED) => "interrupted",
        _ => "in flight",
    }
}

/// A Unix time in milliseconds, in local time.
fn time(unix_ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(unix_ms as i64)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, topic: &str, ordering_key: Option<&str>) -> v3::PubSubMessageSummary {
        v3::PubSubMessageSummary {
            id: id.into(),
            topic: topic.into(),
            ordering_key: ordering_key.map(str::to_string),
            preview: "{}".into(),
            ..Default::default()
        }
    }

    #[test]
    fn history_shows_ordering_keys_only_when_a_message_has_one() {
        let (header, rows) = history_table(&[message("m1", "orders", None)]);
        assert_eq!(
            header,
            ["ID", "TOPIC", "PUBLISHED", "DELIVERIES", "MESSAGE"]
        );
        assert_eq!(rows[0].len(), header.len());

        let (header, rows) = history_table(&[
            message("m2", "carts", Some("cart-1")),
            message("m1", "orders", None),
        ]);
        assert_eq!(
            header,
            [
                "ID",
                "TOPIC",
                "ORDERING KEY",
                "PUBLISHED",
                "DELIVERIES",
                "MESSAGE"
            ]
        );
        assert_eq!(rows[0][..3], ["m2", "carts", "cart-1"]);
        assert_eq!(rows[1][..3], ["m1", "orders", ""]);
    }
}
