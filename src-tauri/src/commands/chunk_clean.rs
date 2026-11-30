//! Text preparation before chunking: strip YAML frontmatter, remove running
//! page headers and footers, rejoin sentences split by page breaks, and turn
//! plain-text section titles (numbered headings, `UNIT 3`, short ALL-CAPS
//! lines) into Markdown headings so PDFs get section structure.
//!
//! Bump `CHUNKER_VERSION` whenever the output of `chunk_source_text` changes
//! for the same input, so indexed documents are re-chunked without being
//! treated as edits.

use std::collections::{HashMap, HashSet};

use super::source_index::SourceChunk;

/// Version of the chunking pipeline (preparation + chunking + merging).
pub const CHUNKER_VERSION: i32 = 3;

/// Passages shorter than this merge into a neighbour of the same section.
pub const SMALL_CHUNK_CHARS: usize = 200;

/// Remove a leading `---` YAML frontmatter block.
pub fn strip_frontmatter(text: &str) -> &str {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = body.strip_prefix("---\n").or_else(|| body.strip_prefix("---\r\n")) else {
        return text;
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end();
        if trimmed == "---" || trimmed == "..." {
            return &rest[offset + line.len()..];
        }
        offset += line.len();
    }
    text
}

fn page_marker(line: &str) -> bool {
    let rest = line.trim().trim_start_matches('#').trim();
    let lower = rest.to_ascii_lowercase();
    lower
        .strip_prefix("page")
        .map(|n| {
            let n = n.trim();
            !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
        })
        .unwrap_or(false)
        && line.trim_start().starts_with('#')
}

/// Key used to recognise the same running header on different pages:
/// lowercase letters only, so page numbers and envelope ids do not matter.
fn boilerplate_key(line: &str) -> String {
    let mut key = String::new();
    let mut last_space = true;
    for word in line.split_whitespace() {
        // Long hex/id-like tokens (Docusign envelope ids) are ignored.
        let idlike = word.len() >= 8 && word.chars().filter(|c| c.is_ascii_digit()).count() >= 3;
        if idlike {
            continue;
        }
        for c in word.chars() {
            if c.is_alphabetic() {
                key.extend(c.to_lowercase());
                last_space = false;
            }
        }
        if !last_space {
            key.push(' ');
            last_space = true;
        }
    }
    key.trim().to_string()
}

fn is_page_number(line: &str) -> bool {
    let t = line.trim();
    let t = t.strip_prefix("Page").or_else(|| t.strip_prefix("page")).unwrap_or(t).trim();
    !t.is_empty() && t.len() <= 4 && t.chars().all(|c| c.is_ascii_digit())
}

fn ends_sentence(line: &str) -> bool {
    let t = line.trim_end();
    t.is_empty()
        || t.ends_with(['.', '?', '!', ':', ';', '”', '"', ')', '|'])
        || t.starts_with('#')
}

const EDGE_HEAD: usize = 5;
const EDGE_TAIL: usize = 3;

