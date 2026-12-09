//! A synthetic run that drives the Run TUI without a daemon.
//!
//! Run it with `cargo run -p encore-run-tui --example demo`. It fabricates
//! services, infra, requests, logs, a cold start, a reload with an error and a
//! service that won't start, so every part of the UI can be seen and iterated
//! on in isolation. It answers the TUI's commands too: `w` warms the cold
//! service, `r` in the Errors view fixes the broken one, and `⏎` on a request
//! gets a made-up trace.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tokio::time::sleep;

use encore_run_tui::event::*;

type Tx = mpsc::Sender<Stamped>;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let (ev_tx, ev_rx) = mpsc::channel::<Stamped>(256);
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<TuiCommand>();

    let feeder = tokio::spawn(feed(ev_tx.clone()));

    // Play the daemon's part for the TUI's commands.
    let cmd_task = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                // On a graceful stop, emit Exit so the TUI drains and quits.
                TuiCommand::Stop => send(&ev_tx, RunEvent::Exit(0)).await,
                TuiCommand::ForceQuit | TuiCommand::OpenUrl(_) => {}
                TuiCommand::Run(Command::Warm { .. }) => {
                    tokio::spawn(start_service(ev_tx.clone(), "reports", "py", 4105, "warm"));
                }
                TuiCommand::Run(Command::Retry { .. }) => {
                    tokio::spawn(start_service(ev_tx.clone(), "reports", "py", 4105, "retry"));
                }
                // A database applies its migrations by starting again.
                TuiCommand::Run(Command::Migrate { databases, .. }) => {
                    for db in databases {
                        send(&ev_tx, database(&db, UnitState::Starting, &["users"])).await;
                        sleep(Duration::from_millis(300)).await;
                        send(&ev_tx, database(&db, UnitState::Active, &["users"])).await;
                    }
                }
                TuiCommand::Run(Command::FetchTrace { trace_id }) => {
                    sleep(Duration::from_millis(120)).await;
                    send(&ev_tx, RunEvent::Trace(trace(trace_id))).await;
                }
            }
        }
    });

    let root = std::env::current_dir()?;
    let code = encore_run_tui::run(ev_rx, cmd_tx, root).await?;
    feeder.abort();
    cmd_task.abort();
    std::process::exit(code);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

async fn send(tx: &Tx, event: RunEvent) {
    let _ = tx
        .send(Stamped {
            ts_ms: now_ms(),
            event,
        })
        .await;
}

async fn pause(ms: u64) {
    sleep(Duration::from_millis(ms)).await;
}

fn service(name: &str, lang: &str, port: u16, state: UnitState, cause: &str) -> RunEvent {
    RunEvent::ServiceState(ServiceState {
        port: Some(port),
        lang: lang.into(),
        cause: (!cause.is_empty()).then(|| Cause {
            request_id: None,
            text: cause.into(),
        }),
        ..ServiceState::new(name, UnitKind::Service, state)
    })
}

fn output(unit: &str, line: &str, build: bool) -> RunEvent {
    RunEvent::Output(OutputChunk {
        unit: unit.into(),
        line: line.into(),
        is_stderr: build,
        build,
        notice: false,
    })
}

fn log(svc: &str, level: LogLevel, msg: &str, fields: &[(&str, &str)], span: u64) -> RunEvent {
    RunEvent::Log(LogLine {
        service: svc.into(),
        level,
        message: msg.into(),
        fields: fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        trace_id: String::new(),
        span_id: if span == 0 {
            String::new()
        } else {
            format!("{span:016x}")
        },
        logger: String::new(),
    })
}

fn request(
    id: u64,
    source: ReqSource,
    method: &str,
    path: &str,
    svc: &str,
    parent: u64,
) -> RunEvent {
    // A call made by another request shares its trace.
    let root = if parent == 0 { id } else { parent };
    RunEvent::RequestStarted(RequestStart {
        id,
        source,
        method: method.into(),
        path: path.into(),
        service: svc.into(),
        trace_id: format!(
            "{:016x}{:016x}",
            0x4f2a_91c0_e7d3_b118_u64 ^ (root << 40),
            0xb17e
        ),
        span_id: format!("{id:016x}"),
        parent_span_id: if parent == 0 {
            String::new()
        } else {
            format!("{parent:016x}")
        },
    })
}

