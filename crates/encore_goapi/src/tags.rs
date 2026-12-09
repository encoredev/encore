//! Struct tags, read as `reflect.StructTag` reads them, and the naming rules
//! that depend on them.

/// The value of `key` in a struct tag, as `reflect.StructTag.Lookup` finds
/// it: `None` when the key is absent, or its value isn't a valid Go string.
pub fn lookup(tag: &str, key: &str) -> Option<String> {
    let mut rest = tag;
    loop {
        rest = rest.trim_start_matches(' ');
        if rest.is_empty() {
            return None;
        }
        // The key: everything up to a colon, with no spaces, quotes or
        // control characters in it.
        let name_end = rest
            .find(|c: char| c <= ' ' || c == ':' || c == '"' || c == '\x7f')
            .unwrap_or(rest.len());
        if name_end == 0 || !rest[name_end..].starts_with(":\"") {
            return None;
        }
        let name = &rest[..name_end];
        rest = &rest[name_end + 1..];
        // The quoted value, with backslash escapes.
        let bytes = rest.as_bytes();
        let mut i = 1;
        while i < bytes.len() && bytes[i] != b'"' {
            if bytes[i] == b'\\' {
                i += 1;
            }
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let quoted = &rest[..=i];
        rest = &rest[i + 1..];
        if name == key {
            // A value that isn't a valid Go string is no value.
            return encore_goparser::strconv::unquote(quoted);
        }
    }
}

/// A field's `encore` tag: comma-separated options, any of which may come
/// first, as v1 read them. Other options are ignored, as in v1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncoreTag {
    /// `sensitive`: its value is redacted in recorded traffic.
    pub sensitive: bool,
    /// `httpstatus`: a response field that is the status code.
    pub httpstatus: bool,
}

impl EncoreTag {
    pub fn parse(tag: Option<&str>) -> EncoreTag {
        let mut out = EncoreTag::default();
        let Some(value) = tag.and_then(|tag| lookup(tag, "encore")) else {
            return out;
        };
        for opt in value.split(',') {
            match opt {
                "sensitive" => out.sensitive = true,
                "httpstatus" => out.httpstatus = true,
                _ => {}
            }
        }
        out
    }
}

/// Whether a field is marked sensitive: `encore:"sensitive"`.
pub fn sensitive(tag: Option<&str>) -> bool {
    EncoreTag::parse(tag).sensitive
}

/// A field's `json` tag, read as `encoding/json/v2` reads it
/// (`parseFieldOptions`): an optional name, then comma-separated options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JsonTag {
    /// Whether the field has a `json` tag at all.
    pub present: bool,
    /// The name the tag gives, if it gives one.
    pub name: Option<String>,
    pub omit_empty: bool,
    pub omit_zero: bool,
    /// `string`: a number travels inside a JSON string.
    pub string: bool,
    /// `embed`: the field's members are promoted into its parent.
    pub embed: bool,
    /// `case:ignore` or `case:strict`: how names match when decoding.
    pub case: Option<String>,
    /// `format:…`, which `encoding/json/v2` does not support (go.dev/issue/79071).
    pub format: Option<String>,
    /// The whole tag is `-`, which drops the field (`-,` names it `-`).
    skip: bool,
    /// What `encoding/json/v2` refuses in the tag, as messages.
    pub problems: Vec<String>,
}

