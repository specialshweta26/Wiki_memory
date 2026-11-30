//! Optional cross-encoder reranking of fused search candidates through a
//! hosted rerank API (Cohere, Jina, Voyage, or any endpoint with the same
//! request shape). Off unless configured; any error or timeout leaves the
//! fused order unchanged.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Candidates sent to the reranker.
pub const RERANK_CANDIDATES: usize = 40;
const RERANK_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_DOC_CHARS: usize = 2_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RerankerConfig {
    #[serde(default)]
    pub enabled: bool,
    /// cohere | jina | voyage | custom
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub api_key: String,
    /// Required for `custom`; overrides the provider default otherwise.
    #[serde(default)]
    pub endpoint: String,
}

impl RerankerConfig {
    pub fn usable(&self) -> bool {
        self.enabled && !self.api_key.trim().is_empty() && !self.endpoint_url().is_empty()
    }

    fn endpoint_url(&self) -> String {
        let custom = self.endpoint.trim();
        if !custom.is_empty() {
            return custom.to_string();
        }
        match self.provider.as_str() {
            "cohere" => "https://api.cohere.com/v2/rerank",
            "jina" => "https://api.jina.ai/v1/rerank",
            "voyage" => "https://api.voyageai.com/v1/rerank",
            _ => "",
        }
        .to_string()
    }

    fn model_name(&self) -> String {
        let model = self.model.trim();
        if !model.is_empty() {
            return model.to_string();
        }
        match self.provider.as_str() {
            "cohere" => "rerank-v3.5",
            "jina" => "jina-reranker-v2-base-multilingual",
            "voyage" => "rerank-2",
            _ => "",
        }
        .to_string()
    }
}

/// Request body; Voyage names the result count `top_k`, the others `top_n`.
fn request_body(cfg: &RerankerConfig, query: &str, documents: &[String]) -> Value {
    let docs: Vec<String> = documents.iter().map(|d| d.chars().take(MAX_DOC_CHARS).collect()).collect();
    if cfg.provider == "voyage" {
        json!({ "model": cfg.model_name(), "query": query, "documents": docs, "top_k": docs.len() })
    } else {
        json!({ "model": cfg.model_name(), "query": query, "documents": docs, "top_n": docs.len() })
    }
}

/// (document index, relevance) from `results` (Cohere, Jina) or `data` (Voyage).
fn parse_scores(body: &Value, count: usize) -> Option<Vec<(usize, f64)>> {
    let items = body.get("results").or_else(|| body.get("data"))?.as_array()?;
    let mut out: Vec<(usize, f64)> = items
        .iter()
        .filter_map(|item| {
            let index = item.get("index")?.as_u64()? as usize;
            let score = item.get("relevance_score").or_else(|| item.get("score"))?.as_f64()?;
            (index < count).then_some((index, score))
        })
        .collect();
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    (!out.is_empty()).then_some(out)
}

/// New order of `documents` (indexes, best first). Documents the reranker did
/// not score keep their order after the scored ones.
pub async fn rerank(cfg: &RerankerConfig, query: &str, documents: &[String]) -> Result<Vec<usize>, String> {
    if documents.is_empty() {
        return Ok(Vec::new());
    }
    let client = crate::proxy::configure_http_client(reqwest::Client::builder())
        .timeout(RERANK_TIMEOUT)
        .build()
        .map_err(|err| format!("reranker client failed: {err}"))?;
    let response = client
        .post(cfg.endpoint_url())
        .bearer_auth(cfg.api_key.trim())
        .json(&request_body(cfg, query, documents))
        .send()
        .await
        .map_err(|err| format!("reranker request failed: {err}"))?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|err| format!("reranker response unreadable: {err}"))?;
    if !status.is_success() {
        let message = body.get("message").or_else(|| body.get("detail")).map(|m| m.to_string()).unwrap_or_default();
        return Err(format!("reranker returned {status}: {message}"));
    }
    let scored = parse_scores(&body, documents.len()).ok_or_else(|| "reranker returned no scores".to_string())?;
    let mut order: Vec<usize> = scored.into_iter().map(|(i, _)| i).collect();
    let mut seen: std::collections::HashSet<usize> = order.iter().copied().collect();
    for i in 0..documents.len() {
        if seen.insert(i) {
            order.push(i);
        }
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_defaults_and_body_shape() {
        let cohere = RerankerConfig { enabled: true, provider: "cohere".into(), api_key: "k".into(), ..Default::default() };
        assert!(cohere.usable());
        assert_eq!(cohere.endpoint_url(), "https://api.cohere.com/v2/rerank");
        let body = request_body(&cohere, "q", &["a".into(), "b".into()]);
        assert_eq!(body["top_n"], 2);
        assert_eq!(body["model"], "rerank-v3.5");
        let voyage = RerankerConfig { provider: "voyage".into(), ..cohere.clone() };
        assert_eq!(request_body(&voyage, "q", &["a".into()])["top_k"], 1);
        let custom = RerankerConfig { provider: "custom".into(), ..cohere.clone() };
        assert!(!custom.usable(), "custom needs an endpoint");
        assert!(!RerankerConfig { enabled: false, ..cohere }.usable());
    }

    #[test]
    fn parses_results_and_data() {
        let cohere = json!({"results": [{"index": 1, "relevance_score": 0.9}, {"index": 0, "relevance_score": 0.2}, {"index": 9, "relevance_score": 1.0}]});
        assert_eq!(parse_scores(&cohere, 2).unwrap(), vec![(1, 0.9), (0, 0.2)]);
        let voyage = json!({"data": [{"index": 0, "relevance_score": 0.1}, {"index": 2, "relevance_score": 0.7}]});
        assert_eq!(parse_scores(&voyage, 3).unwrap()[0], (2, 0.7));
        assert!(parse_scores(&json!({}), 2).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reranks_through_a_compatible_endpoint() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        std::thread::spawn(move || {
            if let Ok(request) = server.recv() {
                let body = r#"{"results":[{"index":2,"relevance_score":0.95},{"index":0,"relevance_score":0.4}]}"#;
                let _ = request.respond(tiny_http::Response::from_string(body));
            }
        });
        let cfg = RerankerConfig {
            enabled: true,
            provider: "custom".into(),
            model: "m".into(),
            api_key: "k".into(),
            endpoint: format!("http://{addr}/rerank"),
        };
        let order = rerank(&cfg, "q", &["a".into(), "b".into(), "c".into()]).await.unwrap();
        assert_eq!(order, vec![2, 0, 1]);
    }
}
