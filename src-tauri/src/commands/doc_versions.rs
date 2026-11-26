//! Document versions: which source documents are versions of one another,
//! and which version is in effect.
//!
//! Policy and knowledge-base documents are often imported as a baseline plus
//! later updates ("Version: 2.0 | Effective: 1 December 2026 … supersedes the
//! Baseline"). Retrieval must not mix them blindly: passages are labelled with
//! their version and effective date, the current version is always retrieved
//! alongside a superseded one, and the model is told which governs.
//!
//! Detection needs no LLM and no re-indexing: version fields come from the
//! document's opening passage, and documents are grouped into a family by file
//! name with version words removed.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use tokio_postgres::Client;

const HEADER_CHARS: usize = 4_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocVersion {
    pub family: String,
    pub version: Option<String>,
    /// ISO date (YYYY-MM-DD) the document takes effect, or its approval /
    /// publication date when no effective date is stated.
    pub effective: Option<String>,
    /// The document states that it supersedes or replaces another.
    pub declares_supersede: bool,
    /// `effective` is a stated effective date rather than a publication date.
    #[serde(default)]
    pub explicit_effective: bool,
    /// `current` (newest in its family), `superseded`, or `single`.
    pub status: String,
    pub superseded_by: Option<String>,
}

impl DocVersion {
    /// Short label for passage titles, e.g. "v2.0, effective 2026-12-01, current".
    pub fn label(&self) -> Option<String> {
        if self.status == "single" {
            return None;
        }
        let mut parts = Vec::new();
        if let Some(version) = &self.version {
            parts.push(format!("v{}", version.trim_start_matches(['v', 'V'])));
        }
        if let Some(date) = &self.effective {
            parts.push(if self.explicit_effective { format!("effective {date}") } else { format!("dated {date}") });
        }
        match (self.status.as_str(), &self.superseded_by) {
            ("superseded", Some(by)) => parts.push(format!("superseded by {}", file_name(by))),
            ("superseded", None) => parts.push("superseded".to_string()),
            ("current", _) => parts.push("current version".to_string()),
            _ => {}
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

const VERSION_WORDS: &[&str] = &[
    "baseline", "base", "original", "update", "updated", "updates", "revised", "revision", "rev", "final",
    "draft", "new", "old", "latest", "current", "approved", "amended", "amendment", "copy", "v", "version",
    "edition", "ed",
];

/// Family key: file name without extension, version words, version numbers
/// and dates. "Northstar_Wiki_Knowledge_Baseline.docx" and
/// "Northstar_Wiki_Knowledge_Update.docx" share "northstar wiki knowledge".
pub fn family_key(path: &str) -> String {
    let name = file_name(path);
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name).to_lowercase();
    let words: Vec<String> = stem
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter(|w| !VERSION_WORDS.contains(w))
        // v2, v2.1 split into "v2" or digits; drop pure numbers and vN tokens.
        .filter(|w| !w.chars().all(|c| c.is_ascii_digit()))
        .filter(|w| !(w.starts_with('v') && w[1..].chars().all(|c| c.is_ascii_digit()) && w.len() > 1))
        .map(str::to_string)
        .collect();
    words.join(" ")
}

const MONTHS: &[&str] = &[
    "january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november",
    "december",
];

fn month_number(word: &str) -> Option<u32> {
    let lower = word.to_lowercase();
    let lower = lower.trim_end_matches('.');
    MONTHS
        .iter()
        .position(|m| *m == lower || (lower.len() >= 3 && m.starts_with(lower)))
        .map(|i| i as u32 + 1)
}

/// Parse common written dates: "1 December 2026", "December 1, 2026",
/// "Dec 1 2026", "2026-12-01". Returns ISO `YYYY-MM-DD`.
pub fn parse_date(text: &str) -> Option<String> {
    let cleaned: String = text.chars().map(|c| if c == ',' { ' ' } else { c }).collect();
    let tokens: Vec<&str> = cleaned
        .split_whitespace()
        .take(8)
        .map(|t| t.trim_matches(|c: char| matches!(c, '.' | ';' | ')' | '(' | '"' | '*')))
        .collect();
    // ISO first.
    for token in &tokens {
        let parts: Vec<&str> = token.split('-').collect();
        if parts.len() == 3 && parts[0].len() == 4 {
            if let (Ok(y), Ok(m), Ok(d)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>(), parts[2].parse::<u32>()) {
                if (1..=12).contains(&m) && (1..=31).contains(&d) {
                    return Some(format!("{y:04}-{m:02}-{d:02}"));
                }
            }
        }
    }
    for window in tokens.windows(3) {
        let day = |s: &str| {
            s.trim_end_matches(|c: char| c.is_ascii_alphabetic())
                .parse::<u32>()
                .ok()
                .filter(|d| (1..=31).contains(d))
        };
        let year = |s: &str| s.parse::<u32>().ok().filter(|y| (1900..=2200).contains(y));
        // 1 December 2026
        if let (Some(d), Some(m), Some(y)) = (day(window[0]), month_number(window[1]), year(window[2])) {
            return Some(format!("{y:04}-{m:02}-{d:02}"));
        }
        // December 1 2026
        if let (Some(m), Some(d), Some(y)) = (month_number(window[0]), day(window[1]), year(window[2])) {
            return Some(format!("{y:04}-{m:02}-{d:02}"));
        }
    }
    None
}

/// Version fields from a document's opening text: labelled `Version:`,
/// `Effective:`, `Approved:`, `Published:`, `Date:` values (separated by
/// new lines or `|`), and whether it declares that it supersedes another.
pub fn parse_header(text: &str) -> (Option<String>, Option<String>, bool) {
    let (version, date, declares, _) = parse_header_detail(text);
    (version, date, declares)
}

/// Like `parse_header`, also reporting whether the date is an explicit
/// effective date (as opposed to an approval or publication date).
pub fn parse_header_detail(text: &str) -> (Option<String>, Option<String>, bool, bool) {
    let mut explicit_effective = false;
    let head: String = text.chars().take(HEADER_CHARS).collect();
    let mut version = None;
    let mut dates: BTreeMap<u8, String> = BTreeMap::new();
    for segment in head.split(['\n', '|']) {
        let segment = segment.replace("**", "");
        let Some((label, value)) = segment.split_once(':') else {
            continue;
        };
        // The label may follow a title on the same line ("Policy (Baseline)
        // Version: 1.0"), so match on its last words.
        let label = label.trim().to_lowercase();
        let value = value.trim();
        let ends = |words: &[&str]| words.iter().any(|w| label == *w || label.ends_with(&format!(" {w}")));
        let priority = if ends(&["effective", "effective date", "effective from", "valid from"]) {
            Some(0u8)
        } else if ends(&["approved", "approval date"]) {
            Some(1)
        } else if ends(&["published", "publication date", "issued", "issue date"]) {
            Some(2)
        } else if ends(&["date", "updated", "last updated", "revised"]) {
            Some(3)
        } else {
            None
        };
        if let Some(priority) = priority {
            if let Some(date) = parse_date(value) {
                dates.entry(priority).or_insert(date);
            }
        }
        if version.is_none() && ends(&["version", "document version", "revision", "rev"]) {
            let v: String = value.chars().take_while(|c| c.is_alphanumeric() || *c == '.').collect();
            if !v.is_empty() {
                version = Some(v);
            }
        }
    }
    // "Effective 1 December 2026" without a colon.
    if !dates.contains_key(&0) {
        let lower = head.to_lowercase();
        if let Some(pos) = lower.find("effective ") {
            if let Some(date) = parse_date(&head[pos + "effective ".len()..]) {
                dates.insert(0, date);
            }
        }
    }
    explicit_effective = dates.contains_key(&0);
    let lower = head.to_lowercase();
    let declares = ["supersedes", "superseded", "replaces the", "replacing the", "amends the"]
        .iter()
        .any(|needle| lower.contains(needle));
    (version, dates.into_values().next(), declares, explicit_effective)
}

fn version_number(version: &Option<String>) -> Vec<u32> {
    version
        .as_deref()
        .unwrap_or("")
        .trim_start_matches(['v', 'V'])
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0))
        .collect()
}

