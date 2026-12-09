//! The Rust driver of the conformance suite for generated gRPC clients
//! (`tests/conformance/grpc-clients`, whose README is its spec): runs every
//! case for `$CONFORMANCE_TARGET` against `$CONFORMANCE_URL`, the base URL
//! of the service `conformance`, with the client Encore generates for it,
//! and prints the transcript on stdout.

mod encore_gen;
mod json;

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture as _};
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use encore::ErrCode;
use encore::clients::generated::prost_types;
use encore::clients::{CallError, Stream};
use encore::opentelemetry::Context;
use encore::opentelemetry::trace::{
    FutureExt as _, SpanContext, SpanId, TraceContextExt as _, TraceFlags, TraceId, TraceState,
};
use encore::reqctx::Field;
use prost_reflect::{DescriptorPool, DynamicMessage};
use tokio::sync::mpsc;

use encore_gen::clients::conformance::grpc;
use encore_gen::clients::conformance::grpc::conformance::v1::{Detail, Packed};
use encore_gen::clients::conformance::grpc::conformance_v_1_conformance as conformance;
use grpc::{CountRequest, Defaults, FailRequest, Item, Names, StallRequest, Values};

/// The Request Context field `inspect` sends.
static PLAN: Field<String> = Field::new("plan");

/// How long a case with a deadline may take.
const PROMPT: Duration = Duration::from_secs(2);

fn main() {
    let target = std::env::var("CONFORMANCE_TARGET").expect("CONFORMANCE_TARGET");
    let url = std::env::var("CONFORMANCE_URL").expect("CONFORMANCE_URL");
    let config = serde_json::json!({
        "environment": {
            "app_id": "conformance", "app_slug": "conformance", "env_id": "local",
            "env_name": "local", "env_type": "development", "cloud": "local",
        },
        "deployment": {
            "deploy_id": "conformance",
            "hosted_services": [{"name": "driver"}],
            "service_discovery": {"services": {"conformance": {"base_url": url}}},
        },
    });
    // SAFETY: set before the runtime starts, and before any other thread.
    unsafe { std::env::set_var("ENCORE_RUNTIME_CONFIG", config.to_string()) };

    let pool = descriptors();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let cases = Cases { pool };
        match target.as_str() {
            "reset" | "http502" | "silent" => cases.special().await,
            _ => cases.all().await,
        }
    });
}

/// The suite's protos, compiled with their imports: what the answers are
/// decoded with for the transcript.
fn descriptors() -> DescriptorPool {
    let proto = concat!(env!("CARGO_MANIFEST_DIR"), "/../proto");
    let mut compiler = protox::Compiler::new([proto]).expect("the suite's protos");
    compiler.include_imports(true);
    compiler
        .open_files(["conformance/v1/conformance.proto"])
        .expect("the suite's protos compile");
    DescriptorPool::decode(compiler.encode_file_descriptor_set().as_slice())
        .expect("the suite's descriptors")
}

/// Prints a case's result.
fn print(case: &str, result: impl std::fmt::Display) {
    println!("{case}: {result}");
}

/// An error, as the transcript writes it.
fn error(err: &CallError) -> String {
    format!("error {}", code(err.code))
}

/// A code's gRPC name, in lower snake case.
fn code(code: ErrCode) -> &'static str {
    match code {
        ErrCode::Canceled => "cancelled",
        ErrCode::Unknown => "unknown",
        ErrCode::InvalidArgument => "invalid_argument",
        ErrCode::DeadlineExceeded => "deadline_exceeded",
        ErrCode::NotFound => "not_found",
        ErrCode::AlreadyExists => "already_exists",
        ErrCode::PermissionDenied => "permission_denied",
        ErrCode::ResourceExhausted => "resource_exhausted",
        ErrCode::FailedPrecondition => "failed_precondition",
        ErrCode::Aborted => "aborted",
        ErrCode::OutOfRange => "out_of_range",
        ErrCode::Unimplemented => "unimplemented",
        ErrCode::Internal => "internal",
        ErrCode::Unavailable => "unavailable",
        ErrCode::DataLoss => "data_loss",
        ErrCode::Unauthenticated => "unauthenticated",
    }
}

