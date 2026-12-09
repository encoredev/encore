//! Reading a rollout's logs: one stream per stage, as server-sent events.
//!
//! Each stage has its own endpoint, which the dashboard reads too:
//!
//! * the build's at `/builds2/{slug}/logs`, its buildsys Jobs' records
//!   merged into one stream;
//! * the infrastructure change's at `/envs/{env}/infra/change/{id}/logs2`;
//! * the deploy's at `/deploys/{slug}/logs2`, covering the deploy change and
//!   the cleanup chained to it.
//!
//! All three behave alike. A stream sends the stage's whole log so far and
//! then follows it, ending with a `DONE` event a few seconds after the stage
//! completes; one opened on a completed stage reads its log and ends. Every
//! event carries the stream position as its id, which a reconnect hands back
//! as `Last-Event-ID` to carry on where it left off — so a dropped connection
//! loses nothing, unlike the environment log in [`crate::logs`]. The platform
//! sends no keep-alives, and a load balancer may close a stream that has gone
//! quiet for a while, which is why the reader here is expected to reconnect.
//!
//! A stage with nothing logged yet answers `404` with the code `no_logs`
//! ([`NO_LOGS`]): a build waiting for a builder has no Jobs to read.

use std::time::Duration;

use serde::Deserialize;

use crate::PlatformClient;
use crate::app::check_app_id;
use crate::config::path_segment;
use crate::error::PlatformError;
use crate::secret::Secret;

/// The code a stage with nothing to read yet is refused with.
pub const NO_LOGS: &str = "no_logs";

/// How long a stream may go without sending anything before it is taken to be
/// dead. Generous, since a stage can be quiet for minutes; what it catches is a
/// connection that died without closing, which would otherwise never end.
const IDLE: Duration = Duration::from_secs(120);

/// Which stage's log to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source<'a> {
    /// A build, by its slug.
    Build { slug: &'a str },
    /// An infrastructure change, by its id and the environment it is in.
    Infra { env: &'a str, change: &'a str },
    /// A deploy, by its slug.
    Deploy { slug: &'a str },
}

impl Source<'_> {
    fn path(&self, app: &str) -> String {
        match self {
            Source::Build { slug } => format!("/apps/{app}/builds2/{}/logs", path_segment(slug)),
            Source::Infra { env, change } => format!(
                "/apps/{app}/envs/{}/infra/change/{}/logs2",
                path_segment(env),
                path_segment(change)
            ),
            Source::Deploy { slug } => {
                format!("/apps/{app}/deploys/{}/logs2", path_segment(slug))
            }
        }
    }
}

/// Opens one stage's log stream.
///
/// `after` is the id of the last event already read, to resume after it; `None`
/// reads from the start.
pub async fn open(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    source: Source<'_>,
    after: Option<&str>,
) -> Result<EventStream, PlatformError> {
    let path = source.path(check_app_id(app)?);
    let mut headers = vec![("Accept", "text/event-stream")];
    if let Some(after) = after {
        headers.push(("Last-Event-ID", after));
    }
    let response = client.open_stream(&path, Some(token), &headers).await?;
    Ok(EventStream {
        response,
        parser: Parser::default(),
        ready: std::collections::VecDeque::new(),
        ended: false,
    })
}

/// An open log stream, read an event at a time.
pub struct EventStream {
    response: reqwest::Response,
    parser: Parser,
    ready: std::collections::VecDeque<Event>,
    ended: bool,
}

impl EventStream {
    /// The next event, or `None` once the connection has ended.
    ///
    /// The connection ending is not the log ending: only [`Kind::Done`] says
    /// that, and a stream that ends without it is one to reopen from the last
    /// event's id. A connection that sends nothing for a long while is treated
    /// as ended too.
    pub async fn next(&mut self) -> Option<Result<Event, PlatformError>> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Some(Ok(event));
            }
            if self.ended {
                return None;
            }
            let chunk = match tokio::time::timeout(IDLE, self.response.chunk()).await {
                Err(_) => {
                    tracing::debug!("rollout log stream idle, taking it as ended");
                    None
                }
                Ok(Ok(chunk)) => chunk,
                Ok(Err(source)) => {
                    self.ended = true;
                    return Some(Err(PlatformError::Transport {
                        url: self.response.url().to_string(),
                        source,
                    }));
                }
            };
            match chunk {
                Some(bytes) => self.ready.extend(self.parser.feed(&bytes)),
                None => {
                    self.ended = true;
                    self.ready.extend(self.parser.finish());
                }
            }
        }
    }
}