/// Assign current/superseded status within each family. Ordering: effective
/// date, then version number, then whether the document declares that it
/// supersedes another, then indexing time.
pub fn assign_status(mut docs: Vec<(String, DocVersion, String)>) -> HashMap<String, DocVersion> {
    let mut families: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, (_, doc, _)) in docs.iter().enumerate() {
        if !doc.family.is_empty() {
            families.entry(doc.family.clone()).or_default().push(i);
        }
    }
    for members in families.values() {
        if members.len() < 2 {
            continue;
        }
        let mut ordered = members.clone();
        ordered.sort_by(|a, b| {
            let (da, db) = (&docs[*a], &docs[*b]);
            (da.1.effective.clone(), version_number(&da.1.version), da.1.declares_supersede, da.2.clone()).cmp(&(
                db.1.effective.clone(),
                version_number(&db.1.version),
                db.1.declares_supersede,
                db.2.clone(),
            ))
        });
        let newest = *ordered.last().unwrap();
        let newest_path = docs[newest].0.clone();
        for &i in &ordered {
            if i == newest {
                docs[i].1.status = "current".to_string();
            } else {
                docs[i].1.status = "superseded".to_string();
                docs[i].1.superseded_by = Some(newest_path.clone());
            }
        }
    }
    docs.into_iter().map(|(path, doc, _)| (path, doc)).collect()
}

