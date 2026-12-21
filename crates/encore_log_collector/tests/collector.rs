//! End to end: process log files and in-process records → sinks. Unix-only:
//! rotation removes files held open.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use encore_log_collector::{
    ConsoleSink, Entry, LogCollector, LogCollectorConfig, Sink, StartPosition,
};
use encore_log_files::{self as log_files, Stream, Writer};
use encore_telemetry::log_format::{Encoder, Record, Severity};
use encore_telemetry::otlp::collector::logs::v1::logs_service_server::{
    LogsService, LogsServiceServer,
};
use encore_telemetry::otlp::collector::logs::v1::{
    ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use encore_telemetry::otlp::common::v1::{AnyValue, KeyValue, any_value};
use encore_telemetry::otlp::export::OtlpGrpcDestination;
use tokio::sync::Semaphore;

const TIMEOUT: Duration = Duration::from_secs(10);
const DRAIN: Duration = Duration::from_secs(5);

/// Keeps every entry.
#[derive(Clone, Default)]
struct Collecting {
    entries: Arc<Mutex<Vec<Entry>>>,
}

impl Collecting {
    fn entries(&self) -> Vec<Entry> {
        self.entries.lock().unwrap().clone()
    }

    /// The bodies of `unit`'s records, in order.
    fn bodies(&self, unit: &str) -> Vec<String> {
        self.entries()
            .into_iter()
            .filter(|e| e.record.service.as_deref() == Some(unit))
            .map(|e| e.record.body.unwrap())
            .collect()
    }

    async fn wait_for(&self, n: usize) {
        tokio::time::timeout(TIMEOUT, async {
            while self.entries.lock().unwrap().len() < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{n} records expected, got {:?}", self.entries()));
    }

    fn boxed(&self) -> Box<dyn Sink> {
        Box::new(self.clone())
    }
}

#[async_trait]
impl Sink for Collecting {
    fn name(&self) -> &str {
        "collecting"
    }

    async fn write(&mut self, entries: &[Entry]) -> u64 {
        self.entries.lock().unwrap().extend_from_slice(entries);
        0
    }
}

/// Writes a unit's process log file, rotated only when asked. The file is
/// created at once, so a collector follows it before the first line.
struct LogWriter(Writer);

impl LogWriter {
    fn new(dir: &Path, unit: &str) -> Self {
        let path = dir.join(log_files::file_name(unit));
        std::fs::create_dir_all(dir).unwrap();
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        LogWriter(Writer::new(path, u64::MAX, 10))
    }

    fn line(&mut self, stream: Stream, partial: bool, content: &str) {
        self.0
            .line(SystemTime::now(), stream, partial, content.as_bytes());
        self.0.flush();
    }

    fn out(&mut self, content: &str) {
        self.line(Stream::Stdout, false, content);
    }

    /// Rotate, keeping 10 rotated files.
    fn rotate(&mut self) {
        self.0.rotate();
    }
}

fn config(dir: &Path) -> LogCollectorConfig {
    LogCollectorConfig {
        poll_interval: Duration::from_millis(10),
        flush_interval: Duration::from_millis(50),
        ..LogCollectorConfig::new(dir)
    }
}

/// Keeps entries only once flushed.
#[derive(Clone, Default)]
struct Flushing {
    pending: Vec<Entry>,
    flushed: Collecting,
}

#[async_trait]
impl Sink for Flushing {
    fn name(&self) -> &str {
        "flushing"
    }

    async fn write(&mut self, entries: &[Entry]) -> u64 {
        self.pending.extend_from_slice(entries);
        0
    }

    async fn flush(&mut self) -> u64 {
        let pending = std::mem::take(&mut self.pending);
        self.flushed.write(&pending).await
    }
}

fn numbered(prefix: &str, range: std::ops::Range<usize>) -> Vec<String> {
    range.map(|i| format!("{prefix}{i}")).collect()
}

#[tokio::test]
async fn records_reach_the_sink_in_order_per_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = LogWriter::new(dir.path(), "a");
    let mut b = LogWriter::new(dir.path(), "frontend:web");
    for i in 0..50 {
        a.out(&format!("a{i}"));
        b.line(Stream::Stderr, false, &format!("b{i}"));
    }
    // A line in pieces, interleaved with the other stream.
    a.line(Stream::Stdout, true, "jo");
    a.line(Stream::Stderr, false, "between");
    a.line(Stream::Stdout, false, "ined");

    let sink = Collecting::default();
    let (collector, _tx) = LogCollector::spawn(config(dir.path()), vec![sink.boxed()]);
    sink.wait_for(102).await;
    for i in 50..100 {
        b.line(Stream::Stderr, false, &format!("b{i}"));
    }
    sink.wait_for(152).await;
    let stats = collector.shutdown(DRAIN).await;

    let mut want_a = numbered("a", 0..50);
    want_a.extend(["between".into(), "joined".into()]);
    assert_eq!(sink.bodies("a"), want_a);
    assert_eq!(sink.bodies("frontend:web"), numbered("b", 0..100));
    let entries = sink.entries();
    assert!(
        entries
            .iter()
            .filter(|e| e.record.service.as_deref() == Some("frontend:web"))
            .all(|e| e.stream == Stream::Stderr)
    );
    assert_eq!(stats.lines_read, 153);
    assert_eq!(stats.records, 152);
    assert_eq!(stats.cri_errors, 0);
    assert_eq!(stats.sinks[0].dropped, 0);
}

#[tokio::test]
async fn rotation_mid_stream_loses_and_duplicates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = LogWriter::new(dir.path(), "svc");
    let sink = Collecting::default();
    let (collector, _tx) = LogCollector::spawn(config(dir.path()), vec![sink.boxed()]);
    // Followed before it rotates: files rotated before are not read.
    w.out("start");
    sink.wait_for(1).await;

    let mut want = vec!["start".to_string()];
    for i in 0..3000 {
        if i % 97 == 0 && i > 0 {
            w.rotate();
            // Now and then twice between two polls.
            if i % 3 == 0 {
                w.out(&format!("line-{i}-r"));
                want.push(format!("line-{i}-r"));
                w.rotate();
            }
        }
        // A line in pieces across a rotation.
        if i % 500 == 1 {
            w.line(Stream::Stdout, true, "piece-");
            w.rotate();
            w.line(Stream::Stdout, false, &format!("{i}"));
            want.push(format!("piece-{i}"));
        }
        w.out(&format!("line-{i}"));
        want.push(format!("line-{i}"));
        if i % 20 == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    let stats = collector.shutdown(DRAIN).await;

    assert_eq!(sink.bodies("svc"), want);
    assert_eq!(stats.cri_errors, 0);
    assert_eq!(stats.read_errors, 0);
}

#[tokio::test]
async fn rotation_by_the_writer_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("svc.log");
    let sink = Collecting::default();
    let (collector, _tx) = LogCollector::spawn(config(dir.path()), vec![sink.boxed()]);
    let writer = std::thread::spawn(move || {
        let mut w = Writer::new(&path, 2000, 2);
        for i in 1..=300 {
            for (stream, line) in [
                (Stream::Stdout, format!("line-{i}")),
                (Stream::Stderr, format!("err-{i}")),
            ] {
                w.line(SystemTime::now(), stream, false, line.as_bytes());
                w.flush();
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        w.line(SystemTime::now(), Stream::Stdout, false, b"tail");
        w.flush();
        assert_eq!(w.dropped(), 0);
        log_files::rotated_files(&path).unwrap()
    });
    let rotated = tokio::task::spawn_blocking(move || writer.join().unwrap())
        .await
        .unwrap();
    let stats = collector.shutdown(DRAIN).await;

    let by_stream = |stream| -> Vec<String> {
        sink.entries()
            .into_iter()
            .filter(|e| e.stream == stream)
            .map(|e| e.record.body.unwrap())
            .collect()
    };
    let mut want_out = numbered("line-", 1..301);
    want_out.push("tail".into());
    assert_eq!(by_stream(Stream::Stdout), want_out);
    assert_eq!(by_stream(Stream::Stderr), numbered("err-", 1..301));
    assert!(!rotated.is_empty(), "rotated");
    assert_eq!(stats.cri_errors, 0);
    assert_eq!(stats.rotated_lost, 0);
}

#[tokio::test]
async fn new_files_and_directories_are_discovered() {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("logs");
    let sink = Collecting::default();
    let (collector, _tx) = LogCollector::spawn(config(&logs), vec![sink.boxed()]);
    tokio::time::sleep(Duration::from_millis(30)).await;

    LogWriter::new(&logs, "a").out("first");
    sink.wait_for(1).await;
    LogWriter::new(&logs, "b").out("second");
    // Not process log files.
    std::fs::write(logs.join("a.log.1"), b"").unwrap();
    std::fs::write(logs.join("Upper.log"), b"").unwrap();
    sink.wait_for(2).await;
    collector.shutdown(DRAIN).await;

    assert_eq!(sink.bodies("a"), ["first"]);
    assert_eq!(sink.bodies("b"), ["second"]);
}

#[tokio::test]
async fn starting_at_the_end_skips_what_files_hold() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = LogWriter::new(dir.path(), "a");
    a.out("old");
    let cfg = LogCollectorConfig {
        start: StartPosition::End,
        ..config(dir.path())
    };
    let sink = Collecting::default();
    let (collector, _tx) = LogCollector::spawn(cfg, vec![sink.boxed()]);
    tokio::time::sleep(Duration::from_millis(30)).await;
    a.out("new");
    // A file appearing later is read from its start.
    LogWriter::new(dir.path(), "b").out("all");
    sink.wait_for(2).await;
    collector.shutdown(DRAIN).await;

    assert_eq!(sink.bodies("a"), ["new"]);
    assert_eq!(sink.bodies("b"), ["all"]);
}

#[tokio::test]
async fn sync_reads_every_file_to_its_end_and_flushes_the_sinks() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = LogWriter::new(dir.path(), "a");
    let sink = Flushing::default();
    let flushed = sink.flushed.clone();
    let idle = LogCollectorConfig {
        poll_interval: Duration::from_secs(3600),
        flush_interval: Duration::from_secs(3600),
        ..LogCollectorConfig::new(dir.path())
    };
    let (collector, _tx) = LogCollector::spawn(idle, vec![Box::new(sink)]);
    let syncer = collector.syncer();
    // Past a poll's read budget.
    let big = "x".repeat(64 * 1024);
    for _ in 0..80 {
        a.out(&big);
    }
    a.out("last");
    tokio::time::timeout(TIMEOUT, syncer.sync()).await.unwrap();
    let bodies = flushed.bodies("a");
    assert_eq!(bodies.len(), 81);
    assert_eq!(bodies.last().map(String::as_str), Some("last"));

    collector.shutdown(DRAIN).await;
    tokio::time::timeout(TIMEOUT, syncer.sync()).await.unwrap();
}

#[tokio::test]
async fn in_process_records_sent_after_a_read_follow_the_lines_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = LogWriter::new(dir.path(), "a");
    let sink = Collecting::default();
    let idle = LogCollectorConfig {
        poll_interval: Duration::from_secs(3600),
        ..config(dir.path())
    };
    let (collector, tx) = LogCollector::spawn(idle, vec![sink.boxed()]);
    // Past the first poll.
    tokio::time::sleep(Duration::from_millis(50)).await;
    a.out("last line");
    tokio::time::timeout(TIMEOUT, collector.syncer().read())
        .await
        .unwrap();
    assert!(tx.send(Record {
        body: Some("exited".into()),
        ..Default::default()
    }));
    collector.shutdown(DRAIN).await;
    let bodies: Vec<String> = sink
        .entries()
        .into_iter()
        .map(|e| e.record.body.unwrap())
        .collect();
    assert_eq!(bodies, ["last line", "exited"]);
}

