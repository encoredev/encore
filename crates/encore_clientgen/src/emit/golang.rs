//! Go emission conventions shared by the three spec backends: file header,
//! the package's service and client, type-name composition, and gofmt-style
//! column alignment.

use super::{CodeWriter, go_ident, pascal};
use crate::Context;

/// A Go package name: the letters and digits of `raw`, lowercased, as a Go
/// package's should be; prefixed with `client` when that leaves nothing, a
/// name starting with a digit, or a keyword (`go` + `to`).
pub(crate) fn package_name(raw: &str) -> String {
    let p: String = raw
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    if p.is_empty() || p.starts_with(|c: char| c.is_ascii_digit()) || go_ident(&p) != p {
        format!("client{p}")
    } else {
        p
    }
}

/// A Go type-level identifier for a spec name: Pascal-cased first, with
/// Go's initialisms in capitals (`UserID`, `HTTPStatus`), then
/// keyword-escaped (the reverse order would let the case conversion undo the
/// escape).
pub(crate) fn type_ident(name: &str) -> String {
    go_ident(&initialisms(&pascal(name)))
}

/// The initialisms Go names spell in capitals, as golint and staticcheck
/// list them.
const INITIALISMS: &[&str] = &[
    "ACL", "API", "ASCII", "CPU", "CSS", "DNS", "EOF", "GUID", "HTML", "HTTP", "HTTPS", "ID", "IP",
    "JSON", "QPS", "RAM", "RPC", "SLA", "SMTP", "SQL", "SSH", "TCP", "TLS", "TTL", "UDP", "UI",
    "UID", "UUID", "URI", "URL", "UTF8", "VM", "XML", "XMPP", "XSRF", "XSS",
];

/// A PascalCase name with each of its words that is an initialism in
/// capitals: `XRequestId` is `XRequestID`.
fn initialisms(pascal: &str) -> String {
    // Words start at an upper-case letter that follows a lower-case letter
    // or a digit, or that starts a capitalized word after capitals.
    let chars: Vec<char> = pascal.chars().collect();
    let mut words: Vec<String> = Vec::new();
    for (i, &c) in chars.iter().enumerate() {
        let starts = i == 0
            || (c.is_uppercase()
                && (!chars[i - 1].is_uppercase()
                    || chars.get(i + 1).is_some_and(|n| n.is_lowercase())));
        if starts {
            words.push(String::new());
        }
        words.last_mut().expect("a word started").push(c);
    }
    words
        .into_iter()
        .map(|word| {
            let upper = word.to_uppercase();
            if INITIALISMS.contains(&upper.as_str()) {
                upper
            } else {
                word
            }
        })
        .collect()
}

/// The Infra SDK's package the generated clients send their calls through.
pub(crate) const CLIENTRT: &str = "sdk.encore.dev/v2/appruntime/clientrt";

/// The Infra SDK's package of the generated clients' errors, options and
/// settings.
pub(crate) const CLIENTS: &str = "sdk.encore.dev/v2/clients";

/// The Infra SDK's package of the streams the generated clients connect to.
pub(crate) const STREAMCLIENT: &str = "sdk.encore.dev/v2/clients/streamclient";

/// The names every client package declares besides its API's.
pub(crate) const RESERVED: &[&str] = &["Client", "service", "defaultClient"];

/// How an OpenAPI or GraphQL client package is called, for its doc.
pub(crate) const FUNCTIONS_DOC: &str = "\
Each operation is a function of the package, taking ctx, its input
and options for the call (sdk.encore.dev/v2/clients). A [Client] holds
settings for every call made with it.";

/// Writes the standard file header: the DO-NOT-EDIT line, a godoc-idiomatic
/// `// Package <name> calls the <service> service's <kind> API.` line
/// followed by `doc` (blank doc lines become `//`), and the `package` clause.
/// Callers write a blank line and their imports after it.
pub(crate) fn write_file_header(w: &mut CodeWriter, cx: &Context<'_>, kind: &str, doc: &str) {
    w.line(format!("// {}", cx.header));
    w.blank();
    w.line(format!(
        "// Package {} calls the {} service's {}API.",
        cx.package_name,
        cx.service_name,
        // The API Framework's has no kind to name.
        match kind {
            "" => String::new(),
            kind => format!("{kind} "),
        }
    ));
    w.line("//");
    for line in doc.trim().lines() {
        let line = line.trim_end();
        if line.is_empty() {
            w.line("//");
        } else {
            w.line(format!("// {line}"));
        }
    }
    w.line(format!("package {}", cx.package_name));
}

/// Writes the package's service, its `Client` and the default client the
/// package's functions call with. Needs the [`CLIENTRT`] and [`CLIENTS`]
/// imports.
pub(crate) fn write_client_shell(w: &mut CodeWriter, cx: &Context<'_>) {
    w.line(format!(
        "// service is the {} service, looked up on the first call.",
        cx.service_name
    ));
    w.line(format!(
        "var service = clientrt.Service({:?})",
        cx.service_name
    ));
    w.blank();
    w.line(format!(
        "// Client calls the {} service with settings of its own, as",
        cx.service_name
    ));
    w.line("// [clients.ClientSettings] describes them. The zero value has the");
    w.line("// defaults.");
    w.line("type Client clients.ClientSettings");
    w.blank();
    w.line("// defaultClient makes the calls of the package's functions.");
    w.line("var defaultClient Client");
    w.blank();
    w.line("// settings are the client's settings, as the SDK takes them.");
    w.open("func (c *Client) settings() *clients.ClientSettings {");
    w.line("return (*clients.ClientSettings)(c)");
    w.close("}");
    w.blank();
}

