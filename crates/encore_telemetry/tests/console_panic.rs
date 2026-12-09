//! Queued lines print before a panic is reported.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use encore_telemetry::console::{ConsoleWriter, Encoder, Record};

/// Records what is written, slowly, as one event per write.
#[derive(Clone)]
struct Slow(Arc<Mutex<Vec<String>>>);

impl Write for Slow {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::thread::sleep(Duration::from_millis(200));
        self.0.lock().unwrap().push("line".into());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn queued_lines_print_before_the_panic_is_reported() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let reported = events.clone();
    std::panic::set_hook(Box::new(move |_| {
        reported.lock().unwrap().push("panic".into())
    }));
    let writer = Arc::new(ConsoleWriter::new(Encoder::Json).with_output(Slow(events.clone())));
    writer.flush_on_panic(Duration::from_secs(5));

    let emitting = writer.clone();
    let panicked = std::thread::spawn(move || {
        emitting.emit(Record {
            body: Some("before the panic".into()),
            ..Default::default()
        });
        panic!("boom");
    })
    .join();
    assert!(panicked.is_err());
    let events = events.lock().unwrap().clone();
    let _ = std::panic::take_hook();
    assert_eq!(events, ["line", "panic"]);
}