#[tokio::test]
async fn shutdown_reads_every_file_to_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = LogWriter::new(dir.path(), "a");
    let cfg = LogCollectorConfig {
        poll_interval: Duration::from_secs(3600),
        ..config(dir.path())
    };
    let sink = Collecting::default();
    let (collector, _tx) = LogCollector::spawn(cfg, vec![sink.boxed()]);
    // Past the first poll.
    tokio::time::sleep(Duration::from_millis(50)).await;
    for i in 0..1000 {
        a.out(&format!("a{i}"));
    }
    a.rotate();
    a.out("after rotation");
    // A piece no full line ends, as an older writer left it.
    a.line(Stream::Stderr, true, "unterminated");
    LogWriter::new(dir.path(), "b").out("late file");
    let stats = collector.shutdown(DRAIN).await;

    let mut want = numbered("a", 0..1000);
    want.extend(["after rotation".into(), "unterminated".into()]);
    assert_eq!(sink.bodies("a"), want);
    assert_eq!(sink.bodies("b"), ["late file"]);
    assert_eq!(stats.records, 1003);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lines_left_unread_at_the_deadline_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = LogCollectorConfig {
        poll_interval: Duration::from_secs(3600),
        ..config(dir.path())
    };
    let sink = Collecting::default();
    let (collector, _tx) = LogCollector::spawn(cfg, vec![sink.boxed()]);
    // Past the first poll.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut a = LogWriter::new(dir.path(), "a");
    const LINES: u64 = 200_000;
    for i in 0..LINES {
        a.out(&format!("a{i}"));
    }
    let stats = collector.shutdown(Duration::ZERO).await;
    assert!(stats.unread_lines > 0, "{stats:?}");
    assert_eq!(stats.lines_read + stats.unread_lines, LINES, "{stats:?}");
}

