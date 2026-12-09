//! What the TUI does outside its own screen: the clipboard, the user's editor,
//! and sending a request again.

use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::app::Replay;

/// Puts `text` on the system clipboard. On a Mac it is handed to `pbcopy`,
/// since Terminal.app doesn't do OSC 52 and iTerm2 only does when allowed to.
/// Otherwise — over SSH, where `pbcopy` would copy on the wrong machine, or
/// when it fails — the terminal is asked to (OSC 52), which needs no platform
/// clipboard tool; a terminal that doesn't support it ignores the sequence.
pub(crate) fn copy_to_clipboard(text: &str) -> io::Result<()> {
    if cfg!(target_os = "macos") && !over_ssh() && pbcopy(text).is_ok() {
        return Ok(());
    }
    let mut out = io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
    out.flush()
}

/// Whether the TUI is running in a session logged into over SSH.
fn over_ssh() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|var| std::env::var_os(var).is_some())
}

/// Puts `text` on the macOS clipboard.
fn pbcopy(text: &str) -> io::Result<()> {
    let mut child = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("piped")
        .write_all(text.as_bytes())?;
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("pbcopy: {status}")))
    }
}

/// Standard base64 with padding. Small enough not to be worth a dependency.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Opens `file` at `line` in the user's editor (`$VISUAL`, then `$EDITOR`),
/// started from `root`, and waits for it to exit. The caller has given up the
/// terminal for the duration. `Err` carries a note for the status line.
pub(crate) async fn open_editor(root: &Path, file: &str, line: u32) -> Result<(), String> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .ok()
        .filter(|e| !e.trim().is_empty())
        .ok_or("set $EDITOR to open files from here")?;
    let (program, args) = editor_command(&editor, file, line).ok_or("$EDITOR is empty")?;
    let status = tokio::process::Command::new(&program)
        .args(&args)
        .current_dir(root)
        .status()
        .await
        .map_err(|err| format!("could not start {program}: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

/// The command line that opens `file` at `line` in `editor`, which may carry
/// arguments of its own (`code --wait`).
fn editor_command(editor: &str, file: &str, line: u32) -> Option<(String, Vec<String>)> {
    let mut words = editor.split_whitespace().map(str::to_string);
    let program = words.next()?;
    let mut args: Vec<String> = words.collect();
    let name = Path::new(&program)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    match name {
        // The VS Code family takes the position with a flag.
        "code" | "code-insiders" | "cursor" | "windsurf" | "codium" => {
            args.push("--goto".to_string());
            args.push(format!("{file}:{line}"));
        }
        "zed" | "subl" | "mate" | "hx" => args.push(format!("{file}:{line}")),
        // vi, vim, nvim, nano, emacs, kak, and most others.
        _ => {
            args.push(format!("+{line}"));
            args.push(file.to_string());
        }
    }
    Some((program, args))
}

/// Sends a request to the app again. Nothing is reported from here: the request
/// goes through the gateway like any other, so it shows up in the feed.
pub(crate) async fn replay(replay: Replay) {
    let _ = tokio::time::timeout(Duration::from_secs(30), send(&replay)).await;
}

async fn send(replay: &Replay) -> io::Result<()> {
    // A local gateway is plain HTTP on a host and port.
    let authority = replay
        .base
        .strip_prefix("http://")
        .ok_or_else(|| io::Error::other("only http gateways can be replayed to"))?;
    let mut stream = TcpStream::connect(authority).await?;
    stream.write_all(&request_bytes(replay, authority)).await?;
    // Read the response to its end so the app sees a client that waited.
    let mut sink = Vec::new();
    stream.read_to_end(&mut sink).await?;
    Ok(())
}

/// The request as HTTP/1.1 on the wire.
fn request_bytes(replay: &Replay, authority: &str) -> Vec<u8> {
    let body = replay.body.as_deref().unwrap_or_default();
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n",
        replay.method, replay.path
    );
    for (name, value) in &replay.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if replay.body.is_some() {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads_to_a_multiple_of_four() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"curl -X POST"), "Y3VybCAtWCBQT1NU");
    }

    #[test]
    fn editors_are_told_the_line_the_way_they_expect() {
        let args = |editor: &str| editor_command(editor, "a/b.go", 41).unwrap();
        assert_eq!(
            args("vim"),
            ("vim".into(), vec!["+41".into(), "a/b.go".into()])
        );
        assert_eq!(
            args("code --wait"),
            (
                "code".into(),
                vec!["--wait".into(), "--goto".into(), "a/b.go:41".into()]
            )
        );
        assert_eq!(
            args("/usr/local/bin/zed"),
            ("/usr/local/bin/zed".into(), vec!["a/b.go:41".into()])
        );
        assert_eq!(editor_command("  ", "a", 1), None);
    }

    #[test]
    fn a_replayed_request_carries_its_headers_and_body() {
        let replay = Replay {
            base: "http://localhost:4000".into(),
            method: "POST".into(),
            path: "/orders".into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: Some(r#"{"items":3}"#.into()),
        };
        assert_eq!(
            String::from_utf8(request_bytes(&replay, "localhost:4000")).unwrap(),
            "POST /orders HTTP/1.1\r\nHost: localhost:4000\r\nConnection: close\r\n\
             content-type: application/json\r\nContent-Length: 11\r\n\r\n{\"items\":3}"
        );
    }

    #[tokio::test]
    async fn replay_sends_the_request_to_the_gateway() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        replay(Replay {
            base: format!("http://{addr}"),
            method: "GET".into(),
            path: "/users/me".into(),
            headers: vec![],
            body: None,
        })
        .await;
        let seen = server.await.unwrap();
        assert!(seen.starts_with("GET /users/me HTTP/1.1\r\n"), "{seen}");
    }
}