/// Remove running headers/footers and page numbers at page edges, and keep a
/// sentence that runs across a page break in one paragraph. Only applies to
/// text with `## Page N` markers.
pub fn clean_pages(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    // Split into pages: (marker line index or None, content line indices).
    let mut pages: Vec<(Option<usize>, Vec<usize>)> = vec![(None, Vec::new())];
    for (i, line) in lines.iter().enumerate() {
        if page_marker(line) {
            pages.push((Some(i), Vec::new()));
        } else {
            pages.last_mut().unwrap().1.push(i);
        }
    }
    let page_count = pages.iter().filter(|(m, _)| m.is_some()).count();
    if page_count < 3 {
        return text.to_string();
    }
    let edge_lines = |content: &Vec<usize>| -> Vec<usize> {
        let nonblank: Vec<usize> = content.iter().copied().filter(|&i| !lines[i].trim().is_empty()).collect();
        let mut edges: Vec<usize> = nonblank.iter().copied().take(EDGE_HEAD).collect();
        let tail_start = nonblank.len().saturating_sub(EDGE_TAIL).max(edges.len().min(nonblank.len()));
        edges.extend(nonblank[tail_start..].iter().copied());
        edges
    };
    let mut seen_on: HashMap<String, HashSet<usize>> = HashMap::new();
    for (page_index, (_, content)) in pages.iter().enumerate() {
        for i in edge_lines(content) {
            let line = lines[i].trim();
            if line.chars().count() > 160 {
                continue;
            }
            let key = boilerplate_key(line);
            if !key.is_empty() {
                seen_on.entry(key).or_default().insert(page_index);
            }
        }
    }
    let threshold = 3usize.max(page_count / 20);
    let boilerplate: HashSet<String> = seen_on
        .into_iter()
        .filter(|(_, pages)| pages.len() >= threshold)
        .map(|(key, _)| key)
        .collect();

    let mut drop: HashSet<usize> = HashSet::new();
    for (_, content) in &pages {
        for i in edge_lines(content) {
            let line = lines[i].trim();
            if is_page_number(line) || (line.chars().count() <= 160 && boilerplate.contains(&boilerplate_key(line))) {
                drop.insert(i);
            }
        }
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut last_content: Option<String> = None;
    let mut joining = false;
    for (i, line) in lines.iter().enumerate() {
        if drop.contains(&i) {
            continue;
        }
        if page_marker(line) {
            // Continue the paragraph across the break when the last line
            // does not end a sentence: drop the blank lines around the marker.
            joining = last_content.as_deref().is_some_and(|l| !ends_sentence(l));
            while joining && out.last().is_some_and(|l| l.trim().is_empty()) {
                out.pop();
            }
            if !joining && !out.last().is_some_and(|l| l.trim().is_empty()) && !out.is_empty() {
                out.push(String::new());
            }
            out.push(line.trim().to_string());
            if !joining {
                out.push(String::new());
            }
            continue;
        }
        if line.trim().is_empty() {
            if joining {
                continue;
            }
            if out.last().is_some_and(|l| l.trim().is_empty()) {
                continue;
            }
            out.push(String::new());
            continue;
        }
        joining = false;
        last_content = Some(line.to_string());
        out.push(line.to_string());
    }
    let mut joined = out.join("\n");
    joined.push('\n');
    joined
}

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "as", "at", "by", "for", "from", "in", "into", "of", "on", "or", "the", "to", "with", "vs",
];

/// Share of non-stopword words that start with a capital letter or digit.
fn title_case_ratio(words: &[&str]) -> f64 {
    let content: Vec<&&str> = words
        .iter()
        .filter(|w| !STOPWORDS.contains(&w.to_lowercase().trim_matches(|c: char| !c.is_alphanumeric())))
        .collect();
    if content.is_empty() {
        return 0.0;
    }
    let capital = content
        .iter()
        .filter(|w| w.chars().find(|c| c.is_alphanumeric()).is_some_and(|c| c.is_uppercase() || c.is_ascii_digit()))
        .count();
    capital as f64 / content.len() as f64
}

fn is_all_caps(text: &str) -> bool {
    let letters: Vec<char> = text.chars().filter(|c| c.is_alphabetic()).collect();
    letters.len() >= 4 && letters.iter().all(|c| !c.is_lowercase())
}

const DIVISION_WORDS: &[&str] = &[
    "unit", "chapter", "part", "article", "section", "schedule", "annexure", "annex", "appendix", "module", "book",
];