impl JsonTag {
    pub fn parse(tag: Option<&str>) -> JsonTag {
        let Some(mut value) = tag.and_then(|t| lookup(t, "json")) else {
            return JsonTag::default();
        };
        let mut out = JsonTag {
            present: true,
            ..JsonTag::default()
        };
        if value == "-" {
            out.skip = true;
            return out;
        }
        // The name: everything up to the first comma. A comma, backslash or
        // quote in it is a malformed tag.
        if !value.is_empty() && !value.starts_with(',') {
            let end = value.find(',').unwrap_or(value.len());
            let name = &value[..end];
            if name.contains(['\\', '\'', '"', '`']) {
                out.problems.push(format!(
                    "the json tag's name {name:?} holds a quote or backslash, which \
                     encoding/json/v2 does not accept"
                ));
            } else {
                out.name = Some(name.to_string());
            }
            value = value[end..].to_string();
        }
        let mut seen: Vec<String> = Vec::new();
        let mut rest = value.as_str();
        while !rest.is_empty() {
            // Each option follows a comma.
            let Some(after) = rest.strip_prefix(',') else {
                out.problems
                    .push(format!("the json tag has {rest:?} where a comma should be"));
                break;
            };
            if after.is_empty() {
                out.problems
                    .push("the json tag ends with a comma, which encoding/json/v2 refuses".into());
                break;
            }
            let ident_len = after
                .char_indices()
                .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
                .map(|(i, _)| i)
                .unwrap_or(after.len());
            if ident_len == 0 || after.starts_with(|c: char| c.is_ascii_digit()) {
                let bad = after.split(',').next().unwrap_or_default();
                out.problems.push(format!(
                    "the json tag's option {bad:?} is not an identifier"
                ));
                break;
            }
            let opt = &after[..ident_len];
            rest = &after[ident_len..];
            match opt {
                "omitempty" => out.omit_empty = true,
                "omitzero" => out.omit_zero = true,
                "string" => out.string = true,
                "embed" => out.embed = true,
                "case" | "format" => {
                    let Some(v) = rest.strip_prefix(':') else {
                        out.problems
                            .push(format!("the json tag's {opt:?} option has no value"));
                        rest = rest.find(',').map(|i| &rest[i..]).unwrap_or("");
                        continue;
                    };
                    // A value is an identifier, or for format a quoted string
                    // (up to the next comma, as far as this reads it).
                    let end = v.find(',').unwrap_or(v.len());
                    let val = &v[..end];
                    rest = &v[end..];
                    if opt == "case" {
                        match val {
                            "ignore" | "strict" => {
                                if out.case.as_deref().is_some_and(|c| c != val) {
                                    out.problems.push(
                                        "the json tag has both case:ignore and case:strict".into(),
                                    );
                                }
                                out.case = Some(val.to_string())
                            }
                            _ => out
                                .problems
                                .push(format!("the json tag's case:{val} is not ignore or strict")),
                        }
                    } else {
                        out.format = Some(val.to_string());
                        out.problems.push(format!(
                            "encoding/json/v2 does not support the json tag's format:{val} \
                             option (go.dev/issue/79071): encode the value in a type of your \
                             own with MarshalJSON and UnmarshalJSON methods"
                        ));
                    }
                }
                other => {
                    // An option resembling a known one is a mistake.
                    let norm = other.to_lowercase().replace('_', "");
                    if ["case", "embed", "omitzero", "omitempty", "string", "format"]
                        .contains(&norm.as_str())
                    {
                        out.problems.push(format!(
                            "the json tag's option {other:?} should be written {norm:?}"
                        ));
                    }
                    // Any other option is ignored.
                }
            }
            if seen.iter().any(|s| s == opt) {
                out.problems
                    .push(format!("the json tag has the option {opt:?} twice"));
            }
            seen.push(opt.to_string());
        }
        out
    }

    /// Whether the tag drops the field: `json:"-"`.
    pub fn skips(&self) -> bool {
        self.skip
    }

    /// Whether the tag says anything but `embed`, which an embedded field
    /// may not.
    pub fn has_options_besides_embed(&self) -> bool {
        self.name.is_some()
            || self.omit_empty
            || self.omit_zero
            || self.string
            || self.case.is_some()
            || self.format.is_some()
    }
}

/// The name a location tag gives: its value up to the first comma.
pub fn location_name(tag: Option<&str>, key: &str) -> Option<String> {
    let value = lookup(tag?, key)?;
    Some(value.split(',').next().unwrap_or_default().to_string())
}

