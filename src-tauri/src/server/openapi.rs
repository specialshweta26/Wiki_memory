//! The agent API's OpenAPI 3.1 description (`src-tauri/openapi.json`, made by
//! `scripts/gen-openapi.py`), served at `/api/v1/agent/openapi.json`.

use std::sync::OnceLock;

use serde_json::Value;

pub(crate) fn spec() -> Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| serde_json::from_str(include_str!("../../openapi.json")).expect("openapi.json is valid JSON")).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every documented operation names the scope the server checks for it.
    #[test]
    fn spec_scopes_match_the_server() {
        let spec = spec();
        assert_eq!(spec["openapi"], "3.1.0");
        let paths = spec["paths"].as_object().unwrap();
        assert!(paths.len() > 20);
        for (path, item) in paths {
            for (method, op) in item.as_object().unwrap() {
                let concrete: Vec<String> = path
                    .split('/')
                    .filter(|p| !p.is_empty())
                    .map(|p| match p {
                        "{projectId}" => "current".into(),
                        "{memoryId}" => "7".into(),
                        p if p.starts_with('{') => "x".into(),
                        p => p.into(),
                    })
                    .collect();
                let parts: Vec<&str> = concrete.iter().map(String::as_str).collect();
                let m: tiny_http::Method = method.to_uppercase().parse().unwrap();
                let expected = super::super::agent_api::required_scope(&m, &parts);
                assert_eq!(op.get("x-required-scope").and_then(Value::as_str), expected, "{method} {path}");
            }
        }
    }
}