fn ended(id: u64, status: u32, duration_ms: u64, held_ms: u64) -> RunEvent {
    RunEvent::RequestEnded(RequestEnd {
        id,
        status,
        duration_ms,
        held_ms,
        error: status >= 400,
    })
}

fn database(name: &str, state: UnitState, services: &[&str]) -> RunEvent {
    RunEvent::DatabaseState(DatabaseState {
        removed: false,
        name: name.into(),
        state,
        services: services.iter().map(|s| s.to_string()).collect(),
        detail: if state == UnitState::Active {
            "created · 7 migrations applied".into()
        } else {
            String::new()
        },
        duration_ms: 0,
        pending_migrations: Vec::new(),
        clickhouse: false,
    })
}

/// Brings a service up the way a real one comes up: build, start, ready.
async fn start_service(
    tx: Tx,
    name: &'static str,
    lang: &'static str,
    port: u16,
    cause: &'static str,
) {
    let building = matches!(lang, "go" | "rs");
    if building {
        send(&tx, service(name, lang, port, UnitState::Building, cause)).await;
        for line in [
            "Compiling serde v1.0.210",
            "Compiling tokio v1.38.0",
            "Compiling app v0.1.0",
        ] {
            pause(300).await;
            send(&tx, output(name, line, true)).await;
        }
    }
    send(&tx, service(name, lang, port, UnitState::Starting, cause)).await;
    pause(250).await;
    send(&tx, output(name, "loading config", false)).await;
    pause(250).await;
    send(&tx, output(name, &format!("listening on :{port}"), false)).await;
    if name == "users" {
        send(
            &tx,
            log(
                name,
                LogLevel::Warn,
                "JWT_SECRET not set, using insecure dev default",
                &[],
                0,
            ),
        )
        .await;
    }
    send(&tx, service(name, lang, port, UnitState::Active, "")).await;
    send(&tx, RunEvent::ProblemResolved(format!("startup/{name}"))).await;
}

