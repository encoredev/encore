//! `PubSub`: the app's local Pub/Sub broker — its queues, its history, and
//! what can be done to them — read from the namespace's broker whether or not
//! the workspace is open.

use std::collections::BTreeMap;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use encore_infra_emu::nsq::{self, DeliveryState, Outcome};
use v3::{PubSubAttemptOutcome, PubSubMessageState};

use super::{Api, status};
use crate::daemon::infra::pubsub::{AppPubSub, Payload, TopicError, open_envelope, seal_envelope};

/// The most messages a page holds.
const MAX_PAGE: u32 = 1000;
/// How many a page holds when the client does not say.
const DEFAULT_PAGE: u32 = 100;

#[allow(refining_impl_trait)]
impl v3::PubSub for Api {
    async fn list_topics(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListPubSubTopicsRequest>,
    ) -> ServiceResult<v3::ListPubSubTopicsResponse> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let channels = app.nsqd().channels().await;
        let topics = app
            .topics
            .iter()
            .map(|topic| v3::PubSubTopicInfo {
                name: topic.name.clone(),
                paused: app.nsqd().topic_paused(&topic.nsq).unwrap_or(false),
                doc: topic.doc.clone(),
                ordered: topic.ordered,
                subscriptions: topic
                    .subscriptions
                    .iter()
                    .map(|sub| {
                        let summary = channels
                            .iter()
                            .find(|c| c.topic == topic.nsq && c.channel == sub.nsq);
                        v3::PubSubSubscriptionInfo {
                            name: sub.name.clone(),
                            service: sub.service.clone(),
                            paused: summary.is_some_and(|c| c.paused),
                            consumers: summary.map_or(0, |c| c.consumers as u32),
                            waiting: summary.map_or(0, |c| c.waiting),
                            retrying: summary.map_or(0, |c| c.retrying),
                            in_flight: summary.map_or(0, |c| c.in_flight),
                            dead: summary.map_or(0, |c| c.dead),
                            oldest_unix_ms: summary.and_then(|c| c.oldest_unix_ns).map(ms),
                            max_attempts: sub.config.max_attempts.unwrap_or(0),
                            retention_seconds: sub.config.retention.as_secs(),
                            ..Default::default()
                        }
                    })
                    .collect(),
                remapped: topic
                    .remapped
                    .as_ref()
                    .map(|remapped| v3::PubSubTopicRemap {
                        topic: remapped.topic.clone(),
                        hosts: remapped.hosts.clone(),
                        by: remapped.by.clone(),
                        ..Default::default()
                    })
                    .into(),
                ..Default::default()
            })
            .collect();
        Response::ok(v3::ListPubSubTopicsResponse {
            topics,
            ..Default::default()
        })
    }

    async fn list_queued(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListQueuedPubSubMessagesRequest>,
    ) -> ServiceResult<v3::ListQueuedPubSubMessagesResponse> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let (topic, sub) = app
            .subscription(&request.topic, &request.subscription)
            .map_err(topic_error)?;
        let page = app
            .nsqd()
            .queue(
                &topic.nsq,
                &sub.nsq,
                states(&request.states)?,
                request.offset as usize,
                page_size(request.limit),
            )
            .await
            .map_err(broker_error)?;
        Response::ok(v3::ListQueuedPubSubMessagesResponse {
            total: page.total,
            messages: page
                .messages
                .into_iter()
                .map(|m| v3::QueuedPubSubMessage {
                    id: m.key.unwrap_or_else(|| m.id.clone()),
                    broker_id: m.id,
                    state: state(m.state).into(),
                    attempts: u32::from(m.attempts),
                    published_unix_ms: ms(m.published_unix_ns),
                    size: m.size,
                    due_unix_ms: m.due_unix_ns.map(ms),
                    discarding: m.discarding,
                    preview: m.preview.unwrap_or_default(),
                    ordering_key: m.ordering_key,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    async fn history(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::PubSubHistoryRequest>,
    ) -> ServiceResult<v3::PubSubHistoryResponse> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let mut query = nsq::HistoryQuery {
            before: Some(request.before).filter(|b| !b.is_empty()),
            limit: page_size(request.limit),
            ..Default::default()
        };
        match (request.topic.as_str(), request.subscription.as_str()) {
            ("", "") => {}
            ("", _) => {
                return Err(ConnectError::invalid_argument(
                    "specify a topic when filtering by subscription",
                ));
            }
            (topic, "") => {
                query.topic = Some(app.topic(topic).map_err(topic_error)?.nsq.clone());
            }
            (topic, sub) => {
                let (topic, sub) = app.subscription(topic, sub).map_err(topic_error)?;
                query.topic = Some(topic.nsq.clone());
                query.channel = Some(sub.nsq.clone());
            }
        }
        let messages = app.nsqd().history(query).await.map_err(broker_error)?;
        Response::ok(v3::PubSubHistoryResponse {
            messages: messages.into_iter().map(|m| summary(&app, m)).collect(),
            ..Default::default()
        })
    }

    async fn get_message(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetPubSubMessageRequest>,
    ) -> ServiceResult<v3::PubSubMessage> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let detail = app
            .nsqd()
            .message(&request.id)
            .await
            .map_err(broker_error)?
            .ok_or_else(|| ConnectError::not_found(format!("message {} not found", request.id)))?;
        let (attrs, body) = match open_envelope(&detail.body) {
            Some(envelope) => (
                envelope.attrs.into_iter().collect(),
                match envelope.payload {
                    Payload::Json(value) => serde_json::to_vec(&value).unwrap_or_default(),
                    Payload::Bytes(bytes) => bytes,
                },
            ),
            None => (Default::default(), detail.body.to_vec()),
        };
        Response::ok(v3::PubSubMessage {
            summary: summary(&app, detail.summary).into(),
            attrs,
            body,
            ..Default::default()
        })
    }

    async fn publish(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::PublishPubSubMessageRequest>,
    ) -> ServiceResult<v3::PublishPubSubMessageResponse> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let topic = app.topic(&request.topic).map_err(topic_error)?;
        let payload: serde_json::Value = serde_json::from_slice(&request.body).map_err(|err| {
            ConnectError::invalid_argument(format!("the message's body is not JSON: {err}"))
        })?;
        let attrs: BTreeMap<String, String> = request.attrs.into_iter().collect();
        let (id, body) = seal_envelope(topic, payload, &attrs, request.ordering_key.as_deref())
            .map_err(ConnectError::invalid_argument)?;
        let published = app
            .nsqd()
            .publish(&topic.nsq, body.into())
            .await
            .map_err(broker_error)?;
        Response::ok(v3::PublishPubSubMessageResponse {
            id,
            subscriptions: topic.delivered_to(&published),
            ..Default::default()
        })
    }

    async fn pause(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::PausePubSubRequest>,
    ) -> ServiceResult<v3::PausePubSubResponse> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let (topic, channel) = target(&app, &request.topic, &request.subscription)?;
        app.nsqd()
            .pause(&topic, channel.as_deref())
            .await
            .map_err(broker_error)?;
        Response::ok(v3::PausePubSubResponse::default())
    }

    async fn resume(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ResumePubSubRequest>,
    ) -> ServiceResult<v3::ResumePubSubResponse> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let (topic, channel) = target(&app, &request.topic, &request.subscription)?;
        app.nsqd()
            .resume(&topic, channel.as_deref())
            .await
            .map_err(broker_error)?;
        Response::ok(v3::ResumePubSubResponse::default())
    }

    async fn discard(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::DiscardPubSubMessagesRequest>,
    ) -> ServiceResult<v3::DiscardPubSubMessagesResponse> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let (topic, channel) = target(&app, &request.topic, &request.subscription)?;
        let selection = nsq::Selection {
            messages: request.ids,
            states: states(&request.states)?,
        };
        let count = app
            .nsqd()
            .discard(&topic, channel.as_deref(), &selection)
            .await
            .map_err(broker_error)?;
        Response::ok(v3::DiscardPubSubMessagesResponse {
            count,
            ..Default::default()
        })
    }

    async fn release(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ReleasePubSubMessagesRequest>,
    ) -> ServiceResult<v3::ReleasePubSubMessagesResponse> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let (topic, channel) = target(&app, &request.topic, &request.subscription)?;
        let selection = nsq::Selection {
            messages: request.ids,
            states: states(&request.states)?,
        };
        if let Some(state) = selection
            .states
            .iter()
            .find(|s| !matches!(s, DeliveryState::Dead | DeliveryState::Retrying))
        {
            return Err(ConnectError::invalid_argument(format!(
                "only dead and retrying messages can be released (got {})",
                state.as_str()
            )));
        }
        let count = app
            .nsqd()
            .release(&topic, channel.as_deref(), &selection)
            .await
            .map_err(broker_error)?;
        Response::ok(v3::ReleasePubSubMessagesResponse {
            count,
            ..Default::default()
        })
    }

    async fn purge(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::PurgePubSubHistoryRequest>,
    ) -> ServiceResult<v3::PurgePubSubHistoryResponse> {
        let request = request.to_owned_message();
        let app = self.pubsub(&request.workspace).await?;
        let topic = match request.topic.as_str() {
            "" => None,
            name => Some(app.topic(name).map_err(topic_error)?.nsq.clone()),
        };
        let count = app
            .nsqd()
            .purge(topic.as_deref())
            .await
            .map_err(broker_error)?;
        Response::ok(v3::PurgePubSubHistoryResponse {
            count,
            ..Default::default()
        })
    }
}