#[tokio::test]
async fn drain_gives_the_processes_half_the_budget() {
    let dir = tempfile::tempdir().unwrap();
    let sink = Collecting::default();
    let (collector, _tx) = LogCollector::spawn(config(dir.path()), vec![sink.boxed()]);
    let mut a = LogWriter::new(dir.path(), "a");
    let drained = collector
        .drain(Duration::from_secs(4), |share| async move {
            assert_eq!(share, Duration::from_secs(2));
            // Written by the processes before they stopped.
            a.out("last");
            3
        })
        .await;
    assert_eq!(sink.bodies("a"), ["last"]);
    assert_eq!(drained.process_lines, 3);
    assert_eq!(
        drained.losses(),
        ["3 lines not written to the process log files"]
    );
}

#[tokio::test]
async fn the_console_sink_reprints_records_with_their_service() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = LogWriter::new(dir.path(), "users");
    let encoded = Encoder::Json
        .encode(&Record {
            severity: Some(Severity::Warn),
            body: Some("slow query".into()),
            ..Default::default()
        })
        .unwrap();
    a.line(
        Stream::Stderr,
        false,
        std::str::from_utf8(&encoded).unwrap().trim_end(),
    );
    a.out("plain text");
    a.out(r#"{"level":"INFO","message":"request completed","status":200}"#);

    let (out, mut out_rx) = tokio::io::duplex(1 << 16);
    let (err, mut err_rx) = tokio::io::duplex(1 << 16);
    let console = ConsoleSink::new(Encoder::Json, out, err);
    let (collector, _tx) = LogCollector::spawn(config(dir.path()), vec![Box::new(console)]);
    collector.shutdown(DRAIN).await;

    let stderr = records(&mut err_rx).await;
    let stdout = objects(&mut out_rx).await;
    assert_eq!(stderr.len(), 1);
    assert_eq!(stderr[0].body.as_deref(), Some("slow query"));
    assert_eq!(stderr[0].severity, Some(Severity::Warn));
    assert_eq!(stderr[0].service.as_deref(), Some("users"));
    // Text is its message, without a level; JSON lines are their records.
    let [raw, json] = &stdout[..] else {
        panic!("{stdout:?}")
    };
    assert_eq!(raw["message"], "plain text");
    assert_eq!(raw["service.name"], "users");
    assert!(raw.get("level").is_none());
    assert_eq!(json["message"], "request completed");
    assert_eq!(json["level"], "info");
    assert_eq!(json["status"], 200);
    assert_eq!(json["service.name"], "users");
}