async fn feed(tx: Tx) {
    send(
        &tx,
        RunEvent::Started(RunInfo {
            app: "myapp".into(),
            namespace: "default".into(),
            watch: true,
            proxy_url: "http://127.0.0.1:4000".into(),
            dashboard_url: "http://127.0.0.1:9400/myapp".into(),
            external_databases: Vec::new(),
            external_topics: Vec::new(),
        }),
    )
    .await;

    // What the app is made of shows before any of it starts.
    for (name, lang, port) in [
        ("users", "ts", 4101),
        ("orders", "go", 4102),
        ("billing", "rs", 4103),
        ("email", "py", 4104),
        ("reports", "py", 4105),
    ] {
        send(
            &tx,
            RunEvent::ServiceState(ServiceState {
                lang: lang.into(),
                port: Some(port),
                ..ServiceState::new(name, UnitKind::Service, UnitState::Inactive)
            }),
        )
        .await;
    }
    for (db, svc) in [
        ("users", "users"),
        ("orders", "orders"),
        ("billing", "billing"),
        ("reports", "reports"),
    ] {
        send(&tx, database(db, UnitState::Inactive, &[svc])).await;
    }
    for (kind, endpoint, children) in [
        (InfraKind::Sql, "127.0.0.1:5432", vec![]),
        (
            InfraKind::PubSub,
            "127.0.0.1:4150",
            vec![("email", "order-created · 0 pending")],
        ),
        (
            InfraKind::Objects,
            "127.0.0.1:9000",
            vec![("receipts", "128 objs · 3.1 MB")],
        ),
    ] {
        send(
            &tx,
            RunEvent::InfraState(InfraState {
                kind,
                state: UnitState::Active,
                endpoint: Some(endpoint.into()),
                children: Some(
                    children
                        .into_iter()
                        .map(|(name, status)| InfraChild {
                            name: name.into(),
                            status: status.into(),
                        })
                        .collect(),
                ),
            }),
        )
        .await;
    }
    send(
        &tx,
        RunEvent::Gateways(Gateways {
            urls: vec![("api".into(), "http://localhost:4000".into())],
            default_gateway: "api".into(),
        }),
    )
    .await;

    // The service set starts three of the five; `billing` and `reports` stay
    // cold until something needs them.
    let boots = [
        ("users", "ts", 4101),
        ("orders", "go", 4102),
        ("email", "py", 4104),
    ]
    .map(|(name, lang, port)| {
        tokio::spawn(start_service(tx.clone(), name, lang, port, "service set"))
    });
    for boot in boots {
        let _ = boot.await;
    }
    send(
        &tx,
        RunEvent::ServiceState(ServiceState {
            port: Some(5173),
            ..ServiceState::new("web", UnitKind::Frontend, UnitState::Active)
        }),
    )
    .await;

    let stats = tx.clone();
    tokio::spawn(async move {
        let mut tick = 0.0_f32;
        loop {
            tick += 1.0;
            let wobble = (tick * 0.7).sin().abs();
            send(
                &stats,
                RunEvent::Stats(vec![
                    UnitStats {
                        name: "users".into(),
                        cpu_pct: 1.5 + wobble,
                        mem_bytes: 84 << 20,
                    },
                    UnitStats {
                        name: "orders".into(),
                        cpu_pct: 0.4 + wobble / 2.0,
                        mem_bytes: 31 << 20,
                    },
                    UnitStats {
                        name: "billing".into(),
                        cpu_pct: 0.3,
                        mem_bytes: 12 << 20,
                    },
                    UnitStats {
                        name: "email".into(),
                        cpu_pct: 1.4,
                        mem_bytes: 96 << 20,
                    },
                    UnitStats {
                        name: "web".into(),
                        cpu_pct: 0.4,
                        mem_bytes: 212 << 20,
                    },
                ]),
            )
            .await;
            pause(2000).await;
        }
    });

    pause(600).await;
    let mut id = 0;
    let mut next = || {
        id += 1;
        id
    };

    // A plain request, then one whose first query starts its database.
    let r = next();
    send(
        &tx,
        request(r, ReqSource::Http, "GET", "/users/me", "users", 0),
    )
    .await;
    send(&tx, database("users", UnitState::Starting, &["users"])).await;
    pause(190).await;
    send(&tx, database("users", UnitState::Active, &["users"])).await;
    pause(12).await;
    send(&tx, ended(r, 200, 202, 0)).await;

    // A request that fails two services deep.
    pause(900).await;
    let r = next();
    send(
        &tx,
        request(r, ReqSource::Http, "POST", "/orders", "orders", 0),
    )
    .await;
    pause(2).await;
    send(
        &tx,
        log(
            "orders",
            LogLevel::Info,
            "creating order",
            &[("user", "55"), ("items", "3"), ("total", "129.00")],
            r,
        ),
    )
    .await;
    // The call lands on a cold service: the request is held while it builds.
    let call = next();
    send(
        &tx,
        request(call, ReqSource::Http, "POST", "/charge", "billing", r),
    )
    .await;
    send(
        &tx,
        RunEvent::ServiceState(ServiceState {
            port: Some(4103),
            lang: "rs".into(),
            cause: Some(Cause {
                request_id: Some(call),
                text: String::new(),
            }),
            ..ServiceState::new("billing", UnitKind::Service, UnitState::Building)
        }),
    )
    .await;
    for line in ["Compiling billing v0.1.0", "Finished dev profile in 1.21s"] {
        pause(600).await;
        send(&tx, output("billing", line, true)).await;
    }
    send(&tx, service("billing", "rs", 4103, UnitState::Starting, "")).await;
    pause(400).await;
    send(&tx, service("billing", "rs", 4103, UnitState::Active, "")).await;
    pause(60).await;
    send(
        &tx,
        log(
            "billing",
            LogLevel::Error,
            "insufficient funds",
            &[("user", "55"), ("balance", "42.10"), ("amount", "129.00")],
            call,
        ),
    )
    .await;
    send(&tx, ended(call, 402, 1731, 1660)).await;
    send(
        &tx,
        log(
            "orders",
            LogLevel::Error,
            "charge failed",
            &[("err", "billing: 402 insufficient funds")],
            r,
        ),
    )
    .await;
    send(&tx, ended(r, 500, 1748, 0)).await;

    // A delivery, on its own row.
    pause(300).await;
    let r = next();
    send(
        &tx,
        request(r, ReqSource::PubSub, "", "order-created", "email", 0),
    )
    .await;
    pause(14).await;
    send(
        &tx,
        log(
            "email",
            LogLevel::Info,
            "receipt stored",
            &[("order", "1121"), ("key", "receipts/1121.pdf")],
            r,
        ),
    )
    .await;
    send(&tx, ended(r, 200, 18, 0)).await;

    // A save that doesn't parse: one line here, the rest in the Errors view.
    pause(1500).await;
    send(
        &tx,
        RunEvent::Reload(Reload {
            id: 1,
            phase: ReloadPhase::Started {
                paths: vec!["email/subscriptions.py".into()],
            },
        }),
    )
    .await;
    pause(26).await;
    let rendered = "error[ENC0204]: subscription references unknown topic \"order-shipped\"\n   ┌─ email/subscriptions.py:12:30\n   │\n12 │ order_shipped = Subscription(\"order-shipped\", handler=on_shipped)\n   │                              ^^^^^^^^^^^^^^^ no topic named \"order-shipped\"\n   │\n   = help: declared topics: order-created";
    send(
        &tx,
        RunEvent::Diagnostic(Diagnostic {
            severity: Severity::Error,
            summary: "error[ENC0204]: subscription references unknown topic \"order-shipped\""
                .into(),
            rendered: rendered.into(),
            fatal: false,
        }),
    )
    .await;
    send(
        &tx,
        RunEvent::Problem(Problem {
            id: "parse".into(),
            unit: String::new(),
            unit_kind: UnitKind::Service,
            resource: String::new(),
            kind: ProblemKind::Parse,
            summary: "1 error".into(),
            detail: rendered.into(),
            command: String::new(),
            exit_code: None,
            attempts: 0,
            previous_build: true,
        }),
    )
    .await;
    send(
        &tx,
        RunEvent::Reload(Reload {
            id: 1,
            phase: ReloadPhase::Ended {
                affected: vec![],
                frontends: 0,
                total: 5,
                errors: 1,
                frontends_changed: false,
            },
        }),
    )
    .await;

    // A migration added while its database is up: pending until `m` (or the
    // banner's button) applies it.
    pause(1200).await;
    let migration = "users/migrations/4_add_email.up.sql";
    send(
        &tx,
        RunEvent::Reload(Reload {
            id: 2,
            phase: ReloadPhase::Started {
                paths: vec![migration.into()],
            },
        }),
    )
    .await;
    pause(30).await;
    send(
        &tx,
        RunEvent::Reload(Reload {
            id: 2,
            phase: ReloadPhase::Ended {
                affected: vec![],
                frontends: 0,
                total: 5,
                errors: 0,
                frontends_changed: false,
            },
        }),
    )
    .await;
    pause(60).await;
    send(
        &tx,
        RunEvent::DatabaseState(DatabaseState {
            removed: false,
            pending_migrations: vec![Migration {
                number: 4,
                filename: "4_add_email.up.sql".into(),
                description: "add_email".into(),
            }],
            ..match database("users", UnitState::Active, &["users"]) {
                RunEvent::DatabaseState(d) => d,
                _ => unreachable!(),
            }
        }),
    )
    .await;

    // A service that won't start (until `r` retries it from the Errors view).
    pause(1200).await;
    send(
        &tx,
        service("reports", "py", 4105, UnitState::Starting, "warm"),
    )
    .await;
    for line in [
        "Traceback (most recent call last):",
        "  File \"reports/main.py\", line 3, in <module>",
        "    from reports.export import render_xlsx",
        "  File \"reports/export.py\", line 1, in <module>",
        "    import openpyxl",
        "ModuleNotFoundError: No module named 'openpyxl'",
    ] {
        send(&tx, output("reports", line, false)).await;
    }
    pause(400).await;
    send(&tx, service("reports", "py", 4105, UnitState::Failed, "")).await;
    send(&tx, RunEvent::Problem(Problem {
        id: "startup/reports".into(),
        unit: "reports".into(),
        unit_kind: UnitKind::Service,
        resource: String::new(),
        kind: ProblemKind::Startup,
        summary: "failed to start · exit code 1".into(),
        detail: "Traceback (most recent call last):\n  File \"reports/main.py\", line 3, in <module>\n    from reports.export import render_xlsx\n  File \"reports/export.py\", line 1, in <module>\n    import openpyxl\nModuleNotFoundError: No module named 'openpyxl'".into(),
        command: "uv run python -m reports".into(),
        exit_code: Some(1),
        attempts: 1,
        previous_build: false,
    }))
    .await;

    // Then steady traffic, with the odd slow one and a long-running export.
    let routes = [
        ("GET", "/users/me", "users", 200, 9),
        ("GET", "/orders?limit=20", "orders", 200, 31),
        ("GET", "/orders/1122", "orders", 404, 4),
        ("POST", "/users/login", "users", 200, 142),
        ("GET", "/orders/export.csv", "orders", 200, 6200),
        ("POST", "/invoices", "billing", 201, 42),
    ];
    let mut n = 0;
    loop {
        let (method, path, svc, status, ms) = routes[n % routes.len()];
        n += 1;
        let r = next();
        let tx = tx.clone();
        tokio::spawn(async move {
            send(&tx, request(r, ReqSource::Http, method, path, svc, 0)).await;
            if path == "/users/login" {
                pause(ms - 10).await;
                send(
                    &tx,
                    log(
                        svc,
                        LogLevel::Warn,
                        "slow password hash",
                        &[("cost", "14"), ("ms", "131")],
                        r,
                    ),
                )
                .await;
                pause(10).await;
            } else {
                pause(ms).await;
            }
            send(&tx, ended(r, status, ms, 0)).await;
        });
        // Quiet for a while every so often, so the divider shows.
        pause(if n % 12 == 0 { 35_000 } else { 1400 }).await;
    }
}