/// Heading level for a plain-text line that looks like a section title.
fn plain_heading_level(line: &str, has_numbered: bool) -> Option<usize> {
    let t = line.trim();
    let chars = t.chars().count();
    if !(3..=90).contains(&chars) || t.starts_with('|') || t.starts_with('#') || t.starts_with(['-', '*', '•', '\u{f0b7}', '>']) {
        return None;
    }
    if t.ends_with(['.', ',', ';', '?', '!', ':']) && !t.ends_with("...") {
        // "1. INTRODUCTION." is rare; full sentences are common.
        return None;
    }
    let words: Vec<&str> = t.split_whitespace().collect();
    let first = words.first()?;
    // Table-of-contents entries end with a page number or range: "1.7 Late Vedic Period 22".
    if words.len() >= 3 {
        let last = words[words.len() - 1];
        if last.split(['-', '–']).all(|part| !part.is_empty() && part.len() <= 4 && part.chars().all(|c| c.is_ascii_digit())) {
            return None;
        }
    }
    // UNIT 3 / CHAPTER IV / ARTICLE 12 – Title
    let first_lower = first.to_lowercase();
    if DIVISION_WORDS.contains(&first_lower.as_str()) && words.len() <= 12 {
        let number = words.get(1).map(|w| w.trim_matches(|c: char| !c.is_alphanumeric())).unwrap_or("");
        let numeric = !number.is_empty()
            && (number.chars().all(|c| c.is_ascii_digit())
                || number.chars().all(|c| "IVXLCivxlc".contains(c)));
        if numeric && (first.chars().next().is_some_and(char::is_uppercase)) {
            return Some(1);
        }
    }
    // 1.7.1 Settlement Patterns / 2. GRANT OF PLATFORM
    let number = first.trim_end_matches('.');
    let parts: Vec<&str> = number.split('.').collect();
    let numbered = !number.is_empty()
        && parts.len() <= 5
        && parts.iter().all(|p| !p.is_empty() && p.len() <= 3 && p.chars().all(|c| c.is_ascii_digit()));
    if numbered && words.len() >= 2 && words.len() <= 11 {
        let rest = &words[1..];
        let rest_text = rest.join(" ");
        let caps = is_all_caps(&rest_text);
        let title = title_case_ratio(rest) >= 0.6;
        let starts_upper = rest[0].chars().next().is_some_and(|c| c.is_uppercase());
        // "5. Brahmacharya" in a list is not a section: single numbers need
        // an ALL-CAPS title ("2. GRANT OF PLATFORM AND SERVICES").
        if starts_upper && (caps || (title && parts.len() >= 2)) {
            return Some((parts.len() + 1).min(4));
        }
        return None;
    }
    // Short ALL-CAPS lines: CHECK YOUR PROGRESS, TERMINATION
    if words.len() <= 8 && is_all_caps(t) && t.chars().filter(|c| c.is_alphabetic()).count() >= 5 {
        return Some(if has_numbered { 4 } else { 2 });
    }
    None
}