/// Runs `call`, a case with a deadline, and answers its result, or that it
/// took too long.
async fn prompt(call: impl Future<Output = String>) -> String {
    let start = Instant::now();
    let result = call.await;
    let took = start.elapsed();
    if took > PROMPT {
        return format!("too slow ({}ms)", took.as_millis());
    }
    result
}

/// A stream of the messages sent on a channel, until it closes.
struct Sent<T>(mpsc::UnboundedReceiver<T>);

impl<T> Stream for Sent<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<T>> {
        self.0.poll_recv(cx)
    }
}

/// A stream of `items`.
fn items(items: impl IntoIterator<Item = i64>) -> Sent<Item> {
    let (tx, rx) = mpsc::unbounded_channel();
    for n in items {
        tx.send(item(n)).unwrap();
    }
    Sent(rx)
}

fn item(n: i64) -> Item {
    Item {
        n,
        ..Default::default()
    }
}

/// The cases, and how they write their answers.
struct Cases {
    pool: DescriptorPool,
}

impl Cases {
    /// `message`'s JSON, and the numbers of the fields its schema lacks.
    fn json<M: encore::clients::generated::prost::Message>(
        &self,
        message: &M,
        name: &str,
    ) -> String {
        let desc = self
            .pool
            .get_message_by_name(name)
            .unwrap_or_else(|| panic!("no message {name}"));
        let decoded = DynamicMessage::decode(desc, message.encode_to_vec().as_slice())
            .expect("the answer decodes again");
        let mut out = json::message(&self.pool, &decoded);
        let unknown = json::unknown(&decoded);
        if !unknown.is_empty() {
            let numbers: Vec<String> = unknown.iter().map(u32::to_string).collect();
            out.push_str(&format!(" unknown=[{}]", numbers.join(",")));
        }
        out
    }

    /// The answer to `Echo` with `values`, as the transcript writes it.
    async fn echo(&self, values: Values) -> String {
        match conformance::echo(values).await {
            Ok(answer) => self.json(&answer, "conformance.v1.Values"),
            Err(err) => error(&err),
        }
    }

    /// The one case of `reset`, `http502` and `silent`.
    async fn special(&self) {
        let result = prompt(async {
            match conformance::echo(Values::default())
                .timeout(Duration::from_millis(300))
                .await
            {
                Ok(answer) => self.json(&answer, "conformance.v1.Values"),
                Err(err) => error(&err),
            }
        })
        .await;
        print("echo", result);
    }

    /// Every case of a server's target.
    async fn all(&self) {
        print("echo.scalars", self.echo(scalars()).await);
        print("echo.specials", self.echo(specials()).await);
        print("echo.collections", self.echo(collections()).await);
        print(
            "echo.oneof_empty",
            self.echo(Values {
                choice: Some(grpc::conformance::v1::values::Choice::ChoiceRaw(Vec::new())),
                ..Default::default()
            })
            .await,
        );
        print("echo.wellknown", self.echo(well_known()).await);
        print("echo.names", self.echo(names()).await);
        print("echo.presence", self.presence().await);
        let newer = conformance::newer(()).await;
        print(
            "newer",
            match &newer {
                Ok(answer) => self.json(answer, "conformance.v1.Values"),
                Err(err) => error(err),
            },
        );
        print(
            "newer.roundtrip",
            match newer {
                Ok(answer) => self.echo(answer).await,
                Err(err) => error(&err),
            },
        );
        print("inspect", self.inspect().await);
        print("fail", self.fail().await);
        print(
            "stall",
            prompt(async {
                match conformance::stall(StallRequest {
                    stall_ms: 3000,
                    ..Default::default()
                })
                .timeout(Duration::from_millis(300))
                .await
                {
                    Ok(()) => "ok".to_string(),
                    Err(err) => error(&err),
                }
            })
            .await,
        );
        print("count", self.count(3, 0, 0, None).await);
        print(
            "count.fail",
            prompt(self.count(2, 7, 0, Some(Duration::from_secs(10)))).await,
        );
        print(
            "count.stall",
            prompt(self.count(3, 0, 3000, Some(Duration::from_millis(500)))).await,
        );
        print(
            "sum",
            match conformance::sum(items([1, 2, 3, 4])).await {
                Ok(sum) => sum.n.to_string(),
                Err(err) => error(&err),
            },
        );
        print("chat", self.chat().await);
        print(
            "large",
            match conformance::echo(Values {
                s: "x".repeat(262_144),
                ..Default::default()
            })
            .await
            {
                Ok(answer) => answer.s.len().to_string(),
                Err(err) => error(&err),
            },
        );
    }