impl Api {
    /// The app's Pub/Sub, as its source declares it, on the broker of the
    /// namespace the request names.
    async fn pubsub(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
    ) -> Result<AppPubSub, ConnectError> {
        let target = self.target(workspace)?;
        let app = crate::daemon::app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let cluster = crate::daemon::run::namespace::cluster_id_with_namespace(
            &target.app_root,
            target.namespace.as_deref(),
        );
        let bindings = crate::daemon::settings_bindings(&target.app_root).map_err(status)?;
        AppPubSub::open(&app, &cluster, &bindings)
            .await
            .map_err(broker_error)
    }
}

/// A topic or subscription that isn't found, or is on an NSQ Encore doesn't
/// run, as the client is told.
fn topic_error(err: TopicError) -> ConnectError {
    match err {
        TopicError::NotFound(msg) => ConnectError::not_found(msg),
        TopicError::Remapped(msg) => ConnectError::failed_precondition(msg),
    }
}

/// The broker's names for a topic and, when one is named, its subscription.
fn target(
    app: &AppPubSub,
    topic: &str,
    subscription: &str,
) -> Result<(String, Option<String>), ConnectError> {
    if subscription.is_empty() {
        let topic = app.topic(topic).map_err(topic_error)?;
        return Ok((topic.nsq.clone(), None));
    }
    let (topic, sub) = app.subscription(topic, subscription).map_err(topic_error)?;
    Ok((topic.nsq.clone(), Some(sub.nsq.clone())))
}

