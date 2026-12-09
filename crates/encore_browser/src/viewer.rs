//! A recording as one HTML file: the pages played back, beside the timeline
//! of what the test did and what the app did for it.
//!
//! The file holds everything it needs — the replayer, the events, the
//! timeline — so that it opens from a disk or a CI run's artifacts with
//! nothing else running. Picking a row of the timeline moves the playback
//! to when it happened.

use std::time::SystemTime;

use base64::Engine as _;
use serde::Serialize;

use crate::Recording;
use crate::timeline::hex_id;

/// What the recording is of.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Meta {
    /// The test's name, as its runner names it.
    pub name: String,
    pub suite: String,
    pub test_id: String,
    /// `passed`, `failed`, `skipped`, or empty when the runner did not say.
    pub outcome: String,
}

/// One row of the timeline: a span of the browser's, or of the app's.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Row {
    /// The span's id, as 16 hex digits.
    pub id: String,
    /// Its parent's, or empty.
    pub parent: String,
    /// `step`, `action`, `request`, `problem` for the browser's; for the
    /// app's, what the span is of, such as `server` or `query`.
    pub kind: String,
    /// Who did it: `browser`, or a service's name.
    pub service: String,
    pub name: String,
    /// When it began and ended, in milliseconds since the Unix epoch.
    pub start_ms: f64,
    pub end_ms: f64,
    /// Why it failed, or empty.
    pub error: String,
    pub attributes: Vec<(String, String)>,
}

fn millis(time: SystemTime) -> f64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_secs_f64() * 1000.0)
        .unwrap_or_default()
}

/// The service the browser's own spans are recorded as.
pub const SERVICE: &str = "browser";

impl Recording {
    /// The browser's spans as rows of the timeline.
    pub fn rows(&self) -> Vec<Row> {
        self.spans
            .iter()
            .map(|span| Row {
                id: hex_id(&span.id),
                parent: span.parent.as_ref().map(hex_id).unwrap_or_default(),
                kind: span.kind.as_str().to_string(),
                service: SERVICE.to_string(),
                name: span.name.clone(),
                start_ms: millis(span.start),
                end_ms: millis(span.end),
                error: span.error.clone().unwrap_or_default(),
                attributes: span.attributes.clone(),
            })
            .collect()
    }

    /// The recording as an HTML file, with `rows` as its timeline: the
    /// browser's own ([`rows`](Self::rows)) and whatever of the app's the
    /// caller has for the test.
    pub fn html(&self, meta: &Meta, rows: &[Row]) -> String {
        let data = self.data(meta, rows);
        let title = if meta.name.is_empty() {
            "Recording".to_string()
        } else {
            format!("{} · recording", meta.name)
        };
        template()
            .replace(TITLE, &escape_html(&title))
            .replace(DATA, &json_in_script(&data))
    }

    /// What [`html`](Self::html) plays back, as a JSON object: `meta`,
    /// `rows`, `truncated`, `screenshots` (each `url` and `png`, base64),
    /// and `pages` (each `url` and its rrweb `events`), but those never
    /// taken anywhere.
    pub fn data(&self, meta: &Meta, rows: &[Row]) -> String {
        let mut data = String::from("{\"meta\":");
        data.push_str(&json(meta));
        data.push_str(",\"rows\":");
        data.push_str(&json(&rows));
        data.push_str(",\"truncated\":");
        data.push_str(if self.truncated { "true" } else { "false" });
        data.push_str(",\"screenshots\":[");
        for (i, (url, png)) in self.screenshots.iter().enumerate() {
            if i > 0 {
                data.push(',');
            }
            data.push_str("{\"url\":");
            data.push_str(&json(url));
            data.push_str(",\"png\":\"");
            data.push_str(&base64::engine::general_purpose::STANDARD.encode(png));
            data.push_str("\"}");
        }
        data.push_str("],\"pages\":[");
        // The events are JSON already, as the page wrote them.
        let mut first = true;
        for page in &self.pages {
            // A page that was never taken anywhere: the one a browser
            // starts with, which a tool leaves as it is.
            let blank = matches!(page.url.as_str(), "" | "about:blank") && page.events.len() <= 4;
            if page.events.len() < 2 || blank {
                continue;
            }
            if !first {
                data.push(',');
            }
            first = false;
            data.push_str("{\"url\":");
            data.push_str(&json(&page.url));
            data.push_str(",\"events\":[");
            data.push_str(&page.events.join(","));
            data.push_str("]}");
        }
        data.push_str("]}");
        data
    }
}

/// Where [`template`] takes the page's title, HTML-escaped.
pub const TITLE: &str = "{{title}}";
/// Where [`template`] takes the recording's data: [`Recording::data`], with
/// each `<` written `\u003c`, as it is in a script.
pub const DATA: &str = "/*{{data}}*/null";

