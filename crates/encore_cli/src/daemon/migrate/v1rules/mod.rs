//! The rules for upgrading an Encore v1 app to v2: each a v1 construct and
//! the v2 form that replaces it, as text.

mod go;
mod typescript;

/// The language a rule is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Lang {
    TypeScript,
    Go,
}

/// A v1 construct and the v2 form that replaces it.
#[derive(Debug)]
pub(crate) struct Rule {
    pub id: &'static str,
    pub lang: Lang,
    pub title: &'static str,
    /// What to do, in prose.
    pub text: &'static str,
}

/// The rule sets, by language.
const SETS: &[&[Rule]] = &[typescript::TYPESCRIPT, go::GO];

/// Every rule, each language's in order.
pub(crate) fn rules() -> impl Iterator<Item = &'static Rule> {
    SETS.iter().flat_map(|set| set.iter())
}

/// Where the exact v2 API is, for `lang`.
fn api(lang: Lang) -> &'static str {
    match lang {
        Lang::TypeScript => typescript::API,
        Lang::Go => go::API,
    }
}

/// The rules for `lang` as playbook text: each rule's title, id and text,
/// then where the exact v2 API is.
pub(crate) fn render(lang: Lang) -> String {
    let mut out = String::from(
        "Every rule below applies wherever the app has its v1 form. Follow them, not what \
         you remember of Encore.\n\n",
    );
    for rule in rules().filter(|r| r.lang == lang) {
        out.push_str(&format!(
            "## {} (`{}`)\n\n{}\n\n",
            rule.title, rule.id, rule.text
        ));
    }
    out.push_str("## The v2 API\n\n");
    out.push_str(api(lang));
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// Each language's `v1` topic stays small enough to read whole.
    const BUDGET: usize = 15_000;

    #[test]
    fn ids_are_unique_and_texts_are_not_empty() {
        let mut ids = BTreeSet::new();
        for rule in rules() {
            assert!(
                ids.insert((format!("{:?}", rule.lang), rule.id)),
                "{}: the id is used twice in {:?}",
                rule.id,
                rule.lang
            );
            assert!(!rule.title.trim().is_empty(), "{}: no title", rule.id);
            assert!(!rule.text.trim().is_empty(), "{}: no text", rule.id);
        }
    }

    #[test]
    fn the_topic_has_every_rule_and_fits_the_budget() {
        for lang in [Lang::TypeScript, Lang::Go] {
            let text = render(lang);
            assert!(text.len() < BUDGET, "{lang:?}: {} bytes", text.len());
            let ids: Vec<&str> = rules().filter(|r| r.lang == lang).map(|r| r.id).collect();
            assert_eq!(ids.first(), Some(&"minimal-change"), "{lang:?}");
            for rule in rules().filter(|r| r.lang == lang) {
                assert!(text.contains(&format!("(`{}`)", rule.id)), "{}", rule.id);
                assert!(text.contains(rule.title), "{}", rule.id);
                assert!(text.contains(rule.text), "{}", rule.id);
            }
            assert!(text.contains(api(lang)), "{lang:?}");
            assert!(text.contains("not from memory"), "{lang:?}");
        }
    }
}