async fn objects(rx: &mut tokio::io::DuplexStream) -> Vec<serde_json::Value> {
    let mut buf = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(rx, &mut buf)
        .await
        .unwrap();
    buf.split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_slice(l).unwrap())
        .collect()
}

async fn records(rx: &mut tokio::io::DuplexStream) -> Vec<Record> {
    let mut buf = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(rx, &mut buf)
        .await
        .unwrap();
    buf.split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| encore_telemetry::log_format::parse(l).into_record())
        .collect()
}

#[derive(Clone, Default)]
struct LogsReceiver {
    requests: Arc<Mutex<Vec<ExportLogsServiceRequest>>>,
    /// Answers every request `Unavailable`, counting it.
    failing: bool,
    hits: Arc<std::sync::atomic::AtomicUsize>,
}

impl LogsReceiver {
    /// Serves on a free port; its endpoint.
    async fn serve(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming =
            tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(LogsServiceServer::new(self.clone()))
                .serve_with_incoming(incoming),
        );
        format!("http://{addr}")
    }

    /// The bodies of every record received, in order.
    fn bodies(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .flat_map(|r| &r.resource_logs)
            .flat_map(|rl| &rl.scope_logs)
            .flat_map(|sl| &sl.log_records)
            .map(|r| string(&r.body).to_owned())
            .collect()
    }
}