/// The page [`Recording::html`] writes, with the replayer in it but its
/// title and data still to be put in, at [`TITLE`] and [`DATA`]: for what
/// plays a recording back from data it has otherwise than in a file.
pub fn template() -> String {
    include_str!("viewer.html")
        .replace(
            "/*{{replay_css}}*/",
            include_str!("../vendor/rrweb-replay.min.css"),
        )
        .replace(
            "/*{{replay_js}}*/",
            &in_script(include_str!("../vendor/rrweb-replay.min.js")),
        )
}

fn json<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

/// `source`, a script of Encore's own, as it can stand inside a `<script>`
/// element: nothing in it reads as the element's end, however the tag is
/// cased. `\/` is `/` in a string and in a regular expression, the two
/// places the sequences can be.
fn in_script(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(at) = rest.find('<') {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let ends_script = from
            .get(1..8)
            .is_some_and(|tag| tag.eq_ignore_ascii_case("/script"));
        if ends_script {
            out.push_str("<\\/");
            rest = &from[2..];
        } else if let Some(after) = from.strip_prefix("<!--") {
            out.push_str("<\\!--");
            rest = after;
        } else {
            out.push('<');
            rest = &from[1..];
        }
    }
    out.push_str(rest);
    out
}

/// `json` as it can stand inside a `<script>` element. It holds what a
/// recorded page wrote, which is not Encore's to trust: every `<` is
/// written as its escape, which in JSON is the same character and in HTML
/// begins no tag and no comment, whatever follows it.
fn json_in_script(json: &str) -> String {
    json.replace('<', "\\u003c")
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Page;

    #[test]
    fn nothing_recorded_ends_the_script_it_is_in() {
        let recording = Recording {
            pages: vec![Page {
                url: "http://localhost/".into(),
                events: vec![
                    r#"{"type":4,"data":{"href":"</script><b>"},"timestamp":1}"#.into(),
                    r#"{"type":2,"data":{},"timestamp":2}"#.into(),
                ],
            }],
            ..Default::default()
        };
        let meta = Meta {
            name: "a <test>".into(),
            ..Default::default()
        };
        let html = recording.html(&meta, &recording.rows());
        assert!(html.contains("<title>a &lt;test&gt; · recording</title>"));
        assert!(html.contains(r#"\u003c/script>\u003cb>"#));
        assert!(!html.contains("{{title}}") && !html.contains("{{data}}"));
        // The page's own script elements, and no more.
        assert_eq!(
            html.matches("</script>").count(),
            include_str!("viewer.html").matches("</script>").count()
        );
    }

    /// HTML ends a script at `</script` however it is cased, and a page
    /// writes what it likes into its own recording.
    #[test]
    fn a_recorded_page_cannot_end_the_script_however_it_cases_the_tag() {
        let recording = Recording {
            pages: vec![Page {
                url: "http://localhost/</ScRiPt><script>alert(1)</script>".into(),
                events: vec![
                    r#"{"type":4,"data":{"href":"</sCRIPT ><img src=x onerror=alert(1)><!--"},"timestamp":1}"#.into(),
                    r#"{"type":2,"data":{},"timestamp":2}"#.into(),
                ],
            }],
            ..Default::default()
        };
        let meta = Meta {
            name: "</SCRIPT><script>alert(2)</script>".into(),
            ..Default::default()
        };
        let html = recording.html(&meta, &recording.rows());
        // The page's own script elements, and no more, in any case.
        let lower = html.to_ascii_lowercase();
        let own = include_str!("viewer.html").matches("</script>").count();
        assert_eq!(lower.matches("</script").count(), own);
        assert_eq!(lower.matches("<script").count(), own);
        assert!(!html.contains("<img src=x"));
        // And the data reads back as it was written.
        assert!(html.contains(r#"\u003c/sCRIPT >\u003cimg src=x onerror=alert(1)>\u003c!--"#));
    }

    #[test]
    fn a_script_of_encore_s_own_keeps_its_meaning() {
        assert_eq!(in_script("a</script>b"), "a<\\/script>b");
        assert_eq!(in_script("a</ScRiPt>b"), "a<\\/ScRiPt>b");
        assert_eq!(in_script("x<!--y"), "x<\\!--y");
        assert_eq!(in_script("a<b && c</d"), "a<b && c</d");
        assert_eq!(in_script("ends <"), "ends <");
    }

    #[test]
    fn a_page_that_recorded_nothing_is_left_out() {
        let recording = Recording {
            pages: vec![Page {
                url: "about:blank".into(),
                events: vec![],
            }],
            ..Default::default()
        };
        let html = recording.html(&Meta::default(), &[]);
        assert!(html.contains("\"pages\":[]"));
    }
}
