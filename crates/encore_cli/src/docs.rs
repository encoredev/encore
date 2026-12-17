//! Shared CLI and MCP access to the published Cloud SDK documentation.
use std::time::Duration;

use clap::Subcommand;

use crate::service::Lang;
use crate::term::{escape_controls, escape_multiline};

mod cache;
mod passage;
mod project;
mod rank;
pub(crate) mod search;

#[derive(Subcommand)]
pub enum Commands {
    /// Find relevant sections and their IDs in the v2 docs
    Search {
        query: String,
        /// Prefer examples for this language and include shared pages
        #[arg(long, alias = "language", value_enum)]
        lang: Option<Lang>,
        /// Print structured results including docs_get arguments
        #[arg(long)]
        json: bool,
    },
    /// Read up to six Markdown sections, in order, sharing one page budget
    Get {
        /// Section ID, e.g. py/primitives/databases#creating-a-database
        #[arg(required = true, value_name = "SECTION")]
        sections: Vec<String>,
        /// Return only fenced examples, preserving complete code blocks
        #[arg(long)]
        examples: bool,
        /// Preview several sections together using excerpts for long sections
        #[arg(long, conflicts_with_all = ["examples", "page"])]
        compact: bool,
        /// Continue a long section at this page (numbered from 1)
        #[arg(long, default_value_t = 1)]
        page: usize,
    },
}

pub async fn run(command: Commands) -> anyhow::Result<()> {
    match command {
        Commands::Search { query, lang, json } => {
            let cwd = std::env::current_dir().ok();
            let response = search::run(&query, lang, cwd.as_deref())
                .await
                .map_err(anyhow::Error::msg)?;
            if json {
                println!("{response}");
            } else if let Some(results) = response["results"].as_array() {
                if results.is_empty() {
                    println!("No matching sections. Try fewer terms or omit --lang.");
                }
                for row in results {
                    let get = &row["docs_get"];
                    let cmd = if let Some(id) = get["section"].as_str() {
                        format!("encore docs get {id}")
                    } else {
                        format!(
                            "encore explain {}",
                            get["code"].as_str().unwrap_or_default()
                        )
                    };
                    println!(
                        "{} — {}\n  {}\n  {cmd}\n",
                        escape_controls(row["title"].as_str().unwrap_or_default()),
                        escape_controls(row["section"].as_str().unwrap_or_default()),
                        escape_multiline(row["excerpt"].as_str().unwrap_or_default())
                    );
                }
            }
        }
        Commands::Get {
            sections,
            examples,
            compact,
            page,
        } => {
            let text = get(&sections, examples, compact, page)
                .await
                .map_err(anyhow::Error::msg)?;
            println!("{}", escape_multiline(&text));
        }
    }
    Ok(())
}

fn valid_section(id: &str) -> bool {
    let component = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    };
    let (page, anchor) = id.split_once('#').map_or((id, None), |(p, a)| (p, Some(a)));
    page.split('/').next() != Some("v1")
        && page.split('/').all(component)
        && anchor.is_none_or(component)
}

pub(crate) const MAX_SECTIONS: usize = 6;

pub(crate) async fn get(
    ids: &[String],
    examples: bool,
    compact: bool,
    number: usize,
) -> Result<String, String> {
    if !(1..=MAX_SECTIONS).contains(&ids.len()) || number == 0 {
        return Err(format!(
            "Provide 1 to {MAX_SECTIONS} sections and a page number starting at 1"
        ));
    }
    if compact && (examples || number != 1) {
        return Err("Use compact without examples or paging".into());
    }
    if ids.iter().any(|id| !valid_section(id) || id.len() > 512) {
        return Err(
            "Use a section ID from docs search, e.g. py/primitives/databases#creating-a-database"
                .into(),
        );
    }
    let mut pages = std::collections::HashMap::new();
    let mut sections = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        if ids[..i].contains(id) {
            continue;
        }
        let (page, anchor) = id
            .split_once('#')
            .map_or((id.as_str(), None), |(p, a)| (p, Some(a)));
        let all_examples = examples && anchor.is_none();
        let text = {
            if !pages.contains_key(page) {
                pages.insert(page, cache::public_page(page).await?);
            }
            let markdown = &pages[page];
            if all_examples {
                Some(markdown.clone())
            } else {
                section(markdown, page, anchor)
            }
        }
        .ok_or_else(|| format!("Section {id} not found. Search again or read {page}."))?;
        sections.push((id.as_str(), text));
    }
    if compact
        && sections.len() > 1
        && let Some(short) = passage::overview(&sections)?
    {
        return Ok(short);
    }
    passage::render_many(&sections, examples, number)
}

async fn fetch(url: reqwest::Url, page: &str) -> Result<String, String> {
    let mut response = encore_platform::tls::http_client()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?
        .get(url)
        .send()
        .await
        .map_err(|e| format!("read documentation: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Cannot read {page} ({}). Search again for a current section ID.",
            response.status()
        ));
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if data.len() + chunk.len() > cache::MAX_BYTES {
            return Err("Documentation page is too large".into());
        }
        data.extend_from_slice(&chunk);
    }
    String::from_utf8(data).map_err(|e| e.to_string())
}