/// A Go identifier in snake_case, acronyms kept together: `UserID` is
/// `user_id`, `HTTPServer` is `http_server`. The name an untagged field takes
/// in a query string.
pub fn snake_case(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        if c.is_uppercase() {
            let prev_lower =
                i > 0 && (chars[i - 1].is_lowercase() || chars[i - 1].is_ascii_digit());
            let prev_upper = i > 0 && chars[i - 1].is_uppercase();
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev_lower || (prev_upper && next_lower) {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_keys_like_reflect() {
        let tag = r#"json:"name,omitempty" query:"q" header:"X-Thing""#;
        assert_eq!(lookup(tag, "json").as_deref(), Some("name,omitempty"));
        assert_eq!(lookup(tag, "query").as_deref(), Some("q"));
        assert_eq!(lookup(tag, "header").as_deref(), Some("X-Thing"));
        assert_eq!(lookup(tag, "path"), None);
        assert_eq!(lookup(r#"json:"a\"b""#, "json").as_deref(), Some("a\"b"));
        assert_eq!(lookup(r#"json:"a\x2db""#, "json").as_deref(), Some("a-b"));
        assert_eq!(lookup(r#"json:"a\055b""#, "json").as_deref(), Some("a-b"));
        assert_eq!(lookup(r#"json:"a\db""#, "json"), None);
        assert_eq!(lookup("malformed", "json"), None);
    }

    #[test]
    fn parses_json_tags_as_v2_does() {
        let t = JsonTag::parse(Some(r#"json:"id,omitempty""#));
        assert_eq!(t.name.as_deref(), Some("id"));
        assert!(t.omit_empty && t.problems.is_empty());
        assert!(JsonTag::parse(Some(r#"json:"-""#)).skips());
        let dash = JsonTag::parse(Some(r#"json:"-,""#));
        assert!(!dash.skips());
        assert_eq!(dash.name.as_deref(), Some("-"));
        // `-,` ends with a comma: v2 refuses it, as a trailing comma.
        assert!(!dash.problems.is_empty());
        assert!(!JsonTag::parse(None).present);

        let t = JsonTag::parse(Some(r#"json:",omitzero,string,case:ignore""#));
        assert_eq!(t.name, None);
        assert!(t.omit_zero && t.string);
        assert_eq!(t.case.as_deref(), Some("ignore"));
        assert!(t.problems.is_empty(), "{:?}", t.problems);
        assert!(JsonTag::parse(Some(r#"json:",embed""#)).embed);

        // What v2 refuses.
        for bad in [
            r#"json:"a,omitEmpty""#,
            r#"json:"a,omit_zero""#,
            r#"json:"a,""#,
            r#"json:"a,omitempty,omitempty""#,
            r#"json:"a,case:loud""#,
            r#"json:"a,case""#,
            r#"json:"a,format:RFC3339""#,
            r#"json:"'quoted'""#,
            r#"json:"a, omitempty""#,
        ] {
            assert!(
                !JsonTag::parse(Some(bad)).problems.is_empty(),
                "{bad} should be refused"
            );
        }
        // Options v2 does not know are ignored.
        assert!(
            JsonTag::parse(Some(r#"json:"a,inline""#))
                .problems
                .is_empty()
        );
    }

    #[test]
    fn reads_encore_tag_options_in_any_order() {
        let t = EncoreTag::parse(Some(r#"json:"a" encore:"httpstatus,sensitive""#));
        assert!(t.sensitive && t.httpstatus);
        // v1's optional, which omitzero says in encoding/json/v2, is ignored
        // beside the options that remain.
        let t = EncoreTag::parse(Some(r#"encore:"optional,sensitive""#));
        assert!(t.sensitive && !t.httpstatus);
        assert!(EncoreTag::parse(Some(r#"encore:"httpstatus""#)).httpstatus);
        assert!(sensitive(Some(r#"encore:"sensitive""#)));
        // Options v1 did not know are ignored, as v1 ignored them.
        assert_eq!(
            EncoreTag::parse(Some(r#"encore:"other""#)),
            EncoreTag::default()
        );
        assert_eq!(EncoreTag::parse(None), EncoreTag::default());
    }

    #[test]
    fn snake_cases_like_v1() {
        assert_eq!(snake_case("PageSize"), "page_size");
        assert_eq!(snake_case("UserID"), "user_id");
        assert_eq!(snake_case("HTTPServer"), "http_server");
        assert_eq!(snake_case("ID"), "id");
        assert_eq!(snake_case("Page2Size"), "page2_size");
        assert_eq!(snake_case("lower"), "lower");
    }
}
