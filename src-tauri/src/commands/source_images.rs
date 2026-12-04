//! Image passages: figures from source documents as searchable, citable
//! evidence.
//!
//! Each embedded image (PDF, DOCX, PPTX) is described by a vision model — what
//! it shows, plus every legible label, number and table cell copied verbatim —
//! and stored as a passage in the source index (`kind = 'image'`) with its
//! page, the figure caption printed near it ("Fig. 3.2 …"), the section
//! heading, and a link to the image file. Hybrid search then finds figures
//! alongside text, the knowledge graph extracts facts from them, and answers
//! can show the image they used.
//!
//! Descriptions are cached per image hash and model, so re-indexing and
//! repeated images (logos, headers) cost one vision call.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_postgres::Client;
use walkdir::WalkDir;

use crate::agent::provider::{LlmClient, LlmConfig};
use crate::agent::tools::{relative_to_project, safe_project_join, trim_text};
use crate::agent::types::AgentImage;
use crate::commands::extract_images::{extract_office_images, extract_pdf_images, ExtractOptions, ExtractedImage};
use crate::commands::search::SearchEmbeddingConfig;
use crate::commands::source_index::{
    active_client, embed_texts, embedding_usable, ensure_vector_index, project_key, sha256_hex,
    source_rel_for, vector_literal, write_lock_for, project_xact_lock,
};

/// Image passages use chunk indexes above this base so they never collide
/// with text chunk indexes.
pub const IMAGE_CHUNK_BASE: i32 = 1_000_000;
const VISION_CONCURRENCY: usize = 4;
const MAX_DESCRIPTION_CHARS: usize = 3_000;
const FIGURE_DIR: &str = ".llm-wiki/figures";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_image_captions (
    sha256     text        NOT NULL,
    model      text        NOT NULL,
    kind       text        NOT NULL,
    caption    text        NOT NULL,
    ocr_text   text        NOT NULL DEFAULT '',
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (sha256, model)
);
CREATE TABLE IF NOT EXISTS llmwiki_source_images (
    project_key  text        NOT NULL,
    source_path  text        NOT NULL,
    content_hash text        NOT NULL,
    model        text        NOT NULL,
    images       integer     NOT NULL,
    built_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, source_path)
);
"#;

const VISION_SYSTEM: &str = "You describe figures from documents for a search index. Be factual and specific; \
describe only what is visible. Return compact JSON only:\n\
{\"kind\":\"photo|map|chart|table|diagram|illustration|screenshot|logo|decoration|other\",\
\"caption\":\"2-5 sentences: what the figure shows, its subject, regions/series/axes, notable values or trends\",\
\"text\":\"every legible word, label, number and table cell in the image, copied exactly, separated by ' | '\"}\n\
Use kind \"logo\" or \"decoration\" for logos, page ornaments, icons and blank or purely decorative images.";

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct ImageDescription {
    pub kind: String,
    pub caption: String,
    pub text: String,
}

pub(crate) fn parse_description(raw: &str) -> Result<ImageDescription, String> {
    let start = raw.find('{').ok_or("vision model returned no JSON")?;
    let end = raw.rfind('}').ok_or("vision model returned no JSON")?;
    if end <= start {
        return Err("vision model returned no JSON".to_string());
    }
    let value: Value =
        serde_json::from_str(&raw[start..=end]).map_err(|err| format!("vision JSON invalid: {err}"))?;
    let mut description: ImageDescription =
        serde_json::from_value(value).map_err(|err| format!("vision JSON shape invalid: {err}"))?;
    description.kind = description.kind.trim().to_lowercase();
    if description.kind.is_empty() {
        description.kind = "other".to_string();
    }
    description.caption = trim_text(description.caption.trim(), MAX_DESCRIPTION_CHARS);
    description.text = trim_text(description.text.trim(), MAX_DESCRIPTION_CHARS);
    Ok(description)
}

pub(crate) fn is_decorative(description: &ImageDescription) -> bool {
    matches!(description.kind.as_str(), "logo" | "decoration") || description.caption.is_empty()
}