#[tonic::async_trait]
impl LogsService for LogsReceiver {
    async fn export(
        &self,
        request: tonic::Request<ExportLogsServiceRequest>,
    ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
        self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.failing {
            return Err(tonic::Status::unavailable("down"));
        }
        self.requests.lock().unwrap().push(request.into_inner());
        Ok(tonic::Response::new(ExportLogsServiceResponse::default()))
    }
}

fn string(v: &Option<AnyValue>) -> &str {
    match v.as_ref().and_then(|v| v.value.as_ref()) {
        Some(any_value::Value::StringValue(s)) => s,
        _ => "",
    }
}

#[tokio::test]
async fn otlp_process_logs_use_the_launch_id_from_the_cri_header() {
    let receiver = LogsReceiver::default();
    let endpoint = receiver.serve().await;
    let destination = OtlpGrpcDestination::new(&endpoint, []).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let first = "3fd323c4649b425885b77fa79e87c3ac";
    let second = "aa1d91e5a84c4f6c885606a79cbc55f6";
    // The first launch left an unfinished piece; it cannot join the second.
    let payload = r#"{"message":"second","service.instance.id":"spoofed"}"#;
    std::fs::write(
        dir.path().join(log_files::file_name("users")),
        format!(
            "2000-01-01T00:00:00Z stdout P:encore-instance={first} first\n\
             2000-01-01T00:00:00Z stdout F:encore-instance={second} {payload}\n"
        ),
    )
    .unwrap();
    let string_attr = |key: &str, value: &str| KeyValue {
        key: key.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        }),
    };
    let cfg = LogCollectorConfig {
        destinations: vec![("test".into(), Arc::new(destination))],
        resource: vec![
            string_attr("container.id", "runtime-container"),
            string_attr("service.instance.id", "supervisor-launch"),
        ],
        ..config(dir.path())
    };
    let (collector, tx) = LogCollector::spawn(cfg, Vec::new());
    assert!(tx.send(Record {
        body: Some("third".into()),
        service: Some("encore.supervisor".into()),
        ..Default::default()
    }));
    collector.shutdown(DRAIN).await;

    let requests = receiver.requests.lock().unwrap();
    let mut got = BTreeMap::new();
    for rl in requests.iter().flat_map(|r| &r.resource_logs) {
        let attrs = &rl.resource.as_ref().unwrap().attributes;
        let attr = |key| string(&attrs.iter().find(|kv| kv.key == key).unwrap().value);
        assert_eq!(attr("container.id"), "runtime-container");
        let id = attr("service.instance.id");
        let service = attr("service.name");
        for r in rl.scope_logs.iter().flat_map(|s| &s.log_records) {
            assert!(got.insert(string(&r.body), (service, id)).is_none());
        }
    }
    assert_eq!(
        got,
        BTreeMap::from([
            ("first", ("users", first)),
            ("second", ("users", second)),
            ("third", ("encore.supervisor", "supervisor-launch")),
        ])
    );
}