    async fn presence(&self) -> String {
        let sent = Values {
            defaults: Some(Defaults {
                z: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        match conformance::echo(sent).await {
            Ok(answer) => {
                let defaults = answer.defaults.clone().unwrap_or_default();
                format!(
                    "{} n={} s={}",
                    self.json(&answer, "conformance.v1.Values"),
                    defaults.n(),
                    defaults.s()
                )
            }
            Err(err) => error(&err),
        }
    }

    async fn inspect(&self) -> String {
        let sc = SpanContext::new(
            TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").unwrap(),
            SpanId::from_hex("b7ad6b7169203331").unwrap(),
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        );
        let cx = Context::new().with_remote_span_context(sc);
        let cx = PLAN.context_in(&cx, &"pro".to_string()).unwrap();
        let seen = conformance::inspect(())
            .header("x-conformance", "yes")
            .into_future()
            .with_context(cx)
            .await;
        match seen {
            Ok(seen) => format!(
                "traceparent={} plan={} header={}",
                seen.traceparent, seen.plan, seen.header
            ),
            Err(err) => error(&err),
        }
    }

    async fn fail(&self) -> String {
        let err = match conformance::fail(FailRequest {
            code: 5,
            message: "nope".to_string(),
            reason: "why".to_string(),
            ..Default::default()
        })
        .await
        {
            Ok(()) => return "ok".to_string(),
            Err(err) => err,
        };
        let details: Vec<String> = err
            .grpc_details
            .iter()
            .map(|any| self.detail(any))
            .collect();
        format!(
            "{} {} details=[{}]",
            error(&err),
            serde_json::to_string(&err.message).unwrap(),
            details.join(",")
        )
    }

    /// A status's detail: its type URL and JSON, unpacked as the message
    /// the client has for it.
    fn detail(&self, any: &prost_types::Any) -> String {
        match any.to_msg::<Detail>() {
            Ok(detail) => format!(
                "{}{}",
                any.type_url,
                self.json(&detail, "conformance.v1.Detail")
            ),
            Err(err) => format!("{} (undecodable: {err})", any.type_url),
        }
    }

    async fn count(
        &self,
        n: i64,
        fail_code: i32,
        stall_ms: i64,
        timeout: Option<Duration>,
    ) -> String {
        let call = conformance::count(CountRequest {
            n,
            fail_code,
            stall_ms,
            ..Default::default()
        });
        let call = match timeout {
            Some(timeout) => call.timeout(timeout),
            None => call,
        };
        let mut stream = match call.await {
            Ok(stream) => stream,
            Err(err) => return error(&err),
        };
        let mut out = Vec::new();
        loop {
            match stream.message().await {
                Ok(Some(item)) => out.push(item.n.to_string()),
                Ok(None) => {
                    out.push("end".to_string());
                    break;
                }
                Err(err) => {
                    out.push(error(&err));
                    break;
                }
            }
        }
        out.join(" ")
    }

    async fn chat(&self) -> String {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut answers = match conformance::chat(Sent(rx)).await {
            Ok(answers) => answers,
            Err(err) => return error(&err),
        };
        let mut out = Vec::new();
        for n in 1..=3 {
            tx.send(item(n)).unwrap();
            match answers.message().await {
                Ok(Some(item)) => out.push(item.n.to_string()),
                Ok(None) => {
                    out.push("end".to_string());
                    return out.join(" ");
                }
                Err(err) => {
                    out.push(error(&err));
                    return out.join(" ");
                }
            }
        }
        drop(tx);
        loop {
            match answers.message().await {
                Ok(Some(item)) => out.push(item.n.to_string()),
                Ok(None) => {
                    out.push("end".to_string());
                    break;
                }
                Err(err) => {
                    out.push(error(&err));
                    break;
                }
            }
        }
        out.join(" ")
    }
}

fn scalars() -> Values {
    Values {
        d: 1.5,
        f: -2.25,
        i64: 9_007_199_254_740_993,
        u64: u64::MAX,
        s64: -9_007_199_254_740_993,
        x64: 18_446_744_073_709_551_614,
        i32: -7,
        b: true,
        s: "héllo ✓".to_string(),
        raw: vec![0x00, 0xff, 0x10],
        color: grpc::Color::Green.into(),
        opt: Some(0),
        ..Default::default()
    }
}

fn specials() -> Values {
    Values {
        d: f64::NAN,
        f: f32::INFINITY,
        ds: vec![f64::NEG_INFINITY, f64::NAN, 0.5],
        by_flag: [(true, "t".to_string()), (false, "f".to_string())].into(),
        by_id: [
            (-1, "m".to_string()),
            (9_007_199_254_740_993, "big".to_string()),
        ]
        .into(),
        ..Default::default()
    }
}

fn collections() -> Values {
    Values {
        i64s: vec![1, -1, 9_007_199_254_740_993],
        colors: vec![grpc::Color::Red.into(), grpc::Color::Green.into()],
        items: vec![item(1), Item::default()],
        by_name: [("a".to_string(), 1), ("b".to_string(), -2)].into(),
        item_by_name: [("x".to_string(), item(3))].into(),
        ..Default::default()
    }
}

fn well_known() -> Values {
    use prost_types::value::Kind;

    let value = |kind: Kind| prost_types::Value { kind: Some(kind) };
    let number = |n: f64| value(Kind::NumberValue(n));
    let string = |s: &str| value(Kind::StringValue(s.to_string()));
    let doc = prost_types::Struct {
        fields: BTreeMap::from([
            (
                "a".to_string(),
                value(Kind::ListValue(prost_types::ListValue {
                    values: vec![
                        number(1.0),
                        string("x"),
                        value(Kind::NullValue(0)),
                        value(Kind::BoolValue(true)),
                    ],
                })),
            ),
            (
                "b".to_string(),
                value(Kind::StructValue(prost_types::Struct {
                    fields: BTreeMap::from([("c".to_string(), string("d"))]),
                })),
            ),
        ]),
    };
    Values {
        at: Some(prost_types::Timestamp {
            // 2026-01-02T03:04:05.5Z
            seconds: 1_767_323_045,
            nanos: 500_000_000,
        }),
        took: Some(prost_types::Duration {
            seconds: 1,
            nanos: 500_000_000,
        }),
        doc: Some(doc),
        any_value: Some(string("v")),
        list: Some(prost_types::ListValue {
            values: vec![number(1.0), string("two")],
        }),
        packed: Some(
            prost_types::Any::from_msg(&Packed {
                note: "p".to_string(),
                ..Default::default()
            })
            .unwrap(),
        ),
        mask: Some(prost_types::FieldMask {
            paths: vec!["a.b".to_string(), "c".to_string()],
        }),
        maybe_text: Some(String::new()),
        maybe_i64: Some(9_007_199_254_740_993),
        maybe_flag: Some(false),
        maybe_raw: Some(b"hi".to_vec()),
        maybe_d: Some(0.5),
        ..Default::default()
    }
}

fn names() -> Values {
    Values {
        names: Some(Names {
            field: "field".to_string(),
            classmethod: "classmethod".to_string(),
            to_string: "to_string".to_string(),
            constructor: "constructor".to_string(),
            value_of: "value_of".to_string(),
            r#type: "type".to_string(),
            self_: "self".to_string(),
            from: "from".to_string(),
            r#async: "async".to_string(),
            func: "func".to_string(),
            default: "default".to_string(),
            none: "none".to_string(),
            string: "string".to_string(),
            reset: "reset".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}