fn cache() -> &'static Mutex<HashMap<String, (String, HashMap<String, DocVersion>)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, HashMap<String, DocVersion>)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Version info for every indexed document of a project, cached until the
/// project's set of documents changes.
pub async fn project_versions(client: &Client, key: &str) -> Result<HashMap<String, DocVersion>, String> {
    let rows = client
        .query(
            "SELECT d.source_path, d.content_hash, d.indexed_at::text, \
                    (SELECT c.content FROM llmwiki_source_chunks c WHERE c.project_key = d.project_key \
                       AND c.source_path = d.source_path AND c.kind = 'text' ORDER BY c.chunk_index LIMIT 1) \
             FROM llmwiki_source_documents d WHERE d.project_key = $1",
            &[&key],
        )
        .await
        .map_err(|err| format!("document versions lookup failed: {err}"))?;
    let signature: String = rows
        .iter()
        .map(|row| format!("{}:{}", row.get::<_, String>(0), row.get::<_, String>(1)))
        .collect::<Vec<_>>()
        .join(";");
    if let Ok(map) = cache().lock() {
        if let Some((cached_sig, versions)) = map.get(key) {
            if *cached_sig == signature {
                return Ok(versions.clone());
            }
        }
    }
    let docs: Vec<(String, DocVersion, String)> = rows
        .into_iter()
        .map(|row| {
            let path: String = row.get(0);
            let indexed: String = row.get(2);
            let first: Option<String> = row.get(3);
            let (version, effective, declares, explicit) = parse_header_detail(first.as_deref().unwrap_or(""));
            let doc = DocVersion {
                family: family_key(&path),
                version,
                effective,
                declares_supersede: declares,
                explicit_effective: explicit,
                status: "single".to_string(),
                superseded_by: None,
            };
            (path, doc, indexed)
        })
        .collect();
    let versions = assign_status(docs);
    if let Ok(mut map) = cache().lock() {
        map.insert(key.to_string(), (signature, versions.clone()));
    }
    Ok(versions)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASELINE: &str = "**Northstar Outdoor — Operations Knowledge Base (Baseline)**\n\nDocument type: Internal company wiki | Version: 1.0 | Published: 10 November 2026\n\nPurpose: Treat the information here as current unless a later, approved update explicitly replaces it.";
    const UPDATE: &str = "**Northstar Outdoor — Operations Knowledge Base (Approved Update)**\n\nDocument type: Internal company wiki update | Version: 2.0 | Approved: 24 November 2026 | Effective: 1 December 2026\n\nIMPORTANT: This update supersedes specific facts in the Baseline Operations Knowledge Base (Version 1.0).";

    #[test]
    fn families_ignore_version_words() {
        assert_eq!(family_key("raw/sources/Northstar_Wiki_Knowledge_Baseline.docx"), "northstar wiki knowledge");
        assert_eq!(family_key("raw/sources/Northstar_Wiki_Knowledge_Update.docx"), "northstar wiki knowledge");
        assert_eq!(family_key("raw/sources/Leave Policy v2.1 FINAL.pdf"), "leave policy");
        assert_eq!(family_key("raw/sources/Leave_Policy_2025.pdf"), "leave policy");
        assert_ne!(family_key("raw/sources/History.pdf"), family_key("raw/sources/PRD.docx"));
    }

    #[test]
    fn dates_parse_in_common_formats() {
        assert_eq!(parse_date("1 December 2026").as_deref(), Some("2026-12-01"));
        assert_eq!(parse_date("December 8, 2026").as_deref(), Some("2026-12-08"));
        assert_eq!(parse_date("Dec 1 2026 and more").as_deref(), Some("2026-12-01"));
        assert_eq!(parse_date("2026-11-10").as_deref(), Some("2026-11-10"));
        assert_eq!(parse_date("13th July 2026").as_deref(), Some("2026-07-13"));
        assert!(parse_date("version 2").is_none());
    }

    #[test]
    fn headers_yield_version_effective_date_and_supersede() {
        // "…an approved update explicitly replaces it" does not declare that
        // the baseline itself supersedes anything.
        assert_eq!(parse_header(BASELINE), (Some("1.0".into()), Some("2026-11-10".into()), false));
        assert_eq!(parse_header(UPDATE), (Some("2.0".into()), Some("2026-12-01".into()), true));
        assert_eq!(parse_header("Effective 3 March 2025, the policy changes.").1.as_deref(), Some("2025-03-03"));
        // Fields on the title line, and a date followed by a full stop.
        let inline = parse_header("Northstar Policy (Approved Update) Version: 2.0 | Effective: 1 December 2026. This update supersedes the Baseline.");
        assert_eq!(inline, (Some("2.0".into()), Some("2026-12-01".into()), true));
    }

    #[test]
    fn newest_effective_version_is_current() {
        let doc = |text: &str, path: &str| {
            let (version, effective, declares, explicit) = parse_header_detail(text);
            (
                path.to_string(),
                DocVersion { family: family_key(path), version, effective, declares_supersede: declares, explicit_effective: explicit, status: "single".into(), superseded_by: None },
                "2026-11-25".to_string(),
            )
        };
        let versions = assign_status(vec![
            doc(UPDATE, "raw/sources/Northstar_Wiki_Knowledge_Update.docx"),
            doc(BASELINE, "raw/sources/Northstar_Wiki_Knowledge_Baseline.docx"),
            doc("Version: 2.1", "raw/sources/PRD.docx"),
        ]);
        let update = &versions["raw/sources/Northstar_Wiki_Knowledge_Update.docx"];
        let baseline = &versions["raw/sources/Northstar_Wiki_Knowledge_Baseline.docx"];
        assert_eq!(update.status, "current");
        assert_eq!(baseline.status, "superseded");
        assert_eq!(baseline.superseded_by.as_deref(), Some("raw/sources/Northstar_Wiki_Knowledge_Update.docx"));
        assert_eq!(update.label().as_deref(), Some("v2.0, effective 2026-12-01, current version"));
        assert_eq!(
            baseline.label().as_deref(),
            Some("v1.0, dated 2026-11-10, superseded by Northstar_Wiki_Knowledge_Update.docx")
        );
        assert_eq!(versions["raw/sources/PRD.docx"].status, "single");
        assert!(versions["raw/sources/PRD.docx"].label().is_none());
    }
}
