//! Rank the section, not just its page. Prefer matches for the requested
//! operation in a heading over incidental mentions in long code samples.
use super::search::Hit;

fn normalize(word: &str) -> &str {
    match word {
        "postgresql" | "sqldatabase" | "postgres" => "postgres",
        "caching" => "cache",
        "files" | "file" | "objects" => "object",
        "event" | "events" | "messages" => "message",
        "configuration" | "configure" | "configuring" => "config",
        "declaring" | "declare" | "creating" | "defining" | "define" => "create",
        "publishing" => "publish",
        "subscribing" | "subscription" | "subscriptions" => "subscribe",
        "streaming" => "stream",
        "deploying" | "deployment" | "deployments" => "deploy",
        "deleting" | "removing" | "remove" => "delete",
        "ordered" | "ordering" => "order",
        "filtering" => "filter",
        "failed" | "fails" | "failure" | "failures" => "error",
        "uploading" => "upload",
        "downloading" => "download",
        "running" => "run",
        "routing" | "routes" => "route",
        "exposure" | "exposing" => "expose",
        "listing" => "list",
        "testing" => "test",
        "generating" => "generate",
        "scheduling" | "schedules" => "schedule",
        "authentication" => "auth",
        "retries" => "retry",
        "redis" | "cors" | "https" | "kubernetes" => word,
        _ if word.len() > 3 => word.strip_suffix('s').unwrap_or(word),
        _ => word,
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| {
            w.len() > 1
                && !matches!(
                    *w,
                    "the"
                        | "an"
                        | "to"
                        | "in"
                        | "at"
                        | "on"
                        | "by"
                        | "for"
                        | "with"
                        | "of"
                        | "using"
                        | "from"
                        | "and"
                        | "my"
                        | "is"
                        | "do"
                        | "how"
                        | "can"
                        | "encore"
                        | "v2"
                )
        })
        .map(normalize)
}

pub(super) fn terms(query: &str) -> Vec<&str> {
    let mut terms = words(query).take(32).collect::<Vec<_>>();
    terms.sort_unstable();
    terms.dedup();
    terms
}

// A query about several primitives needs room for each guide. Keep platform
// imports and ambiguous single-resource names (Redis Pub/Sub) on the usual path.
pub(super) fn resources(terms: &[&str]) -> Vec<&'static str> {
    let has = |word| terms.contains(&word);
    if terms.iter().any(|t| {
        matches!(
            *t,
            "terraform" | "opentofu" | "import" | "importing" | "aws" | "gcp" | "azure"
        )
    }) {
        return Vec::new();
    }
    let mut guides = Vec::new();
    if has("postgres") || (has("database") && !has("redis") && !has("clickhouse")) {
        guides.push("databases");
    }
    if has("topic")
        || (!has("redis") && (has("subscribe") || has("pubsub") || (has("pub") && has("sub"))))
    {
        guides.push("pubsub");
    }
    if has("bucket") || (has("object") && has("storage")) {
        guides.push("object-storage");
    }
    for (name, guide) in [
        ("worker", "workers"),
        ("redis", "redis"),
        ("clickhouse", "clickhouse"),
        ("cron", "cron-jobs"),
    ] {
        if has(name) {
            guides.push(guide);
        }
    }
    if guides.len() < 2 {
        guides.clear();
    }
    guides
}

// Use the words from the guide headings in the metadata pass. Leave
// project names, frameworks and other context in the full-text search.
pub(super) fn guide_query(resources: &[&str], terms: &[&str]) -> String {
    let topics = resources.iter().map(|name| match *name {
        "object-storage" => "storage",
        "cron-jobs" => "cron",
        name => name,
    });
    let actions = terms.iter().filter_map(|&t| match t {
        "subscribe" => Some("subscribing"),
        "migration" => Some("migrations"),
        "create" => Some("creating"),
        "cache" if resources.contains(&"redis") && !terms.contains(&"create") => Some("creating"),
        "transaction" | "publish" | "upload" | "download" | "list" | "deploy" | "order"
        | "delete" | "schedule" => Some(t),
        _ => None,
    });
    topics.chain(actions).collect::<Vec<_>>().join(" ")
}

impl Hit {
    pub(super) fn primitive(&self) -> Option<&str> {
        self.heading.as_ref()?;
        self.path.split_once("/primitives/").map(|(_, name)| name)
    }