fn summary(app: &AppPubSub, m: nsq::MessageSummary) -> v3::PubSubMessageSummary {
    v3::PubSubMessageSummary {
        id: m.key.unwrap_or_else(|| m.id.clone()),
        broker_id: m.id,
        topic: app.topic_name(&m.topic),
        published_unix_ms: ms(m.published_unix_ns),
        size: m.size,
        preview: m.preview.unwrap_or_default(),
        ordering_key: m.ordering_key,
        deliveries: m
            .deliveries
            .into_iter()
            .map(|d| v3::PubSubDelivery {
                subscription: app.subscription_name(&m.topic, &d.channel),
                state: state(d.state).into(),
                attempts: u32::from(d.attempts),
                due_unix_ms: d.due_unix_ns.map(ms),
                updated_unix_ms: ms(d.updated_unix_ns),
                attempt_log: d
                    .attempt_log
                    .into_iter()
                    .map(|a| v3::PubSubAttempt {
                        n: a.n,
                        attempt: u32::from(a.attempt),
                        started_unix_ms: ms(a.started_unix_ns),
                        ended_unix_ms: a.ended_unix_ns.map(ms),
                        outcome: outcome(a.outcome).into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn ms(unix_ns: i64) -> u64 {
    (unix_ns.max(0) / 1_000_000) as u64
}

fn page_size(limit: u32) -> usize {
    let limit = match limit {
        0 => DEFAULT_PAGE,
        n => n.min(MAX_PAGE),
    };
    limit as usize
}

fn state(state: DeliveryState) -> PubSubMessageState {
    match state {
        DeliveryState::Waiting => PubSubMessageState::PUB_SUB_MESSAGE_STATE_WAITING,
        DeliveryState::Retrying => PubSubMessageState::PUB_SUB_MESSAGE_STATE_RETRYING,
        DeliveryState::InFlight => PubSubMessageState::PUB_SUB_MESSAGE_STATE_IN_FLIGHT,
        DeliveryState::Dead => PubSubMessageState::PUB_SUB_MESSAGE_STATE_DEAD,
        DeliveryState::Acked => PubSubMessageState::PUB_SUB_MESSAGE_STATE_ACKED,
        DeliveryState::Discarded => PubSubMessageState::PUB_SUB_MESSAGE_STATE_DISCARDED,
        DeliveryState::Expired => PubSubMessageState::PUB_SUB_MESSAGE_STATE_EXPIRED,
    }
}

/// The queued states a request names: a finished state names no queued
/// message, and is refused rather than matching nothing.
fn states(
    states: &[buffa::EnumValue<PubSubMessageState>],
) -> Result<Vec<DeliveryState>, ConnectError> {
    states
        .iter()
        .map(|s| match s.as_known() {
            Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_WAITING) => Ok(DeliveryState::Waiting),
            Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_RETRYING) => Ok(DeliveryState::Retrying),
            Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_IN_FLIGHT) => {
                Ok(DeliveryState::InFlight)
            }
            Some(PubSubMessageState::PUB_SUB_MESSAGE_STATE_DEAD) => Ok(DeliveryState::Dead),
            _ => Err(ConnectError::invalid_argument(
                "invalid message state: expected waiting, retrying, in_flight, or dead",
            )),
        })
        .collect()
}

fn outcome(outcome: Option<Outcome>) -> PubSubAttemptOutcome {
    match outcome {
        None => PubSubAttemptOutcome::PUB_SUB_ATTEMPT_OUTCOME_UNSPECIFIED,
        Some(Outcome::Acked) => PubSubAttemptOutcome::PUB_SUB_ATTEMPT_OUTCOME_ACKED,
        Some(Outcome::Failed) => PubSubAttemptOutcome::PUB_SUB_ATTEMPT_OUTCOME_FAILED,
        Some(Outcome::TimedOut) => PubSubAttemptOutcome::PUB_SUB_ATTEMPT_OUTCOME_TIMED_OUT,
        Some(Outcome::Interrupted) => PubSubAttemptOutcome::PUB_SUB_ATTEMPT_OUTCOME_INTERRUPTED,
    }
}

fn broker_error(err: nsq::Error) -> ConnectError {
    match err {
        nsq::Error::NotFound(message) => ConnectError::not_found(message),
        nsq::Error::TooLarge { .. } => ConnectError::invalid_argument(err.to_string()),
        err => ConnectError::internal(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::infra::pubsub::{DeclaredTopic, broker};

    /// A topic on an NSQ Encore doesn't run is refused by what acts on it,
    /// saying where it is, as a remapped database is.
    #[tokio::test]
    async fn a_remapped_topic_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let app = AppPubSub {
            broker: broker(dir.path()).await.unwrap(),
            topics: vec![DeclaredTopic {
                name: "orders".into(),
                nsq: "orders".into(),
                doc: String::new(),
                ordered: false,
                subscriptions: Vec::new(),
                remapped: Some(encore_lib::settings::RemappedTopic {
                    hosts: vec!["localhost:4150".into()],
                    topic: "orders_v2".into(),
                    by: "[resources.pubsub]".into(),
                }),
            }],
        };
        let Err(err) = app.topic("orders") else {
            panic!("refused");
        };
        let err = topic_error(err);
        assert_eq!(err.code, connectrpc::ErrorCode::FailedPrecondition);
        assert_eq!(
            err.message.as_deref(),
            Some(
                "topic \"orders\" is remapped to nsq://localhost:4150?topic=orders_v2 by \
                 [resources.pubsub]; Encore does not manage it, so use NSQ's own tools there"
            )
        );
        let Err(err) = app.subscription("orders", "ship") else {
            panic!("refused");
        };
        let err = topic_error(err);
        assert_eq!(err.code, connectrpc::ErrorCode::FailedPrecondition);
        let Err(err) = app.topic("signups") else {
            panic!("not found");
        };
        let err = topic_error(err);
        assert_eq!(err.code, connectrpc::ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn history_says_each_messages_ordering_key() {
        let dir = tempfile::tempdir().unwrap();
        let app = AppPubSub {
            broker: broker(dir.path()).await.unwrap(),
            topics: vec![DeclaredTopic {
                name: "carts".into(),
                nsq: "carts".into(),
                doc: String::new(),
                ordered: true,
                subscriptions: Vec::new(),
                remapped: None,
            }],
        };
        let topic = &app.topics[0];
        for key in ["cart-1", "cart-2"] {
            let (_, body) =
                seal_envelope(topic, serde_json::json!({}), &BTreeMap::new(), Some(key)).unwrap();
            app.nsqd().publish("carts", body.into()).await.unwrap();
        }
        let history = app
            .nsqd()
            .history(nsq::HistoryQuery::default())
            .await
            .unwrap();
        let keys: Vec<_> = history
            .into_iter()
            .map(|m| summary(&app, m).ordering_key)
            .collect();
        // Newest first.
        assert_eq!(keys, [Some("cart-2".into()), Some("cart-1".into())]);
    }
}