#[tokio::test]
async fn the_otlp_sink_exports_resource_logs_per_service() {
    let receiver = LogsReceiver::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(LogsServiceServer::new(receiver.clone()))
            .serve_with_incoming(incoming),
    );

    let dir = tempfile::tempdir().unwrap();
    let mut a = LogWriter::new(dir.path(), "a");
    let mut b = LogWriter::new(dir.path(), "b");
    for i in 0..3 {
        a.out(&format!("a{i}"));
        b.out(&format!("b{i}"));
    }
    let destination = OtlpGrpcDestination::new(&format!("http://{addr}"), []).unwrap();
    let cfg = LogCollectorConfig {
        destinations: vec![("test".into(), Arc::new(destination))],
        resource: vec![KeyValue {
            key: "deployment.environment.name".into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue("prod".into())),
            }),
        }],
        ..config(dir.path())
    };
    let (collector, tx) = LogCollector::spawn(cfg, Vec::new());
    assert!(tx.send(Record {
        body: Some("from the supervisor".into()),
        service: Some("supervisor".into()),
        ..Default::default()
    }));
    let stats = collector.shutdown(DRAIN).await;
    assert_eq!(stats.sinks[0].name, "otlp:test");
    assert_eq!(stats.sinks[0].dropped, 0);

    let mut got: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for req in receiver.requests.lock().unwrap().iter() {
        for rl in &req.resource_logs {
            let attrs = &rl.resource.as_ref().unwrap().attributes;
            assert_eq!(attrs[0].key, "service.name");
            assert_eq!(attrs[1].key, "deployment.environment.name");
            assert_eq!(string(&attrs[1].value), "prod");
            let records = got.entry(string(&attrs[0].value).to_owned()).or_default();
            for sl in &rl.scope_logs {
                for r in &sl.log_records {
                    assert!(r.time_unix_nano > 0 && r.observed_time_unix_nano > 0);
                    records.push(string(&r.body).to_owned());
                }
            }
        }
    }
    assert_eq!(
        got,
        BTreeMap::from([
            ("a".to_string(), numbered("a", 0..3)),
            ("b".to_string(), numbered("b", 0..3)),
            ("supervisor".to_string(), vec!["from the supervisor".into()]),
        ])
    );
}

