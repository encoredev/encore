//! Name substitution shared by service templates.

/// Fills a template's two placeholders.
///
/// `{{name}}` is the service's name as the user typed it, a DNS label
/// (`user-events`). `{{ident}}` is that name as an identifier
/// ([`identifier`]), for the places that are stricter than that: a database's
/// name, an API entry's, a Python module's (`user_events`).
pub(crate) fn substitute(text: &str, name: &str, ident: &str) -> String {
    text.replace("{{name}}", name).replace("{{ident}}", ident)
}

/// A valid service name derived from `name`: `My_App` and `MyApp` become
/// `my-app`.
///
/// The name is respelled as the parser suggests ([`normalize_name`]); a leading
/// digit then gets a prefix, because neither a service name, a Rust crate nor a
/// Go module path segment may start with one, a name with nothing left
/// (`---`) becomes `app`, and a [reserved] one (`all`, `shared`) gets `-app`.
///
/// [reserved]: encore_parser::service::is_reserved_component_name
///
/// [`normalize_name`]: encore_parser::service::normalize_name
pub(crate) fn service_name(name: &str) -> String {
    use encore_parser::service::{MAX_NAME_LEN, normalize_name};

    let mut out = normalize_name(name);
    if out.is_empty() {
        out.push_str("app");
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'a');
    }
    // ASCII only, so any byte is a char boundary.
    out.truncate(MAX_NAME_LEN);
    out.truncate(out.trim_end_matches('-').len());
    if encore_parser::service::is_reserved_component_name(&out) {
        out.push_str("-app");
    }
    out
}

/// The [service name](service_name) derived from `name` as an identifier, a
/// lowercase `[a-z0-9_]` one: `My-App` and `MyApp` become `my_app`.
pub(crate) fn identifier(name: &str) -> String {
    encore_parser::service::identifier(&service_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_name_is_always_usable_as_one() {
        assert_eq!(service_name("shop"), "shop");
        assert_eq!(service_name("My-Shop"), "my-shop");
        assert_eq!(service_name("app.v2"), "app-v2");
        assert_eq!(service_name("My_App"), "my-app");
        assert_eq!(service_name("MyApp"), "my-app");
        assert_eq!(service_name("_my--app_"), "my-app");
        assert_eq!(service_name("ünicode"), "nicode");
        assert_eq!(service_name("---"), "app");
        assert_eq!(service_name("All"), "all-app");
        assert_eq!(service_name("shared"), "shared-app");
        // Neither a service, a crate nor a Go module path segment may start
        // with a digit.
        assert_eq!(service_name("2fast"), "a2fast");
        assert_eq!(service_name("9lives"), "a9lives");
        // Cut to a service name's length without leaving a trailing `-`.
        let long = format!("{}_b", "a".repeat(62));
        assert_eq!(service_name(&long), "a".repeat(62));
    }

    #[test]
    fn an_identifier_is_the_service_name_with_underscores() {
        assert_eq!(identifier("shop"), "shop");
        assert_eq!(identifier("My-Shop"), "my_shop");
        assert_eq!(identifier("app.v2"), "app_v2");
        assert_eq!(identifier("user-events"), "user_events");
        assert_eq!(identifier("---"), "app");
    }

    #[test]
    fn every_app_name_gives_a_valid_service_name() {
        for name in [
            "shop", "My_App", "My-App", "MyApp", "9lives", "_app_", "app.", "---", "ünicode", "键",
            "app.v2", "a b c", "all", "Shared",
        ] {
            let valid = service_name(name);
            assert!(
                encore_parser::service::is_valid_name(&valid)
                    && !encore_parser::service::is_reserved_component_name(&valid),
                "{name:?} gave {valid:?}"
            );
        }
        let long = "x".repeat(100);
        assert!(encore_parser::service::is_valid_name(&service_name(&long)));
    }
}