/// One event from a log stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// The stream position after this event, to resume from.
    pub id: Option<String>,
    /// The event's data as it was sent, for printing as it is.
    pub data: String,
    pub kind: Kind,
}

/// What an event says.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// A line of the log.
    Record(Record),
    /// The log has ended; nothing follows.
    Done,
    /// The platform gave up streaming, saying why. The stream may still be
    /// resumed from the last id.
    Failed(String),
    /// Bookkeeping a reader can skip: the marker between what was stored and
    /// what arrives live, or anything this client does not know.
    Other,
}

/// A line of a stage's log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Record {
    /// When it was logged, RFC 3339.
    pub at: Option<String>,
    /// `info`, `error`, …, when the line has one.
    pub level: Option<String>,
    pub text: String,
    /// What within the stage wrote it: the build's Job (`compile`, `test`),
    /// or the kind of infrastructure change (`provision`, `deploy`, `cleanup`).
    pub origin: Option<String>,
    /// The line's other fields, as the platform lifted them.
    pub fields: serde_json::Map<String, serde_json::Value>,
}

/// The shapes an event's data comes in.
///
/// A build's records name their Job and carry `text`; an infrastructure
/// change's name the change and carry `message`. Read leniently, so a field
/// added on either side changes nothing here.
#[derive(Deserialize)]
struct Wire {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    job: Option<String>,
    #[serde(default)]
    change_type: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    fields: Option<serde_json::Map<String, serde_json::Value>>,
}

impl Kind {
    fn of(data: &str) -> Kind {
        if data.trim() == "DONE" {
            return Kind::Done;
        }
        let Ok(wire) = serde_json::from_str::<Wire>(data) else {
            return Kind::Other;
        };
        if let Some(error) = wire.error {
            return Kind::Failed(error);
        }
        match wire.kind.as_deref() {
            Some("record") => Kind::Record(Record {
                at: wire.at,
                level: wire.level.filter(|level| !level.is_empty()),
                text: wire.text.or(wire.message).unwrap_or_default(),
                origin: wire.job.or(wire.change_type),
                fields: wire.fields.unwrap_or_default(),
            }),
            _ => Kind::Other,
        }
    }
}

/// Splits a server-sent event stream into events.
///
/// Only what the platform uses: `id` and `data` fields, events ended by a
/// blank line. Comments and other fields are skipped, as the format requires.
#[derive(Default)]
struct Parser {
    /// Bytes of a line not yet ended.
    partial: Vec<u8>,
    id: Option<String>,
    data: Option<String>,
}

impl Parser {
    /// Takes the next chunk, returning the events it completed.
    fn feed(&mut self, bytes: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        for &byte in bytes {
            if byte == b'\n' {
                let line = std::mem::take(&mut self.partial);
                let line = String::from_utf8_lossy(&line);
                if let Some(event) = self.line(line.trim_end_matches('\r')) {
                    events.push(event);
                }
            } else {
                self.partial.push(byte);
            }
        }
        events
    }

    /// The event still being assembled when the connection ended, if its data
    /// was complete enough to read.
    fn finish(&mut self) -> Vec<Event> {
        let mut events = self.feed(b"\n");
        events.extend(self.line(""));
        events
    }

    fn line(&mut self, line: &str) -> Option<Event> {
        if line.is_empty() {
            let data = self.data.take()?;
            return Some(Event {
                id: self.id.clone(),
                kind: Kind::of(&data),
                data,
            });
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "data" => match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_owned()),
            },
            "id" => self.id = Some(value.to_owned()),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlatformConfig;
    use crate::test_server::serve;

