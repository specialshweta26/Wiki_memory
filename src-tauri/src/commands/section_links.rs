//! Section-level links between document versions.
//!
//! An update rarely restates a whole document: "5. Updated Shipping
//! Threshold" replaces the baseline's "6. Shipping Charges", while other
//! baseline sections stay in force. Sections of the current version are
//! matched to sections of each older version by content (mean passage
//! embedding) and heading words. A link is either `replaces` or `confirms`
//! (the update says the section is unchanged).
//!
//! Retrieval uses the links to label passages exactly ("§6 Shipping Charges —
//! replaced by Update §5 from 2026-12-01" / "still in force") and to fetch the
//! replacing section whenever a replaced one is retrieved.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;
use tokio_postgres::Client;

use crate::commands::doc_versions::DocVersion;

const LINK_THRESHOLD: f64 = 0.52;
const LINK_MARGIN: f64 = 0.03;
const CONTENT_WEIGHT: f64 = 0.75;
/// Bump when matching or classification changes, so stored links refresh.
const LINK_LOGIC_VERSION: &str = "2";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_section_links (
    project_key    text        NOT NULL,
    newer_source   text        NOT NULL,
    newer_section  text        NOT NULL,
    older_source   text        NOT NULL,
    older_section  text        NOT NULL,
    relation       text        NOT NULL,
    score          real        NOT NULL,
    signature      text        NOT NULL,
    created_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, newer_source, newer_section, older_source)
);
"#;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SectionLink {
    pub newer_source: String,
    pub newer_section: String,
    pub older_source: String,
    pub older_section: String,
    /// `replaces` or `confirms`.
    pub relation: String,
    pub score: f64,
}

const HEADING_STOPWORDS: &[&str] = &[
    "updated", "update", "new", "revised", "revision", "changes", "change", "changed", "unchanged", "amended",
    "the", "and", "for", "with", "policy", "explicit", "confirmation",
];

fn heading_tokens(heading: &str) -> BTreeSet<String> {
    heading
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2 && !HEADING_STOPWORDS.contains(w) && !w.chars().all(|c| c.is_ascii_digit()))
        .map(str::to_string)
        .collect()
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    let union = a.union(b).count();
    if union == 0 {
        0.0
    } else {
        a.intersection(b).count() as f64 / union as f64
    }
}

fn parse_vector(text: &str) -> Vec<f32> {
    text.trim_matches(['[', ']'])
        .split(',')
        .filter_map(|v| v.trim().parse::<f32>().ok())
        .collect()
}

fn normalized_mean(vectors: &[Vec<f32>]) -> Vec<f32> {
    let dims = vectors.first().map(Vec::len).unwrap_or(0);
    let mut mean = vec![0f32; dims];
    for vector in vectors.iter().filter(|v| v.len() == dims) {
        for (m, x) in mean.iter_mut().zip(vector) {
            *m += x;
        }
    }
    let norm = mean.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    mean.into_iter().map(|x| x / norm).collect()
}

fn cosine(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    a.iter().zip(b).map(|(x, y)| (*x as f64) * (*y as f64)).sum()
}

/// A newer section that says it leaves the older one unchanged. The heading
/// decides when it says so; body text only counts when the heading does not
/// announce a change and the text does not replace anything ("…exclusions
/// remain unchanged" inside an updated section is still a replacement).
fn is_confirmation(heading: &str, text: &str) -> bool {
    let heading = heading.to_lowercase();
    if heading.contains("unchanged") || heading.contains("no change") {
        return true;
    }
    let announces_change = ["updated", "update", "new ", "revised", "change", "amended"]
        .iter()
        .any(|word| heading.contains(word));
    let body = text.to_lowercase();
    !announces_change
        && (body.contains("remains unchanged") || body.contains("remain unchanged") || body.contains("no changes"))
        && !body.contains("replac")
}

struct Section {
    heading: String,
    vector: Vec<f32>,
    text: String,
}

