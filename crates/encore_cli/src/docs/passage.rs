//! Keep runnable Markdown examples intact. Page numbers are one-based and
//! refer to the selected mode (the full passage or just its examples).
const TARGET: usize = 5000;

fn unquote(line: &str) -> &str {
    let mut line = line.trim_start();
    while let Some(rest) = line.strip_prefix('>') {
        line = rest.trim_start();
    }
    line
}

pub(super) fn fence(line: &str) -> Option<(u8, usize)> {
    let line = unquote(line);
    let marker = *line.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let n = line.bytes().take_while(|&b| b == marker).count();
    (n >= 3).then_some((marker, n))
}

pub(super) fn closes(line: &str, open: (u8, usize)) -> bool {
    fence(line)
        .is_some_and(|(m, n)| m == open.0 && n >= open.1 && unquote(line).trim_end().len() == n)
}

// A multi-section read should let the caller inspect every result on the
// first page. Preserve whole paragraphs and fences, and always offer the
// original selection when we have omitted material.
pub(super) fn overview(sections: &[(&str, String)]) -> Result<Option<String>, String> {
    const HINT: &str = "\n\nExcerpts. For full text omit --compact (MCP: omit compact), or request a single section.";
    if sections.len() < 2 {
        return Ok(None);
    }
    let headers = sections
        .iter()
        .map(|(id, _)| id.len() + "https://encore.dev/docs/\n\n\n\n".len())
        .sum::<usize>();
    let budget = (TARGET - HINT.len()).saturating_sub(headers) / sections.len();
    let budget = budget.min(1200);
    if budget < 512 || sections.iter().all(|(_, text)| text.len() <= budget) {
        return Ok(None);
    }
    let mut output = String::new();
    for (id, text) in sections {
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&format!("https://encore.dev/docs/{id}\n\n"));
        if text.len() <= budget {
            output.push_str(text);
            continue;
        }
        let mut blocks = Vec::new();
        let mut open = None;
        let mut start = 0;
        let mut pos = 0;
        for line in text.split_inclusive('\n') {
            let from = pos;
            pos += line.len();
            if let Some(marker) = open {
                if closes(line, marker) {
                    blocks.push((true, text[start..pos].trim_end()));
                    open = None;
                    start = pos;
                }
            } else if let Some(marker) = fence(line) {
                if !text[start..from].trim().is_empty() {
                    blocks.push((false, text[start..from].trim()));
                }
                start = from;
                open = Some(marker);
            } else if line.trim().is_empty() {
                if !text[start..from].trim().is_empty() {
                    blocks.push((false, text[start..from].trim()));
                }
                start = pos;
            }
        }
        if open.is_some() {
            return Err(format!(
                "Incomplete example in https://encore.dev/docs/{id}"
            ));
        }
        if !text[start..].trim().is_empty() {
            blocks.push((false, text[start..].trim()));
        }
        // Prefer the first complete example, then constraints and the
        // introduction. Emit in source order. Never splice two code blocks.
        let mut order = (0..blocks.len()).collect::<Vec<_>>();
        order.sort_by_key(|&i| {
            let (code, part) = blocks[i];
            if code || part.starts_with("Sections:\n") {
                return 0;
            }
            let lower = part.to_ascii_lowercase();
            if [
                "must ", "only ", "error", "fails", "reject", "warning", "required",
            ]
            .iter()
            .any(|w| lower.contains(w))
            {
                1
            } else {
                2
            }
        });
        let mut selected = Vec::new();
        let mut room = budget;
        let mut has_code = false;
        for i in order {
            let (code, part) = blocks[i];
            if (code && has_code) || part.starts_with("Encore version:") || part.len() + 2 > room {
                continue;
            }
            room -= part.len() + 2;
            selected.push(i);
            has_code |= code;
        }
        if selected.is_empty() {
            return Ok(None);
        }
        selected.sort_unstable();
        for (i, index) in selected.into_iter().enumerate() {
            if i > 0 {
                output.push_str("\n\n");
            }
            output.push_str(blocks[index].1);
        }
    }
    output.push_str(HINT);
    // Keep an unabridged response when the hint would outweigh the savings.
    let original = headers - 2 + sections.iter().map(|(_, text)| text.len()).sum::<usize>();
    Ok((output.len() < original).then_some(output))
}