/// A made-up trace for whatever request the inspector asks about.
fn trace(trace_id: String) -> TraceView {
    let span =
        |kind, depth, label: &str, start_ms, dur_ms, error, attrs: &[(&str, &str)]| SpanView {
            kind,
            depth,
            label: label.into(),
            start_ms,
            dur_ms,
            error,
            attrs: attrs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            orphan: false,
            service: String::new(),
            span_kind: String::new(),
            resource: Vec::new(),
            scope: String::new(),
            span_id: String::new(),
            events: Vec::new(),
            links: Vec::new(),
        };
    TraceView {
        trace_id,
        error: None,
        complete: true,
        spans: vec![
            span(
                SpanKind::Request,
                0,
                "orders.Create",
                0.0,
                88.0,
                true,
                &[
                    ("request", "POST /orders"),
                    ("request header content-type", "application/json"),
                    ("request body", "{\"user\": 55, \"items\": 3}"),
                    ("source", "orders/create.go:41"),
                    ("status", "500"),
                    ("error", "billing: 402 insufficient funds"),
                ],
            ),
            span(
                SpanKind::Db,
                1,
                "SELECT * FROM carts WHERE user_id = $1",
                1.0,
                3.1,
                false,
                &[
                    ("query", "SELECT *\nFROM carts\nWHERE user_id = $1"),
                    ("source", "orders/create.go:52"),
                ],
            ),
            span(
                SpanKind::Rpc,
                1,
                "billing.Charge",
                4.0,
                71.0,
                true,
                &[
                    ("target", "billing.Charge"),
                    ("error", "insufficient funds"),
                ],
            ),
            span(
                SpanKind::Db,
                2,
                "SELECT balance FROM accounts WHERE user_id = $1",
                5.0,
                1.8,
                false,
                &[("query", "SELECT balance FROM accounts WHERE user_id = $1")],
            ),
            span(
                SpanKind::Log,
                2,
                "insufficient funds",
                76.0,
                0.0,
                true,
                &[("user", "55"), ("balance", "42.10")],
            ),
            span(SpanKind::Db, 1, "ROLLBACK", 77.0, 0.4, false, &[]),
            span(SpanKind::Log, 1, "charge failed", 80.0, 0.0, true, &[]),
        ],
    }
}