async fn load_sections(client: &Client, key: &str, source: &str) -> Result<Vec<Section>, String> {
    let rows = client
        .query(
            "SELECT heading_path, embedding::text, content FROM llmwiki_source_chunks \
             WHERE project_key = $1 AND source_path = $2 AND kind = 'text' ORDER BY chunk_index",
            &[&key, &source],
        )
        .await
        .map_err(|err| format!("section load failed: {err}"))?;
    let mut grouped: BTreeMap<String, (Vec<Vec<f32>>, String, usize)> = BTreeMap::new();
    for (order, row) in rows.iter().enumerate() {
        let heading: String = row.get(0);
        let entry = grouped.entry(heading).or_insert_with(|| (Vec::new(), String::new(), order));
        entry.0.push(parse_vector(&row.get::<_, String>(1)));
        if entry.1.len() < 800 {
            entry.1.push_str(&row.get::<_, String>(2));
        }
    }
    let mut sections: Vec<(usize, Section)> = grouped
        .into_iter()
        .map(|(heading, (vectors, text, order))| (order, Section { heading, vector: normalized_mean(&vectors), text }))
        .collect();
    sections.sort_by_key(|(order, _)| *order);
    Ok(sections.into_iter().map(|(_, s)| s).collect())
}

/// Best older section for each newer section, when the match is clear.
fn match_sections(newer: &[Section], older: &[Section]) -> Vec<(usize, usize, f64)> {
    let mut links = Vec::new();
    for (ni, n) in newer.iter().enumerate() {
        let n_words = heading_tokens(&n.heading);
        let mut scored: Vec<(usize, f64)> = older
            .iter()
            .enumerate()
            .map(|(oi, o)| {
                let score = CONTENT_WEIGHT * cosine(&n.vector, &o.vector)
                    + (1.0 - CONTENT_WEIGHT) * jaccard(&n_words, &heading_tokens(&o.heading));
                (oi, score)
            })
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let Some(&(best, score)) = scored.first() else {
            continue;
        };
        let runner_up = scored.get(1).map(|(_, s)| *s).unwrap_or(0.0);
        if score >= LINK_THRESHOLD && score - runner_up >= LINK_MARGIN {
            links.push((ni, best, score));
        }
    }
    links
}