/// A printed figure/map/table caption line near the image ("Fig. 3.2 Extent
/// of Harsha's empire"), taken from the page's text.
pub(crate) fn figure_caption_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| {
            let lower = line.to_lowercase();
            let rest = ["fig.", "fig ", "figure", "map", "table", "chart", "plate", "diagram"]
                .iter()
                .find_map(|prefix| lower.strip_prefix(prefix));
            rest.is_some_and(|rest| rest.trim_start().chars().next().is_some_and(|c| c.is_ascii_digit()))
                && line.chars().count() <= 200
        })
        .map(str::to_string)
        .collect()
}

pub(crate) fn passage_text(page: Option<i32>, figure: Option<&str>, heading: &str, description: &ImageDescription) -> String {
    let mut out = String::from("[Figure");
    if let Some(page) = page {
        out.push_str(&format!(", p. {page}"));
    }
    out.push(']');
    if let Some(figure) = figure {
        out.push(' ');
        out.push_str(figure);
    }
    if !heading.is_empty() {
        out.push_str(&format!("\nSection: {heading}"));
    }
    out.push_str(&format!("\nType: {}\n{}", description.kind, description.caption));
    if !description.text.is_empty() {
        out.push_str(&format!("\nText in the image: {}", description.text));
    }
    out
}

fn extension_for(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => "png",
    }
}

/// Map image hashes to files the ingest pipeline already saved under
/// `wiki/media/`, so answers link the same file the wiki uses.
fn existing_media(project_path: &str) -> BTreeMap<String, String> {
    let root = Path::new(project_path).join("wiki").join("media");
    let mut map = BTreeMap::new();
    if !root.is_dir() {
        return map;
    }
    for entry in WalkDir::new(&root).into_iter().filter_map(Result::ok).take(20_000) {
        if !entry.file_type().is_file() {
            continue;
        }
        if let Ok(bytes) = std::fs::read(entry.path()) {
            use sha2::{Digest, Sha256};
            let hash: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
            map.insert(hash, relative_to_project(project_path, entry.path()));
        }
    }
    map
}

fn save_figure(project_path: &str, image: &ExtractedImage) -> Result<String, String> {
    use base64::Engine as _;
    let rel = format!(
        "{FIGURE_DIR}/{}.{}",
        &image.sha256[..image.sha256.len().min(24)],
        extension_for(&image.mime_type)
    );
    let path: PathBuf = Path::new(project_path).join(&rel);
    if !path.exists() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| format!("figure dir: {err}"))?;
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&image.data_base64)
            .map_err(|err| format!("figure decode: {err}"))?;
        std::fs::write(&path, bytes).map_err(|err| format!("figure write: {err}"))?;
    }
    Ok(rel)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImageIndexOutcome {
    pub source_path: String,
    /// `indexed`, `unchanged`, `no_images`, or `unsupported`.
    pub status: String,
    pub images: usize,
    pub skipped_decorative: usize,
    pub failed: usize,
}

async fn ensure_schema(client: &Client) -> Result<(), String> {
    crate::commands::source_index::ensure_once(&client, "source_images", SCHEMA_SQL)
        .await
        .map_err(|err| format!("Could not prepare image index schema: {err}"))
}

async fn describe(
    client: &Client,
    llm: &LlmClient,
    model: &str,
    image: &ExtractedImage,
) -> Result<ImageDescription, String> {
    if let Some(row) = client
        .query_opt(
            "SELECT kind, caption, ocr_text FROM llmwiki_image_captions WHERE sha256 = $1 AND model = $2",
            &[&image.sha256, &model],
        )
        .await
        .map_err(|err| format!("caption cache read failed: {err}"))?
    {
        return Ok(ImageDescription { kind: row.get(0), caption: row.get(1), text: row.get(2) });
    }
    let images = [AgentImage { media_type: image.mime_type.clone(), data_base64: image.data_base64.clone() }];
    let mut last_err = String::new();
    for attempt in 0..2 {
        match llm.generate_text(VISION_SYSTEM, "Describe this figure.", &images).await {
            Ok(raw) => match parse_description(&raw) {
                Ok(description) => {
                    client
                        .execute(
                            "INSERT INTO llmwiki_image_captions (sha256, model, kind, caption, ocr_text) VALUES ($1,$2,$3,$4,$5) \
                             ON CONFLICT (sha256, model) DO NOTHING",
                            &[&image.sha256, &model, &description.kind, &description.caption, &description.text],
                        )
                        .await
                        .map_err(|err| format!("caption cache write failed: {err}"))?;
                    return Ok(description);
                }
                Err(err) => last_err = err,
            },
            Err(err) => last_err = err,
        }
        if attempt == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        }
    }
    Err(last_err)
}