fn markdown_heading_count(text: &str) -> usize {
    text.lines()
        .filter(|line| {
            let t = line.trim_start();
            let hashes = t.chars().take_while(|c| *c == '#').count();
            (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') && !page_marker(line)
        })
        .count()
}

/// Turn plain-text section titles into Markdown headings. Used only for text
/// that has almost no Markdown headings (PDF extractions).
pub fn promote_headings(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let has_numbered = lines.iter().any(|l| plain_heading_level(l, false).is_some_and(|lvl| lvl >= 2)
        && l.trim().chars().next().is_some_and(|c| c.is_ascii_digit()));
    let mut out = String::with_capacity(text.len() + 256);
    let mut in_fence = false;
    let mut skip_until = 0usize;
    for (i, line) in lines.iter().enumerate() {
        if i < skip_until {
            continue;
        }
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
        let level = if in_fence { None } else { plain_heading_level(line, has_numbered) };
        // A title is followed by text, not by a lowercase continuation of
        // the same sentence.
        let continues = lines
            .get(i + 1)
            .map(|next| next.trim_start().chars().next().is_some_and(|c| c.is_lowercase()))
            .unwrap_or(false);
        match level {
            Some(level) if !continues => {
                // A title wrapped onto the next line: "UNIT 1 INTRODUCTION TO" + "ANCIENT INDIA".
                let mut title = line.trim().to_string();
                let caps_title = is_all_caps(&title);
                let mut next = i + 1;
                while next < lines.len() && lines[next].trim().is_empty() && next < i + 3 {
                    next += 1;
                }
                let last_word = title.split_whitespace().last().unwrap_or("").to_lowercase();
                if let Some(follow) = lines.get(next) {
                    let follow = follow.trim();
                    let short = (1..=6).contains(&follow.split_whitespace().count()) && follow.chars().count() <= 60;
                    let same_style = if caps_title { is_all_caps(follow) } else { follow.chars().next().is_some_and(char::is_uppercase) };
                    let dangling = STOPWORDS.contains(&last_word.as_str());
                    if dangling && short && same_style && !follow.ends_with(['.', ',', ';', ':', '?']) {
                        title.push(' ');
                        title.push_str(follow);
                        skip_until = next + 1;
                    }
                }
                if !out.is_empty() && !out.ends_with("\n\n") {
                    out.push('\n');
                }
                out.push_str(&"#".repeat(level));
                out.push(' ');
                out.push_str(&title);
                out.push('\n');
            }
            _ => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// Full preparation applied before chunking.
pub fn prepare_text(text: &str) -> String {
    let body = strip_frontmatter(text);
    let cleaned = clean_pages(body);
    if markdown_heading_count(&cleaned) < 3 {
        promote_headings(&cleaned)
    } else {
        cleaned
    }
}

/// Merge passages shorter than `SMALL_CHUNK_CHARS` into a neighbour with the
/// same heading path (page-break remnants, split leftovers). Passages from
/// different sections are never merged, so section-level history stays exact.
pub fn merge_small_chunks(chunks: Vec<SourceChunk>, max_chars: usize) -> Vec<SourceChunk> {
    let mut out: Vec<SourceChunk> = Vec::with_capacity(chunks.len());
    let mut pending: Option<SourceChunk> = None;
    for mut chunk in chunks {
        if let Some(small) = pending.take() {
            if small.heading_path == chunk.heading_path
                && small.content.chars().count() + chunk.content.chars().count() + 1 <= max_chars
            {
                chunk.content = format!("{}\n{}", small.content, chunk.content);
                chunk.page_start = small.page_start.or(chunk.page_start);
            } else {
                out.push(small);
            }
        }
        let size = chunk.content.chars().count();
        if size < SMALL_CHUNK_CHARS {
            if let Some(prev) = out.last_mut() {
                if prev.heading_path == chunk.heading_path && prev.content.chars().count() + size + 1 <= max_chars {
                    prev.content.push('\n');
                    prev.content.push_str(&chunk.content);
                    prev.page_end = chunk.page_end.or(prev.page_end);
                    continue;
                }
            }
            pending = Some(chunk);
            continue;
        }
        out.push(chunk);
    }
    if let Some(small) = pending {
        out.push(small);
    }
    for (index, chunk) in out.iter_mut().enumerate() {
        chunk.index = index;
    }
    out
}

/// 5-word shingles of normalized text (lowercase alphanumeric words).
pub fn shingles(text: &str) -> HashSet<u64> {
    use std::hash::{Hash, Hasher};
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect();
    let mut out = HashSet::new();
    if words.len() < 5 {
        if !words.is_empty() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            words.hash(&mut h);
            out.insert(h.finish());
        }
        return out;
    }
    for window in words.windows(5) {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        window.hash(&mut h);
        out.insert(h.finish());
    }
    out
}

/// Share of `text`'s shingles present in `pool`.
pub fn coverage(text: &str, pool: &HashSet<u64>) -> f64 {
    let own = shingles(text);
    if own.is_empty() {
        return 1.0;
    }
    own.iter().filter(|s| pool.contains(s)).count() as f64 / own.len() as f64
}

/// Same content re-split: at least this share of shingles is shared.
pub const RECHUNK_SAME_CONTENT: f64 = 0.8;

#[cfg(test)]
mod tests {
    use super::*;

    fn page(n: usize, body: &str, even: bool) -> String {
        let header = if even {
            format!("{} Self-Instructional Material\nIntroduction to\nAncient India\nNOTES\n", 20 + n)
        } else {
            format!("Introduction to\nAncient India\nNOTES\nSelf-Instructional Material {}\n", 20 + n)
        };
        format!("## Page {n}\n\n{header}{body}\n\n")
    }

    #[test]
    fn frontmatter_is_removed() {
        assert_eq!(strip_frontmatter("---\ntype: entity\ntags: [a]\n---\n# Title\nBody"), "# Title\nBody");
        assert_eq!(strip_frontmatter("# No frontmatter"), "# No frontmatter");
        assert_eq!(strip_frontmatter("---\nunterminated"), "---\nunterminated");
    }

    #[test]
    fn running_headers_and_page_numbers_are_removed() {
        let mut text = String::new();
        for n in 1..=6 {
            let body = ["Alpha starts the story.", "Bravo continues it.", "Charlie adds detail.", "Delta changes course.", "Echo returns home.", "Foxtrot ends it."][n - 1];
            text.push_str(&page(n, &format!("{body}\n{n}"), n % 2 == 0));
        }
        let cleaned = clean_pages(&text);
        assert!(!cleaned.contains("Self-Instructional"), "{cleaned}");
        assert!(!cleaned.contains("NOTES"));
        assert!(!cleaned.contains("Ancient India"));
        assert!(cleaned.contains("Charlie adds detail."));
        assert!(cleaned.contains("## Page 3"));
        assert!(!cleaned.lines().any(|l| l.trim() == "3"));
    }

    #[test]
    fn sentence_across_page_break_stays_in_one_paragraph() {
        let mut text = String::new();
        text.push_str(&page(1, "Intro.", false));
        text.push_str(&page(2, "The Aryans moved eastward probably", true));
        text.push_str(&page(3, "because of an increase in population.", false));
        text.push_str(&page(4, "End.", true));
        let cleaned = clean_pages(&text);
        let idx = cleaned.find("probably").unwrap();
        let tail = &cleaned[idx..cleaned.find("because").unwrap()];
        assert!(!tail.contains("\n\n"), "paragraph broken: {tail:?}");
    }

    #[test]
    fn plain_titles_become_headings() {
        let text = "UNIT 1 INTRODUCTION TO ANCIENT INDIA\nSome text here.\n1.7 LATE VEDIC PERIOD\nThe history of the later period.\n\
1.7.1 Settlement Patterns\nAs mentioned earlier, the Aryans moved.\n3. How were the cities divided?\n\
2.1 Subject to the Customer’s compliance with the terms of this Agreement and the Policies,\n\
2. GRANT OF PLATFORM AND SERVICES\nText.\nCHECK YOUR PROGRESS\nQuestions.\n\
1.7.2 The Company shall indemnify\nthe customer against claims.\nFig. 1.10 Later Vedic Civilizations\n";
        let out = promote_headings(text);
        assert!(out.contains("# UNIT 1 INTRODUCTION TO ANCIENT INDIA\n"), "{out}");
        assert!(out.contains("### 1.7 LATE VEDIC PERIOD\n"), "{out}");
        assert!(out.contains("#### 1.7.1 Settlement Patterns\n"));
        assert!(out.contains("## 2. GRANT OF PLATFORM AND SERVICES\n"));
        assert!(out.contains("#### CHECK YOUR PROGRESS\n"));
        assert!(out.contains("\n3. How were the cities divided?\n"));
        assert!(out.contains("\n2.1 Subject to"));
        assert!(!out.contains("# 1.7.2 The Company"));
        assert!(!out.contains("# Fig."));
    }

    #[test]
    fn wrapped_titles_join_and_contents_lines_are_skipped() {
        let out = promote_headings("UNIT 1 INTRODUCTION TO\n\nANCIENT INDIA\nStructure\n1.10 Mauryan Administration 25\nUNIT 2 KUSHANAS EMPIRE 67-113\nText.\n");
        assert!(out.contains("# UNIT 1 INTRODUCTION TO ANCIENT INDIA\n"), "{out}");
        assert!(!out.contains("# ANCIENT INDIA"));
        assert!(!out.contains("# 1.10 Mauryan"));
        assert!(!out.contains("# UNIT 2"));
    }

    #[test]
    fn documents_with_markdown_headings_are_left_alone() {
        let text = "# A\ntext\n## B\nTERMINATION\n## C\n1.2 Some Title\n";
        assert_eq!(prepare_text(text), text);
    }

    fn chunk(index: usize, path: &str, content: &str) -> SourceChunk {
        SourceChunk { index, heading_path: path.into(), page_start: Some(index as i32), page_end: Some(index as i32), content: content.into() }
    }

    #[test]
    fn small_chunks_merge_only_within_a_section() {
        let long = "x".repeat(400);
        let merged = merge_small_chunks(
            vec![
                chunk(0, "A", &long),
                chunk(1, "A", "tail of A"),
                chunk(2, "B", "tiny B section"),
                chunk(3, "C", "lead of C"),
                chunk(4, "C", &long),
            ],
            2_000,
        );
        let paths: Vec<&str> = merged.iter().map(|c| c.heading_path.as_str()).collect();
        assert_eq!(paths, vec!["A", "B", "C"]);
        assert!(merged[0].content.ends_with("tail of A"));
        assert_eq!(merged[1].content, "tiny B section");
        assert!(merged[2].content.starts_with("lead of C"));
        assert_eq!(merged[2].page_start, Some(3));
        assert_eq!(merged.iter().map(|c| c.index).collect::<Vec<_>>(), vec![0, 1, 2]);
    }

    #[test]
    fn coverage_detects_same_content_resplit() {
        let a = "the quick brown fox jumps over the lazy dog near the river bank today";
        let pool = shingles(&format!("intro words here {a} and more words after"));
        assert!(coverage(a, &pool) > 0.99);
        assert!(coverage("completely different words appear in this new revision text", &pool) < 0.2);
    }
}

/// Diagnostic: `CHUNK_PREVIEW_FILE=path cargo test --lib chunk_preview -- --ignored --nocapture`
/// prints passage statistics for an extracted text file.
#[cfg(test)]
mod preview {
    #[test]
    #[ignore]
    fn chunk_preview() {
        let Ok(path) = std::env::var("CHUNK_PREVIEW_FILE") else { return };
        for path in path.split(';') {
            let text = std::fs::read_to_string(path).unwrap();
            let chunks = crate::commands::source_index::chunk_source_text(&text);
            let n = chunks.len().max(1);
            let no_heading = chunks.iter().filter(|c| c.heading_path.is_empty()).count();
            let tiny = chunks.iter().filter(|c| c.content.chars().count() < super::SMALL_CHUNK_CHARS).count();
            let boiler = chunks.iter().filter(|c| c.content.contains("Self-Instructional") || c.content.contains("Docusign Envelope")).count();
            println!("\n== {path}\n{} passages, {}% without heading, {tiny} under 200 chars, {boiler} with page boilerplate", chunks.len(), no_heading * 100 / n);
            let mut seen = std::collections::BTreeSet::new();
            for c in &chunks {
                if seen.insert(c.heading_path.clone()) && seen.len() <= 14 {
                    println!("H [{}] p.{:?} {}", c.index, c.page_start, c.heading_path);
                }
                if c.content.chars().count() < super::SMALL_CHUNK_CHARS {
                    println!("T [{}] {:?}", c.index, c.content.chars().take(100).collect::<String>());
                }
            }
        }
    }
}