#[tokio::test]
async fn every_logs_destination_gets_every_record_and_a_failing_one_holds_up_none() {
    use encore_runtimecfg::pb;
    use pb::OtlpGrpc;
    use pb::telemetry_destination::Kind;

    let (a, b) = (LogsReceiver::default(), LogsReceiver::default());
    let failing = LogsReceiver {
        failing: true,
        ..Default::default()
    };
    let mut destinations = Vec::new();
    for (rid, receiver) in [("a", &a), ("failing", &failing), ("b", &b)] {
        destinations.push(pb::TelemetryDestination {
            rid: rid.into(),
            kind: Some(Kind::OtlpGrpc(OtlpGrpc {
                auth: None,
                endpoint: receiver.serve().await,
                ..Default::default()
            })),
        });
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg = LogCollectorConfig {
        flush_interval: Duration::from_millis(50),
        ..LogCollectorConfig::from_proto(dir.path(), Encoder::Off, &destinations, |err| {
            panic!("{err}")
        })
    };
    let (collector, tx) = LogCollector::spawn(cfg, Vec::new());
    for i in 0..3 {
        assert!(tx.send(Record {
            body: Some(format!("r{i}")),
            ..Default::default()
        }));
    }

    let received = async {
        while a.bodies().len() < 3 || b.bodies().len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(TIMEOUT, received)
        .await
        .expect("the healthy destinations got every record");
    assert_eq!(a.bodies(), numbered("r", 0..3));
    assert_eq!(b.bodies(), numbered("r", 0..3));
    assert!(failing.hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    assert!(failing.bodies().is_empty());

    let stats = collector.shutdown(DRAIN).await;
    let names: Vec<_> = stats.sinks.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["otlp:a", "otlp:failing", "otlp:b"]);
    assert_eq!((stats.sinks[0].dropped, stats.sinks[2].dropped), (0, 0));
}

#[tokio::test]
async fn a_full_in_process_queue_drops_and_counts() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = LogCollectorConfig {
        in_process_queue: 4,
        ..config(dir.path())
    };
    let sink = Collecting::default();
    let (collector, tx) = LogCollector::spawn(cfg, vec![sink.boxed()]);
    // The collector's task does not run until this one yields.
    let started = std::time::Instant::now();
    let sent: Vec<bool> = (0..100)
        .map(|i| {
            tx.send(Record {
                body: Some(format!("r{i}")),
                ..Default::default()
            })
        })
        .collect();
    assert!(started.elapsed() < Duration::from_millis(100));
    assert_eq!(sent.iter().filter(|s| **s).count(), 4);
    assert_eq!(collector.stats().in_process_dropped, 96);

    let stats = collector.shutdown(DRAIN).await;
    let bodies: Vec<String> = sink
        .entries()
        .into_iter()
        .map(|e| e.record.body.unwrap())
        .collect();
    assert_eq!(bodies, numbered("r", 0..4));
    assert!(sink.entries().iter().all(|e| e.stream == Stream::Stderr));
    assert_eq!(stats.records, 4);
    assert!(!tx.send(Record::default()), "stopped");
}

/// Writes nothing until let through.
struct Gated {
    gate: Arc<Semaphore>,
    inner: Collecting,
}

#[async_trait]
impl Sink for Gated {
    fn name(&self) -> &str {
        "gated"
    }

    async fn write(&mut self, entries: &[Entry]) -> u64 {
        self.gate.acquire().await.unwrap().forget();
        self.inner.write(entries).await
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_times_out_on_a_sink_after_the_reader_finishes() {
    let dir = tempfile::tempdir().unwrap();
    LogWriter::new(dir.path(), "a").out("last line");
    let fast = Collecting::default();
    let blocked = Gated {
        gate: Arc::new(Semaphore::new(0)),
        inner: Collecting::default(),
    };
    let (collector, _tx) =
        LogCollector::spawn(config(dir.path()), vec![fast.boxed(), Box::new(blocked)]);

    let start = tokio::time::Instant::now();
    let stats = tokio::time::timeout(TIMEOUT, collector.shutdown(DRAIN))
        .await
        .unwrap();
    assert_eq!(start.elapsed(), DRAIN);
    assert_eq!(fast.bodies("a"), ["last line"]);
    assert_eq!(stats.lines_read, 1);
    assert_eq!(stats.unread_lines, 0);
}

#[tokio::test]
async fn a_slow_sink_drops_its_own_batches_only() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = LogCollectorConfig {
        batch_records: 1,
        sink_queue: 4,
        ..config(dir.path())
    };
    let fast = Collecting::default();
    let gate = Arc::new(Semaphore::new(0));
    let slow = Gated {
        gate: gate.clone(),
        inner: Collecting::default(),
    };
    let slow_entries = slow.inner.clone();
    let (collector, tx) = LogCollector::spawn(cfg, vec![fast.boxed(), Box::new(slow)]);
    for i in 0..30 {
        assert!(tx.send(Record {
            body: Some(format!("r{i}")),
            ..Default::default()
        }));
        fast.wait_for(i + 1).await;
    }
    // One batch in the slow sink's write, four queued.
    assert_eq!(collector.stats().sinks[1].dropped, 25);
    gate.add_permits(100);
    let stats = collector.shutdown(DRAIN).await;

    assert_eq!(fast.entries().len(), 30);
    assert_eq!(slow_entries.entries().len(), 5);
    assert_eq!(stats.sinks[0].dropped, 0);
    assert_eq!(stats.sinks[1].dropped, 25);
}

#[tokio::test]
async fn a_file_past_the_read_budget_is_read_without_waiting_for_a_poll() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = LogWriter::new(dir.path(), "a");
    // 12 MiB: three read budgets.
    let pad = "x".repeat(4096);
    for i in 0..3000 {
        a.out(&format!("{i} {pad}"));
    }
    let cfg = LogCollectorConfig {
        poll_interval: Duration::from_secs(3600),
        ..config(dir.path())
    };
    let sink = Collecting::default();
    let (collector, _tx) = LogCollector::spawn(cfg, vec![sink.boxed()]);
    sink.wait_for(3000).await;
    collector.shutdown(DRAIN).await;
}

#[test]
fn shutdown_with_a_process_still_writing_ends_its_reads() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = LogWriter::new(dir.path(), "a");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = std::thread::spawn({
        let stop = stop.clone();
        move || {
            let pad = "x".repeat(1024);
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for _ in 0..16 {
                    a.out(&pad);
                }
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let cfg = LogCollectorConfig {
            poll_interval: Duration::from_secs(3600),
            ..config(dir.path())
        };
        let (collector, _tx) = LogCollector::spawn(cfg, Vec::new());
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = std::time::Instant::now();
        collector.shutdown(Duration::from_millis(300)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
    });
    // Dropping the runtime waits for blocking reads.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(rt);
        let _ = done_tx.send(());
    });
    let dropped = done_rx.recv_timeout(Duration::from_secs(5));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();
    assert!(dropped.is_ok(), "reads went on after shutdown");
}

#[tokio::test]
async fn a_workers_records_are_its_services_naming_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let mut worker = LogWriter::new(dir.path(), "orders.indexer");
    let mut service = LogWriter::new(dir.path(), "orders");
    worker.out("indexing");
    service.out("serving");

    let sink = Collecting::default();
    let config = LogCollectorConfig {
        workers: [(
            "orders.indexer".to_string(),
            ("orders".to_string(), "indexer".to_string()),
        )]
        .into(),
        ..config(dir.path())
    };
    let (collector, _tx) = LogCollector::spawn(config, vec![sink.boxed()]);
    sink.wait_for(2).await;
    collector.shutdown(DRAIN).await;

    let worker_name = |e: &Entry| {
        e.record
            .attrs
            .get("encore.worker.name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let mut seen: Vec<_> = sink
        .entries()
        .iter()
        .map(|e| {
            (
                e.record.service.clone().unwrap(),
                worker_name(e),
                e.record.body.clone().unwrap(),
            )
        })
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        [
            ("orders".into(), None, "serving".into()),
            ("orders".into(), Some("indexer".into()), "indexing".into()),
        ]
    );
}
