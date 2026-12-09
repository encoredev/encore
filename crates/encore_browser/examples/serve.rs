//! Runs a browser as a test session would, for trying a tool against it by
//! hand:
//!
//!     cargo run -p encore-browser --example serve -- <chromium> <out.html> [port=addr[:api]]...
//!
//! Prints the endpoint to connect to. A line on stdin ends the browser and
//! writes its recording.

use std::io::BufRead as _;

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let executable = args.next().expect("the browser's path");
    let out = args.next().expect("where to write the recording");
    let routes = args
        .map(|arg| {
            let (port, to) = arg.split_once('=').expect("port=addr");
            let (to, api) = match to.strip_suffix(":api") {
                Some(to) => (to, true),
                None => (to, false),
            };
            encore_browser::Route {
                name: format!("route-{port}"),
                port: port.parse().expect("a port"),
                to: to.parse().expect("an address"),
                api,
            }
        })
        .collect();
    let (spans, mut ended) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(span) = ended.recv().await {
            let span: encore_browser::Span = span;
            eprintln!(
                "span {:<8} {} parent={} {}",
                span.kind.as_str(),
                span.name,
                span.parent
                    .as_ref()
                    .map(encore_browser::hex_id)
                    .unwrap_or_default(),
                span.error.unwrap_or_default()
            );
        }
    });
    let browser = encore_browser::Browser::launch(encore_browser::Config {
        executable: executable.into(),
        routes,
        tagging: encore_browser::Tagging {
            headers: vec![(
                "x-encore-meta-ctx-encore-test".into(),
                "0123456789abcdef".into(),
            )],
            trace_id: Some("0af7651916cd43dd8448eb211c80319c".into()),
        },
        info: serde_json::json!({"recording": out}),
        spans: Some(spans),
        ..Default::default()
    })
    .await
    .expect("launch");
    println!("{}", browser.ws_url());

    tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
    })
    .await
    .unwrap();
    let recording = browser.finish(true).await.expect("kept");
    let meta = encore_browser::viewer::Meta {
        name: "tried by hand".into(),
        suite: "example".into(),
        outcome: "failed".into(),
        ..Default::default()
    };
    std::fs::write(&out, recording.html(&meta, &recording.rows())).expect("write");
    eprintln!(
        "wrote {out}: {} pages, {} spans",
        recording.pages.len(),
        recording.spans.len()
    );
}