// A batch shares the budget across all sections, including their source
// links. Reserve space for the continuation hint before splitting prose.
pub(super) fn render_many(
    sections: &[(&str, String)],
    examples: bool,
    page: usize,
) -> Result<String, String> {
    if let [(id, text)] = sections {
        return render(text, id, examples, page);
    }
    const BODY: usize = TARGET - 96;
    let mut pages = vec![String::new()];
    for (id, text) in sections {
        let header = format!("https://encore.dev/docs/{id}\n\n");
        let (mut parts, _) = split(text, id, examples, BODY - header.len())?;
        if parts.is_empty() {
            parts.push(
                if examples {
                    "No fenced examples."
                } else {
                    "No text."
                }
                .to_owned(),
            );
        }
        for (i, part) in parts.iter().enumerate() {
            let part = part.trim_end();
            let block = if header.len() + part.len() > BODY {
                // A fence is indivisible. A single-section request can return
                // oversized examples intact without breaking the batch cap.
                let flag = if examples { " --examples" } else { "" };
                format!("{header}Large example. Read separately: encore docs get {id}{flag}")
            } else {
                format!("{header}{part}")
            };
            let current = pages.last_mut().unwrap();
            if i > 0 || (!current.is_empty() && current.len() + 2 + block.len() > BODY) {
                pages.push(block);
            } else {
                if !current.is_empty() {
                    current.push_str("\n\n");
                }
                current.push_str(&block);
            }
        }
    }
    let count = pages.len();
    let mut out = page
        .checked_sub(1)
        .and_then(|i| pages.into_iter().nth(i))
        .ok_or_else(|| format!("Use a page from 1 to {count}"))?;
    if page < count {
        out.push_str(&format!(
            "\n\nNext: repeat with the same sections and options, --page {}",
            page + 1
        ));
    }
    Ok(out)
}

