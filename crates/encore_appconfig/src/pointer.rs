//! JSON pointers (RFC 6901): how a validation error says where it is, and how
//! a file's positions are looked up.

/// Appends one reference token to `pointer`, escaped.
pub fn push(pointer: &str, token: &str) -> String {
    let mut out = String::with_capacity(pointer.len() + token.len() + 1);
    out.push_str(pointer);
    out.push('/');
    for c in token.chars() {
        match c {
            '~' => out.push_str("~0"),
            '/' => out.push_str("~1"),
            c => out.push(c),
        }
    }
    out
}

/// Appends an array index to `pointer`.
pub fn push_index(pointer: &str, index: usize) -> String {
    format!("{pointer}/{index}")
}

/// The unescaped reference tokens of `pointer`. The empty pointer has none.
pub fn tokens(pointer: &str) -> Vec<String> {
    if pointer.is_empty() {
        return Vec::new();
    }
    pointer
        .strip_prefix('/')
        .unwrap_or(pointer)
        .split('/')
        .map(|t| t.replace("~1", "/").replace("~0", "~"))
        .collect()
}

/// `pointer` without its last token, if it has one.
pub fn parent(pointer: &str) -> Option<&str> {
    pointer.rfind('/').map(|i| &pointer[..i])
}

/// How a pointer reads in a message: `max_items`, `promo.code`, `items[2].sku`.
/// The empty pointer is the whole value.
pub fn display(pointer: &str) -> String {
    let mut out = String::new();
    for token in tokens(pointer) {
        if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
            out.push_str(&format!("[{token}]"));
        } else {
            if !out.is_empty() {
                out.push('.');
            }
            out.push_str(&token);
        }
    }
    if out.is_empty() {
        "the value".to_string()
    } else {
        format!("`{out}`")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_round_trip_through_escaping() {
        let p = push(&push("", "a/b"), "c~d");
        assert_eq!(p, "/a~1b/c~0d");
        assert_eq!(tokens(&p), vec!["a/b", "c~d"]);
        assert!(tokens("").is_empty());
    }

    #[test]
    fn display_reads_like_a_path() {
        let p = push_index(&push(&push("", "items"), "2"), 0);
        assert_eq!(display(&push("", "max_items")), "`max_items`");
        assert_eq!(display(&push(&push("", "promo"), "code")), "`promo.code`");
        assert_eq!(display(&p), "`items[2][0]`");
        assert_eq!(display(""), "the value");
    }
}