/// Section links for a project, recomputed for any version pair whose
/// documents changed since the links were stored.
pub async fn project_links(
    client: &Client,
    key: &str,
    versions: &HashMap<String, DocVersion>,
) -> Result<Vec<SectionLink>, String> {
    crate::commands::source_index::ensure_once(&client, "section_links", SCHEMA_SQL)
        .await
        .map_err(|err| format!("section link schema failed: {err}"))?;
    let hashes: HashMap<String, String> = client
        .query(
            "SELECT source_path, content_hash FROM llmwiki_source_documents WHERE project_key = $1",
            &[&key],
        )
        .await
        .map_err(|err| format!("section link lookup failed: {err}"))?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let mut all = Vec::new();
    for (newer, doc) in versions.iter().filter(|(_, d)| d.status == "current") {
        for (older, _) in versions
            .iter()
            .filter(|(_, d)| d.status == "superseded" && d.superseded_by.as_deref() == Some(newer.as_str()))
            .filter(|(_, d)| d.family == doc.family)
        {
            let signature = format!(
                "{LINK_LOGIC_VERSION}|{}|{}",
                hashes.get(newer).cloned().unwrap_or_default(),
                hashes.get(older).cloned().unwrap_or_default()
            );
            let stored = client
                .query(
                    "SELECT newer_section, older_section, relation, score, signature FROM llmwiki_section_links \
                     WHERE project_key = $1 AND newer_source = $2 AND older_source = $3",
                    &[&key, newer, older],
                )
                .await
                .map_err(|err| format!("section link read failed: {err}"))?;
            let fresh = !stored.is_empty() && stored.iter().all(|row| row.get::<_, String>(4) == signature);
            if fresh {
                all.extend(stored.into_iter().filter(|row| row.get::<_, String>(2) != "none").map(|row| SectionLink {
                    newer_source: newer.clone(),
                    newer_section: row.get(0),
                    older_source: older.clone(),
                    older_section: row.get(1),
                    relation: row.get(2),
                    score: row.get::<_, f32>(3) as f64,
                }));
                continue;
            }
            let newer_sections = load_sections(client, key, newer).await?;
            let older_sections = load_sections(client, key, older).await?;
            let matches = match_sections(&newer_sections, &older_sections);
            client
                .execute(
                    "DELETE FROM llmwiki_section_links WHERE project_key = $1 AND newer_source = $2 AND older_source = $3",
                    &[&key, newer, older],
                )
                .await
                .map_err(|err| format!("section link reset failed: {err}"))?;
            let mut stored_any = false;
            for (ni, oi, score) in matches {
                let n = &newer_sections[ni];
                let relation = if is_confirmation(&n.heading, &n.text) { "confirms" } else { "replaces" };
                client
                    .execute(
                        "INSERT INTO llmwiki_section_links (project_key, newer_source, newer_section, older_source, older_section, relation, score, signature) \
                         VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING",
                        &[&key, newer, &n.heading, older, &older_sections[oi].heading, &relation, &(score as f32), &signature],
                    )
                    .await
                    .map_err(|err| format!("section link write failed: {err}"))?;
                stored_any = true;
                all.push(SectionLink {
                    newer_source: newer.clone(),
                    newer_section: n.heading.clone(),
                    older_source: older.clone(),
                    older_section: older_sections[oi].heading.clone(),
                    relation: relation.to_string(),
                    score,
                });
            }
            if !stored_any {
                // Remember that this pair was examined and has no clear links.
                client
                    .execute(
                        "INSERT INTO llmwiki_section_links (project_key, newer_source, newer_section, older_source, older_section, relation, score, signature) \
                         VALUES ($1,$2,'',$3,'','none',0,$4) ON CONFLICT DO NOTHING",
                        &[&key, newer, older, &signature],
                    )
                    .await
                    .map_err(|err| format!("section link write failed: {err}"))?;
            }
        }
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(heading: &str, vector: Vec<f32>) -> Section {
        Section { heading: heading.to_string(), vector: normalized_mean(&[vector]), text: String::new() }
    }

    #[test]
    fn sections_match_by_content_and_heading() {
        let older = vec![
            section("2. Order Dispatch", vec![1.0, 0.1, 0.0]),
            section("6. Shipping Charges", vec![0.0, 1.0, 0.1]),
            section("5. Warranty and Repair", vec![0.1, 0.0, 1.0]),
        ];
        let newer = vec![
            section("2. Updated Order Processing Cut-off", vec![0.9, 0.2, 0.0]),
            section("5. Updated Shipping Threshold", vec![0.1, 0.95, 0.1]),
        ];
        let links = match_sections(&newer, &older);
        assert_eq!(links.iter().map(|(n, o, _)| (*n, *o)).collect::<Vec<_>>(), vec![(0, 0), (1, 1)]);
    }

    #[test]
    fn ambiguous_matches_are_not_linked() {
        let older = vec![section("A", vec![1.0, 0.0]), section("B", vec![1.0, 0.01])];
        let newer = vec![section("C", vec![1.0, 0.005])];
        assert!(match_sections(&newer, &older).is_empty());
    }

    #[test]
    fn confirmations_are_detected() {
        assert!(is_confirmation("6. Unchanged Warranty Policy — Explicit Confirmation", ""));
        assert!(is_confirmation("Warranty", "The warranty policy remains unchanged."));
        assert!(!is_confirmation("5. Updated Shipping Threshold", "Free shipping applies from Rs 1999."));
        assert!(!is_confirmation(
            "3. Updated Returns and Refund Timeline",
            "The return window is 21 days, replacing 30 days. Clearance-item exclusions remain unchanged."
        ));
        assert!(!is_confirmation("Returns", "The window is 21 days, replacing the prior 30 days; exclusions remain unchanged."));
        assert_eq!(parse_vector("[0.5,-1,2.25]"), vec![0.5, -1.0, 2.25]);
    }
}