/// Writes the import block: the standard library's packages, then the
/// others, as goimports groups them, and a blank line after it.
pub(crate) fn write_imports(w: &mut CodeWriter, imports: &std::collections::BTreeSet<&str>) {
    let (std, other): (Vec<&str>, Vec<&str>) = imports
        .iter()
        .copied()
        .partition(|i| !i.split('/').next().unwrap_or_default().contains('.'));
    w.open("import (");
    for imp in &std {
        w.line(format!("{imp:?}"));
    }
    if !std.is_empty() && !other.is_empty() {
        w.blank();
    }
    for imp in &other {
        w.line(format!("{imp:?}"));
    }
    w.close(")");
    w.blank();
}

/// The file `w` holds, ending in a single newline, as gofmt leaves it.
pub(crate) fn finish(w: CodeWriter) -> String {
    let mut contents = w.finish();
    while contents.ends_with("\n\n") {
        contents.pop();
    }
    contents
}

/// The expression of a Go type's zero value, for a return: `nil` for a
/// pointer, slice, map or interface, else `*new(T)`.
pub(crate) fn zero_value(ty: &str) -> String {
    if ty.starts_with('*')
        || ty.starts_with("[]")
        || ty.starts_with("map[")
        || ty == "any"
        || ty == "jsontext.Value"
    {
        "nil".to_string()
    } else {
        format!("*new({ty})")
    }
}

/// A block of lines whose cells are column-aligned the way gofmt's
/// tabwriter does it: maximal runs of consecutive cell rows form a group
/// (comment rows separate groups), each non-trailing cell is padded with
/// spaces to its column's group-wide width, and a row's last cell is never
/// padded.
pub(crate) struct Aligned {
    rows: Vec<Row>,
}

enum Row {
    /// A verbatim line (comments), separating alignment groups.
    Line(String),
    Cells(Vec<String>),
}

impl Aligned {
    pub fn new() -> Self {
        Aligned { rows: Vec::new() }
    }

    pub fn line(&mut self, s: impl Into<String>) {
        self.rows.push(Row::Line(s.into()));
    }

    pub fn cells<const N: usize>(&mut self, cells: [String; N]) {
        self.rows.push(Row::Cells(cells.into()));
    }

    pub fn emit(self, w: &mut CodeWriter) {
        let mut group: Vec<&Vec<String>> = Vec::new();
        let flush = |group: &mut Vec<&Vec<String>>, w: &mut CodeWriter| {
            let columns = group.iter().map(|r| r.len()).max().unwrap_or(0);
            let mut widths = vec![0usize; columns];
            for row in group.iter() {
                for (i, cell) in row.iter().enumerate() {
                    // Trailing cells don't take part in alignment.
                    if i + 1 < row.len() {
                        widths[i] = widths[i].max(cell.len());
                    }
                }
            }
            for row in group.drain(..) {
                let mut line = String::new();
                for (i, cell) in row.iter().enumerate() {
                    line.push_str(cell);
                    if i + 1 < row.len() {
                        for _ in cell.len()..widths[i] + 1 {
                            line.push(' ');
                        }
                    }
                }
                w.line(line);
            }
        };
        for row in &self.rows {
            match row {
                Row::Line(s) => {
                    flush(&mut group, w);
                    w.line(s.as_str());
                }
                Row::Cells(cells) => group.push(cells),
            }
        }
        flush(&mut group, w);
    }
}

/// Adds `doc` to an aligned block as `// ` comment rows (which also start a
/// new alignment group, matching gofmt).
pub(crate) fn comment_lines(block: &mut Aligned, doc: &str) {
    for line in doc.trim().lines() {
        let line = line.trim_end();
        if line.is_empty() {
            block.line("//");
        } else {
            block.line(format!("// {line}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names_are_lowercase_letters_and_digits() {
        assert_eq!(package_name("catalogopenapi"), "catalogopenapi");
        assert_eq!(package_name("my-svc_Store"), "mysvcstore");
        assert_eq!(package_name("2fa"), "client2fa");
        assert_eq!(package_name("goto"), "clientgoto");
    }

    #[test]
    fn names_spell_initialisms_in_capitals() {
        for (name, want) in [
            ("id", "ID"),
            ("userId", "UserID"),
            ("X-Request-ID", "XRequestID"),
            ("httpStatus", "HTTPStatus"),
            ("avatarSha", "AvatarSha"),
            ("identity", "Identity"),
            ("urls", "Urls"),
            ("type", "Type"),
        ] {
            assert_eq!(type_ident(name), want, "{name}");
        }
    }

    #[test]
    fn aligned_pads_non_trailing_cells_per_group() {
        let mut w = CodeWriter::new("\t");
        let mut block = Aligned::new();
        block.cells(["ID".into(), "string".into(), "`json:\"id\"`".into()]);
        block.cells([
            "DisplayName".into(),
            "*string".into(),
            "`json:\"n\"`".into(),
        ]);
        block.line("// comment starts a new group");
        block.cells(["X".into(), "int".into()]);
        block.emit(&mut w);
        assert_eq!(
            w.finish(),
            "ID          string  `json:\"id\"`\n\
             DisplayName *string `json:\"n\"`\n\
             // comment starts a new group\n\
             X int\n"
        );
    }

    #[test]
    fn type_ident_escapes_after_casing() {
        assert_eq!(type_ident("user_profile"), "UserProfile");
        assert_eq!(type_ident("move"), "Move");
    }
}