    pub(super) fn score(
        &self,
        terms: &[&str],
        lang: Option<&str>,
        packages: &[&str],
        combined: bool,
    ) -> Option<i32> {
        let mut page = format!("{} {}", self.path, self.page_title).to_lowercase();
        // Buckets are the resource described by the Object Storage guide.
        if self.path.ends_with("/object-storage") {
            page.push_str(" bucket");
        }
        let heading = self.section_title.to_lowercase();
        let heading_words = words(&heading).collect::<Vec<_>>();
        let body = self.plaintext_content.to_lowercase();
        let metadata = format!(
            "{} {} {}",
            self.topics.join(" "),
            self.resource,
            self.page_subtitle
        )
        .to_lowercase();
        let symbols = self.symbols.join(" ").to_lowercase();
        let contains = |s: &str, t: &str| words(s).any(|w| w == t);
        let mut score = 0;
        let mut matched = 0;
        for &t in terms {
            let in_title = contains(&page, t);
            let in_heading = self.heading.is_some() && heading_words.contains(&t);
            let in_meta = contains(&metadata, t);
            let in_symbol = contains(&symbols, t);
            let in_body = body.contains(t);
            if in_title || in_heading || in_meta || in_symbol || in_body {
                matched += 1;
                score += 5
                    + 10 * i32::from(in_title)
                    + 14 * i32::from(in_heading)
                    + 3 * i32::from(in_meta && !in_title)
                    + 2 * i32::from(in_symbol)
                    + i32::from(in_body);
            }
        }
        if matched == 0 {
            return None;
        }
        let guide = ["/primitives/", "/develop/", "/observability/"]
            .iter()
            .any(|area| self.path.contains(area));
        let specific = self.heading.is_some();
        // A public access recipe can do the opposite of what was requested.
        if terms.contains(&"private")
            && !terms.contains(&"public")
            && heading_words.contains(&"public")
            && !heading_words.contains(&"private")
        {
            score -= 14;
        }
        if self.path.contains("/runtime/") && terms.len() > 1 {
            // A compound SDK identifier ("ListEntry key name") is a
            // stronger signal than a common resource noun ("bucket").
            let named_type = terms.contains(&heading.as_str())
                && self
                    .section_title
                    .as_bytes()
                    .windows(2)
                    .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase());
            score += if named_type { 20 } else { -6 };
        }
        let code = self.has_code_example || body.contains("import ") || body.contains(" = ");
        score += 9 * i32::from(lang == Some(self.lang.as_str()))
            + 9 * i32::from(guide)
            + i32::from(self.kind == "guide")
            + 3 * i32::from(code)
            + 3 * i32::from(specific);
        // Favour a concise operation heading ("Uploading files") over a
        // specialised variant. For a general topic, surface its declaration.
        if specific {
            let extra = heading_words.iter().filter(|w| !terms.contains(w)).count();
            score -= extra.min(5) as i32 * 2;
            if extra == 0 && !heading_words.is_empty() {
                // In combined queries an incidental phrase ("file structure")
                // may match words meant for a different guide.
                score += if combined { 20 } else { 6 };
            }
            // General resource queries should show a working declaration.
            // More specific operations have their own heading matches.
            if heading_words.contains(&"create") && !terms.contains(&"create") {
                score += if terms
                    .iter()
                    .all(|w| contains(&page, w) || contains(&metadata, w))
                {
                    16
                } else if terms.contains(&"config")
                    && heading_words
                        .iter()
                        .any(|w| *w != "config" && terms.contains(w))
                {
                    // A resource declaration is also where its options are set.
                    7
                } else {
                    3
                };
            }
            if heading_words.contains(&"scope") && !terms.contains(&"scope") {
                score -= 7;
            }
            if heading_words.iter().any(|w| {
                matches!(
                    *w,
                    "upload"
                        | "download"
                        | "delete"
                        | "order"
                        | "error"
                        | "route"
                        | "expose"
                        | "list"
                        | "publish"
                        | "subscribe"
                        | "run"
                        | "generate"
                ) && terms.contains(w)
            }) {
                // An action on the requested resource is more useful than
                // the same action mentioned on a neighbouring resource page.
                score += if terms.iter().any(|t| contains(&page, t)) {
                    16
                } else {
                    8
                };
            }
        }
        // A test, failure mode or framework-specific variant can share every
        // page keyword with the main how-to.
        for qualifier in [
            "stream",
            "test",
            "error",
            "conflict",
            "other",
            "csrf",
            "sensitive",
            "troubleshooting",
        ] {
            if heading_words.contains(&qualifier) && !terms.contains(&qualifier) {
                score -= 9;
            }
        }
        if self.path.ends_with("/clickhouse")
            && !terms.contains(&"clickhouse")
            && !packages.contains(&"clickhouse")
        {
            score -= 12;
        }
        let frameworks = [
            "fastapi",
            "django",
            "flask",
            "sqlalchemy",
            "psycopg",
            "fastify",
            "express",
            "prisma",
            "drizzle",
            "axum",
            "gin",
            "gorm",
        ];
        let explicit = terms.iter().any(|t| frameworks.contains(t));
        for name in frameworks {
            if self.frameworks.iter().any(|f| f == name) || heading_words.contains(&name) {
                if terms.contains(&name) {
                    score += 12
                } else if !explicit && packages.contains(&name) {
                    score += 6
                } else if heading_words.contains(&name) {
                    score -= 14
                }
            }
        }
        if !terms.contains(&"postgres") && !terms.contains(&"clickhouse") {
            if packages.contains(&"clickhouse") && self.path.ends_with("/clickhouse") {
                score += 5
            }
            if packages.contains(&"postgres") && self.path.ends_with("/databases") {
                score += 5
            }
        }
        Some(score)
    }

    pub(super) fn excerpt(&self, terms: &[&str]) -> String {
        // Member records open with the declaration. Keep the signature
        // even if the description repeats more of the query terms.
        if self.symbol.is_some() {
            return self.plaintext_content.chars().take(360).collect();
        }
        let sample = self.example.as_deref().unwrap_or_default();
        let mut best = "";
        let mut highest = 0;
        for block in std::iter::once(sample).chain(self.plaintext_content.split("\n\n")) {
            let lower = block.to_lowercase();
            let score = terms.iter().filter(|t| lower.contains(**t)).count();
            if score > highest {
                best = block;
                highest = score;
            }
        }
        if best.is_empty() {
            best = self.plaintext_content.as_str()
        }
        let lower = best.to_lowercase();
        let first = terms
            .iter()
            .filter_map(|t| lower.find(t))
            .min()
            .unwrap_or(0);
        let start = best.floor_char_boundary(first.saturating_sub(100).min(best.len()));
        let mut result = String::new();
        if start > 0 {
            result.push('…')
        }
        result.extend(best[start..].trim().chars().take(360));
        result
    }
}