fn split<'a>(
    text: &'a str,
    id: &str,
    examples: bool,
    target: usize,
) -> Result<(Vec<String>, Vec<&'a str>), String> {
    let mut pages = Vec::new();
    let mut current = String::new();
    let mut code = String::new();
    let mut open = None;
    let mut related = Vec::new();
    let mut push = |part: &str, atomic: bool| {
        if current.len() + part.len() > target {
            if !current.trim().is_empty() {
                pages.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
        let mut rest = part;
        while !atomic && rest.len() > target {
            let at = rest.floor_char_boundary(target);
            pages.push(rest[..at].to_owned());
            rest = &rest[at..];
        }
        current.push_str(rest);
    };
    for line in text.split_inclusive('\n') {
        if let Some(marker) = open {
            code.push_str(line);
            if closes(line, marker) {
                if examples {
                    code.push('\n');
                }
                push(&code, true);
                open = None;
                code.clear();
            }
        } else if let Some(marker) = fence(line) {
            open = Some(marker);
            code.push_str(line);
        } else {
            if !examples {
                push(line, false);
            }
            for link in line.split("](/docs/").skip(1) {
                if let Some((target, _)) = link.split_once(')')
                    && target != id
                    && super::valid_section(target)
                    && related.len() < 3
                    && !related.contains(&target)
                {
                    related.push(target);
                }
            }
        }
    }
    if open.is_some() {
        return Err(format!(
            "Incomplete example in https://encore.dev/docs/{id}"
        ));
    }
    if !current.trim().is_empty() {
        pages.push(current);
    }
    Ok((pages, related))
}

pub(super) fn render(text: &str, id: &str, examples: bool, page: usize) -> Result<String, String> {
    let (pages, related) = split(text, id, examples, TARGET)?;
    if pages.is_empty() && examples {
        return Ok(format!(
            "No fenced examples. Read the section with `encore docs get {id}`."
        ));
    }
    let Some(part) = page.checked_sub(1).and_then(|i| pages.get(i)) else {
        return Err(format!("Use a page from 1 to {}", pages.len()));
    };
    let mut out = format!("https://encore.dev/docs/{id}\n\n{}", part.trim_end());
    if page < pages.len() {
        let flag = if examples { " --examples" } else { "" };
        out.push_str(&format!(
            "\n\nNext: encore docs get {id}{flag} --page {}",
            page + 1
        ));
    } else if !related.is_empty() {
        out.push_str(&format!("\n\nRelated: {}", related.join(", ")));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shorter_batches_keep_code_and_conditions_with_a_full_text_escape() {
        let code = "```ts\nconst value = 1;\n\n// keep all lines\n```";
        let section = format!(
            "{}\n\n{code}\n\nA name is required.\n\n~~~go\nother\n~~~",
            "α".repeat(900)
        );
        let sections = [("ts/a", section), ("ts/b", "second".into())];
        let out = overview(&sections).unwrap().unwrap();
        assert!(out.contains(code) && out.contains("A name is required."));
        assert!(out.contains("second") && out.contains("--compact") && !out.contains("other"));
        assert!(out.len() < TARGET);
        assert!(render_many(&sections, false, 1).unwrap().contains("other"));
        assert!(
            overview(&[("ts/a", "x".repeat(2000)), ("ts/b", "y".into())])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn preview_skips_short_and_single_section_reads() {
        let sections = [
            (
                "ts/a",
                format!("{}\n\n{}", "a".repeat(1180), "b".repeat(32)),
            ),
            ("ts/b", "short".into()),
        ];
        assert_eq!(overview(&sections).unwrap(), None);
        assert_eq!(overview(&sections[..1]).unwrap(), None);
    }

    #[test]
    fn batch_has_one_budget_and_preserves_order() {
        let text = "α".repeat(1500);
        let sections = [
            ("ts/a", text.clone()),
            ("ts/b", text),
            ("ts/c", "last".into()),
        ];
        let first = render_many(&sections, false, 1).unwrap();
        assert!(first.len() <= TARGET && first.contains("--page 2") && !first.contains("ts/b"));
        let second = render_many(&sections, false, 2).unwrap();
        assert!(second.len() <= TARGET && second.contains("ts/b") && second.ends_with("last"));
        assert!(render_many(&sections, false, 3).is_err());
    }
    #[test]
    fn exact_fit_is_not_preceded_by_an_empty_page() {
        let header = "https://encore.dev/docs/ts/a\n\n";
        let sections = [
            ("ts/a", "a".repeat(TARGET - 96 - header.len())),
            ("ts/b", "other".into()),
        ];
        let first = render_many(&sections, false, 1).unwrap();
        assert!(first.starts_with(header) && first.len() <= TARGET && first.contains("--page 2"));
    }
    #[test]
    fn batch_examples_never_cut_a_fence() {
        let sections = [
            (
                "ts/a",
                format!("ignore\n```ts\n{}\n```", "a".repeat(TARGET)),
            ),
            ("ts/b", "ignore\n~~~go\nfoo\n~~~".into()),
        ];
        let out = render_many(&sections, true, 1).unwrap();
        assert!(out.len() <= TARGET && out.contains("docs get ts/a --examples"));
        assert!(!out.contains("ignore") && out.ends_with("~~~go\nfoo\n~~~"));
    }
    #[test]
    fn keeps_long_code_together_and_pages_examples() {
        let block = format!("````ts\n{}\n```\n````\n", "a".repeat(TARGET));
        let input = format!("context\n{block}after\n~~~go\nx\n~~~");
        let p = render(&input, "ts/api", true, 1).unwrap();
        assert!(p.contains(&block));
        assert!(p.contains("--examples --page 2"));
        assert!(!p.contains("context"));
        let p = render(&input, "ts/api", true, 2).unwrap();
        assert!(p.contains("~~~go\nx\n~~~"));
        assert!(!p.contains("after"));
        assert!(render(&input, "ts/api", true, 3).is_err());
        assert!(render(&input, "ts/api", false, 0).is_err());
    }
    #[test]
    fn reads_quoted_examples_in_callouts() {
        let text = "> Warning\n> ```text\n> hello\n> ```\n";
        let result = render(text, "go", true, 1).unwrap();
        assert!(result.contains("> hello"));
        assert!(!result.contains("Warning"));
    }
    #[test]
    fn related_links_are_internal_and_outside_code() {
        let p = render(
            "[Go](/docs/go/foo#bar)\n```\n[No](/docs/no)\n```",
            "go",
            true,
            1,
        )
        .unwrap();
        assert!(p.ends_with("Related: go/foo#bar"));
    }
}