    fn parse(chunks: &[&str]) -> Vec<Event> {
        let mut parser = Parser::default();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.feed(chunk.as_bytes()));
        }
        events.extend(parser.finish());
        events
    }

    const BUILD_RECORD: &str = r#"{"type":"record","job":"compile","job_id":"j1","seq":3,"at":"2026-11-17T10:00:01.5Z","source":"stdout","public":true,"level":"info","text":"compiling api"}"#;
    const CHANGE_RECORD: &str = r#"{"type":"record","change_id":"ic_1","change_type":"provision","id":"7","at":"2026-11-17T10:00:02Z","public":true,"message":"creating database","fields":{"node":"db"}}"#;

    #[test]
    fn reads_a_build_record() {
        let events = parse(&[&format!("id: compile=3\ndata: {BUILD_RECORD}\n\n")]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id.as_deref(), Some("compile=3"));
        let Kind::Record(record) = &events[0].kind else {
            panic!("{:?}", events[0].kind)
        };
        assert_eq!(record.text, "compiling api");
        assert_eq!(record.origin.as_deref(), Some("compile"));
        assert_eq!(record.level.as_deref(), Some("info"));
        assert_eq!(events[0].data, BUILD_RECORD);
    }

    #[test]
    fn reads_an_infrastructure_record() {
        let events = parse(&[&format!("id: ic_1=7\ndata: {CHANGE_RECORD}\n\n")]);
        let Kind::Record(record) = &events[0].kind else {
            panic!()
        };
        assert_eq!(record.text, "creating database");
        assert_eq!(record.origin.as_deref(), Some("provision"));
        assert_eq!(record.fields["node"], "db");
    }

    /// Chunks split wherever the network splits them, CRLF included.
    #[test]
    fn events_survive_being_split_across_chunks() {
        let whole = format!("id: 1\r\ndata: {BUILD_RECORD}\r\n\r\nid: DONE\r\ndata: DONE\r\n\r\n");
        let (a, b) = whole.split_at(17);
        let events = parse(&[a, b]);
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0].kind, Kind::Record(_)));
        assert_eq!(events[1].kind, Kind::Done);
    }

    #[test]
    fn reads_the_platform_giving_up() {
        let events = parse(&["data: { \"error\": \"Logs stream failed, closing stream.\"}\n\n"]);
        assert_eq!(
            events[0].kind,
            Kind::Failed("Logs stream failed, closing stream.".into())
        );
    }

    #[test]
    fn skips_bookkeeping_and_comments() {
        let history = r#"{"type":"history","job":"compile","job_id":"j1","more":{}}"#;
        let events = parse(&[&format!(": hello\nretry: 5\ndata: {history}\n\n")]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, Kind::Other);
    }

    /// The id is the stream position, so it carries over to events that do not
    /// set their own.
    #[test]
    fn the_last_id_carries_over() {
        let events = parse(&[&format!(
            "id: 4\ndata: {BUILD_RECORD}\n\ndata: {BUILD_RECORD}\n\n"
        )]);
        assert_eq!(events[1].id.as_deref(), Some("4"));
    }

    #[test]
    fn each_stage_has_its_own_path() {
        assert_eq!(
            Source::Build { slug: "b1" }.path("shop"),
            "/apps/shop/builds2/b1/logs"
        );
        assert_eq!(
            Source::Infra {
                env: "pr 1",
                change: "ic_9"
            }
            .path("shop"),
            "/apps/shop/envs/pr%201/infra/change/ic_9/logs2"
        );
        assert_eq!(
            Source::Deploy { slug: "d1" }.path("shop"),
            "/apps/shop/deploys/d1/logs2"
        );
    }

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, crate::test_server::Fake) {
        let (base, fake) = serve(replies).await;
        (
            PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap(),
            fake,
        )
    }

    #[tokio::test]
    async fn streams_events_and_resumes_after_the_last() {
        let body = format!("id: 1\ndata: {BUILD_RECORD}\n\nid: DONE\ndata: DONE\n\n");
        let (client, fake) = client(vec![(200, &body)]).await;
        let token = Secret::new("tok");
        let mut stream = open(
            &client,
            &token,
            "shop",
            Source::Build { slug: "b1" },
            Some("compile=2"),
        )
        .await
        .unwrap();
        let mut kinds = Vec::new();
        while let Some(event) = stream.next().await {
            kinds.push(event.unwrap().kind);
        }
        assert!(matches!(kinds[0], Kind::Record(_)));
        assert_eq!(kinds[1], Kind::Done);

        let seen = &fake.requests()[0];
        assert_eq!(seen.path, "/apps/shop/builds2/b1/logs");
        assert_eq!(seen.headers["last-event-id"], "compile=2");
        assert_eq!(seen.headers["authorization"], "Bearer tok");
    }

    #[tokio::test]
    async fn a_stage_with_nothing_logged_is_refused_with_its_code() {
        let refused = r#"{"ok":false,"error":{"code":"no_logs","detail":null}}"#;
        let (client, _) = client(vec![(404, refused)]).await;
        let err = open(
            &client,
            &Secret::new("tok"),
            "shop",
            Source::Deploy { slug: "d1" },
            None,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err.code(), Some(NO_LOGS));
    }
}