/// Derive the index's heading IDs without treating comments in examples as headings.
/// A result for the whole page gets its introduction and a short table of contents.
fn section(page: &str, path: &str, anchor: Option<&str>) -> Option<String> {
    let mut fence = None;
    let mut start = None;
    let mut offset = 0;
    let mut intro = None;
    let mut contents = Vec::new();
    let mut used = std::collections::HashSet::new();
    for line in page.split_inclusive('\n') {
        let pos = offset;
        offset += line.len();
        if let Some(open) = fence {
            if passage::closes(line, open) {
                fence = None;
            }
            continue;
        }
        if let Some(marker) = passage::fence(line) {
            fence = Some(marker);
            continue;
        }
        let heading = line.trim_start_matches('#');
        let level = line.len() - heading.len();
        if !(1..=6).contains(&level) || !heading.starts_with(' ') {
            continue;
        }
        if let Some((from, depth)) = start {
            if level <= depth {
                return Some(page[from..pos].trim().to_owned());
            }
            continue;
        }
        // Markdown renders Python's Bucket.__init__ as Bucket.<strong>init</strong>.
        // Match the rendered slug without stripping ordinary snake_case names.
        let heading = heading.trim();
        let plain;
        let heading = if level == 4
            && path.starts_with("py/runtime/")
            && let Some((owner, method)) = heading.split_once(".__")
            && let Some(method) = method.strip_suffix("__")
        {
            plain = format!("{owner}.{method}");
            &plain
        } else {
            heading
        };
        let name: String = heading
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' '))
            .collect();
        let base = name.replace(' ', "-");
        let mut slug = base.clone();
        let mut suffix = 1;
        while !used.insert(slug.clone()) {
            slug = format!("{base}-{suffix}");
            suffix += 1;
        }
        if let Some(id) = anchor {
            if id == slug {
                start = Some((pos, level));
            }
        } else if level > 1 {
            intro.get_or_insert(pos);
            if contents.len() < 10 && (level == 2 || contents.is_empty()) && !slug.is_empty() {
                contents.push(format!("{path}#{slug}"));
            }
        }
    }
    if anchor.is_some() {
        return start.map(|(pos, _)| page[pos..].trim().to_owned());
    }
    let mut output = page[..intro.unwrap_or(page.len())].trim().to_owned();
    if !contents.is_empty() {
        output.push_str("\n\nSections:\n");
        output.push_str(&contents.join("\n"));
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rejects_invalid_batches_before_any_fetch() {
        for ids in [
            vec![],
            vec!["py/api".to_owned(); MAX_SECTIONS + 1],
            vec!["py/api".to_owned(), "../bad".to_owned()],
        ] {
            assert!(get(&ids, false, false, 1).await.is_err());
        }
        assert!(get(&["py/api".to_owned()], false, false, 0).await.is_err());
    }
    #[test]
    fn ids_are_relative_v2_paths() {
        assert!(valid_section("rs/primitives/databases#queries"));
        for bad in [
            "",
            "/docs",
            "../v1",
            "v1",
            "v1/foo",
            "py%2f..",
            "https://example.org",
            "a#b#c",
            "a?b",
            "a#",
            "a//b",
        ] {
            assert!(!valid_section(bad));
        }
    }

    #[test]
    fn reads_python_special_methods_by_their_rendered_anchor() {
        let page = "#### Bucket.__init__\nConstructor\n#### Bucket.upload_stream\nUpload";
        assert_eq!(
            section(page, "py/runtime/storage-objects", Some("bucketinit")).as_deref(),
            Some("#### Bucket.__init__\nConstructor")
        );
        assert_eq!(
            section(
                page,
                "py/runtime/storage-objects",
                Some("bucketupload_stream")
            )
            .as_deref(),
            Some("#### Bucket.upload_stream\nUpload")
        );
    }

    #[test]
    fn disambiguates_repeated_headings() {
        let page = "# SDK\n## Usage\nfirst\n## Usage\nsecond";
        assert_eq!(
            section(page, "go", Some("usage-1")).as_deref(),
            Some("## Usage\nsecond")
        );
    }

    #[test]
    fn reads_one_section_with_nested_examples() {
        let page =
            "# SQL\nIntro\n## Create `db`\n```sh\n# example\n```\n### More\nabc\n## Next\nxyz";
        assert_eq!(
            section(page, "go/sql", None).as_deref(),
            Some("# SQL\nIntro\n\nSections:\ngo/sql#create-db\ngo/sql#next")
        );
        assert_eq!(
            section(page, "go/sql", Some("create-db")).as_deref(),
            Some("## Create `db`\n```sh\n# example\n```\n### More\nabc")
        );
        assert_eq!(
            section(page, "go/sql", Some("next")).as_deref(),
            Some("## Next\nxyz")
        );
        assert_eq!(section(page, "go/sql", Some("example")).as_deref(), None);
    }
}