/// Describe and index the figures of one source. The source's text must be
/// indexed first (figures take their section heading and printed caption from
/// the page text).
pub async fn index_source_images(
    project_path: &str,
    source_path: &str,
    vision: &LlmConfig,
    embedding: &SearchEmbeddingConfig,
    force: bool,
) -> Result<ImageIndexOutcome, String> {
    if !embedding_usable(embedding) {
        return Err("Configure an embedding model to index figures".to_string());
    }
    if !vision.is_usable_for_backend_http() {
        return Err("Configure a vision-capable model (Settings → Multimodal, or a main model that accepts images)".to_string());
    }
    let rel = source_rel_for(project_path, source_path)?;
    let key = project_key(project_path);
    let abs = safe_project_join(project_path, &rel)?;
    let ext = abs.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    let is_pdf = ext == "pdf";
    let is_office = matches!(ext.as_str(), "docx" | "docm" | "pptx" | "pptm" | "xlsx" | "xlsm");
    let outcome = |status: &str, images, skipped, failed| ImageIndexOutcome {
        source_path: rel.clone(),
        status: status.to_string(),
        images,
        skipped_decorative: skipped,
        failed,
    };
    if !is_pdf && !is_office {
        return Ok(outcome("unsupported", 0, 0, 0));
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;

    let path_string = abs.to_string_lossy().to_string();
    let images: Vec<ExtractedImage> = tokio::task::spawn_blocking(move || {
        let options = ExtractOptions::default();
        if is_pdf {
            extract_pdf_images(&path_string, &options)
        } else {
            extract_office_images(&path_string, &options)
        }
    })
    .await
    .map_err(|err| format!("image extraction worker failed: {err}"))??;
    let model = vision.model.trim().to_string();
    let set_hash = sha256_hex(&images.iter().map(|i| i.sha256.as_str()).collect::<Vec<_>>().join(","));
    if !force {
        if let Some(row) = client
            .query_opt(
                "SELECT content_hash, model, images FROM llmwiki_source_images WHERE project_key = $1 AND source_path = $2",
                &[&key, &rel],
            )
            .await
            .map_err(|err| format!("image index lookup failed: {err}"))?
        {
            let (hash, built_model, count): (String, String, i32) = (row.get(0), row.get(1), row.get(2));
            if hash == set_hash && built_model == model {
                return Ok(outcome("unchanged", count as usize, 0, 0));
            }
        }
    }
    if images.is_empty() {
        replace_image_chunks(&client, &key, &rel, &[], embedding).await?;
        record(&client, &key, &rel, &set_hash, &model, 0).await?;
        return Ok(outcome("no_images", 0, 0, 0));
    }

    // Describe each unique image once.
    let mut config = vision.clone();
    config.streaming_enabled = Some(false);
    config.max_tokens = Some(config.max_tokens.unwrap_or(2_000).max(2_000));
    let llm = std::sync::Arc::new(LlmClient::new(config)?);
    let unique: BTreeMap<String, ExtractedImage> =
        images.iter().map(|image| (image.sha256.clone(), clone_image(image))).collect();
    let tasks: Vec<_> = unique
        .into_values()
        .map(|image| {
            let client = client.clone();
            let llm = llm.clone();
            let model = model.clone();
            async move {
                let result = describe(&client, &llm, &model, &image).await;
                (image.sha256.clone(), result)
            }
        })
        .collect();
    let described: BTreeMap<String, Result<ImageDescription, String>> =
        stream::iter(tasks).buffer_unordered(VISION_CONCURRENCY).collect().await;
    let failed = described.values().filter(|r| r.is_err()).count();
    if failed > 0 && failed == described.len() {
        let first = described.values().find_map(|r| r.as_ref().err().cloned()).unwrap_or_default();
        return Err(format!("could not describe any figure: {first}"));
    }

    // Page context: printed captions and headings from the text passages.
    let page_rows = client
        .query(
            "SELECT page_start, page_end, heading_path, content FROM llmwiki_source_chunks \
             WHERE project_key = $1 AND source_path = $2 AND kind = 'text' AND page_start IS NOT NULL",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("page context lookup failed: {err}"))?;
    let page_context = |page: i32| -> (Option<String>, String) {
        for row in &page_rows {
            let (start, end): (Option<i32>, Option<i32>) = (row.get(0), row.get(1));
            if start.unwrap_or(i32::MAX) <= page && page <= end.unwrap_or(i32::MIN) {
                let heading: String = row.get(2);
                let content: String = row.get(3);
                return (figure_caption_lines(&content).into_iter().next(), heading);
            }
        }
        (None, String::new())
    };

    let media = {
        let project = project_path.to_string();
        tokio::task::spawn_blocking(move || existing_media(&project))
            .await
            .map_err(|err| format!("media scan failed: {err}"))?
    };
    let mut passages: Vec<(i32, Option<i32>, String, String, String)> = Vec::new();
    let mut skipped = 0usize;
    let mut seen = BTreeSet::new();
    for image in &images {
        let Some(Ok(description)) = described.get(&image.sha256) else {
            continue;
        };
        if is_decorative(description) {
            skipped += 1;
            continue;
        }
        // A repeated image on many pages is indexed once, at its first page.
        if !seen.insert(image.sha256.clone()) {
            continue;
        }
        let page = image.page.map(|p| p as i32);
        let (figure, heading) = page.map(page_context).unwrap_or((None, String::new()));
        let media_path = match media.get(&image.sha256) {
            Some(path) => path.clone(),
            None => save_figure(project_path, image)?,
        };
        let content = passage_text(page, figure.as_deref(), &heading, description);
        passages.push((IMAGE_CHUNK_BASE + image.index as i32, page, heading, content, media_path));
    }
    replace_image_chunks(&client, &key, &rel, &passages, embedding).await?;
    record(&client, &key, &rel, &set_hash, &model, passages.len() as i32).await?;
    Ok(outcome("indexed", passages.len(), skipped, failed))
}

fn clone_image(image: &ExtractedImage) -> ExtractedImage {
    ExtractedImage {
        index: image.index,
        mime_type: image.mime_type.clone(),
        page: image.page,
        width: image.width,
        height: image.height,
        data_base64: image.data_base64.clone(),
        sha256: image.sha256.clone(),
    }
}

async fn record(client: &Client, key: &str, rel: &str, hash: &str, model: &str, images: i32) -> Result<(), String> {
    client
        .execute(
            "INSERT INTO llmwiki_source_images (project_key, source_path, content_hash, model, images, built_at) \
             VALUES ($1,$2,$3,$4,$5,now()) ON CONFLICT (project_key, source_path) DO UPDATE SET \
             content_hash = EXCLUDED.content_hash, model = EXCLUDED.model, images = EXCLUDED.images, built_at = now()",
            &[&key, &rel, &hash, &model, &images],
        )
        .await
        .map_err(|err| format!("record image index failed: {err}"))?;
    Ok(())
}

/// Replace a source's image passages: (chunk index, page, heading, text, media path).
async fn replace_image_chunks(
    client: &Client,
    key: &str,
    rel: &str,
    passages: &[(i32, Option<i32>, String, String, String)],
    embedding: &SearchEmbeddingConfig,
) -> Result<(), String> {
    let vectors = if passages.is_empty() {
        Vec::new()
    } else {
        let inputs: Vec<String> = passages.iter().map(|p| p.3.clone()).collect();
        embed_texts(&inputs, embedding).await?
    };
    if vectors.len() != passages.len() {
        return Err("embedding returned the wrong number of vectors for figures".to_string());
    }
    let dims = vectors.first().map(|v| v.len() as i32);
    let model = embedding.model.trim().to_string();
    let _guard = write_lock_for(&key).lock_owned().await;
    client.batch_execute("BEGIN").await.map_err(|err| format!("figure transaction failed: {err}"))?;
    if let Err(err) = project_xact_lock(&client, &key).await {
        let _ = client.batch_execute("ROLLBACK").await;
        return Err(format!("project lock failed: {err}"));
    }
    let result: Result<(), String> = async {
        // Figures replaced by a new set move to history like text passages.
        client
            .execute(
                "INSERT INTO llmwiki_source_chunks_history (id, project_key, source_path, chunk_index, heading_path, page_start, page_end, \
                 content, embedding_model, dims, embedding, kind, media_path, revision, valid_from, valid_to, retired_revision) \
                 SELECT id, project_key, source_path, chunk_index, heading_path, page_start, page_end, content, embedding_model, dims, \
                 embedding, kind, media_path, revision, valid_from, now(), revision + 1 FROM llmwiki_source_chunks \
                 WHERE project_key = $1 AND source_path = $2 AND kind = 'image'",
                &[&key, &rel],
            )
            .await
            .map_err(|err| format!("archive figures failed: {err}"))?;
        client
            .execute(
                "DELETE FROM llmwiki_source_chunks WHERE project_key = $1 AND source_path = $2 AND kind = 'image'",
                &[&key, &rel],
            )
            .await
            .map_err(|err| format!("delete figures failed: {err}"))?;
        for ((index, page, heading, content, media_path), vector) in passages.iter().zip(&vectors) {
            let dims = vector.len() as i32;
            client
                .execute(
                    "INSERT INTO llmwiki_source_chunks (project_key, source_path, chunk_index, heading_path, page_start, page_end, \
                     content, embedding_model, dims, embedding, kind, media_path) \
                     VALUES ($1,$2,$3,$4,$5,$5,$6,$7,$8,$9::text::vector,'image',$10)",
                    &[&key, &rel, index, heading, page, content, &model, &dims, &vector_literal(vector), media_path],
                )
                .await
                .map_err(|err| format!("insert figure failed: {err}"))?;
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => client.batch_execute("COMMIT").await.map_err(|err| format!("figure commit failed: {err}"))?,
        Err(err) => {
            let _ = client.batch_execute("ROLLBACK").await;
            return Err(err);
        }
    }
    drop(_guard);
    if let (Some(dims), Some(cfg)) = (dims, crate::commands::source_index::active_config()) {
        ensure_vector_index(client, cfg.postgres_url.trim(), dims).await?;
    }
    Ok(())
}

// ── Tauri command ───────────────────────────────────────────────────────

#[tauri::command]
pub async fn source_index_images(
    app: tauri::AppHandle,
    project_id: String,
    project_path: String,
    source_path: String,
    cfg: SearchEmbeddingConfig,
    force: Option<bool>,
) -> Result<ImageIndexOutcome, String> {
    crate::panic_guard::run_guarded_async("source_index_images", async move {
        let vision = crate::api_server::vision_llm_config_for_project(&app, &project_id)
            .ok_or_else(|| "Configure a vision-capable model to index figures".to_string())?;
        index_source_images(&project_path, &source_path, &vision, &cfg, force.unwrap_or(false)).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_parse_leniently_and_flag_decoration() {
        let parsed = parse_description("```json\n{\"kind\":\"Map\",\"caption\":\"Extent of Harsha's empire.\",\"text\":\"Kannauj | Narmada\"}\n```").unwrap();
        assert_eq!(parsed.kind, "map");
        assert!(!is_decorative(&parsed));
        let logo = parse_description(r#"{"kind":"logo","caption":"Publisher logo"}"#).unwrap();
        assert!(is_decorative(&logo));
        assert!(parse_description("no json").is_err());
    }

    #[test]
    fn figure_caption_lines_are_found_in_page_text() {
        let text = "Some text.\nFig. 3.2 Extent of Harsha's Empire\nMap 4 Mauryan provinces\nFigures show trends.\nTable 2.1 Kings";
        assert_eq!(
            figure_caption_lines(text),
            vec!["Fig. 3.2 Extent of Harsha's Empire", "Map 4 Mauryan provinces", "Table 2.1 Kings"]
        );
    }

    #[test]
    fn passage_text_includes_page_caption_and_ocr() {
        let description = ImageDescription { kind: "map".into(), caption: "A map of north India.".into(), text: "Kannauj | Narmada".into() };
        let text = passage_text(Some(128), Some("Fig. 3.2 Extent of Harsha's Empire"), "Post-Gupta Period", &description);
        assert!(text.starts_with("[Figure, p. 128] Fig. 3.2 Extent of Harsha's Empire"));
        assert!(text.contains("Section: Post-Gupta Period"));
        assert!(text.contains("Text in the image: Kannauj | Narmada"));
    }
}
