//! Server-side model catalog fetch for a stored provider. Keeps API keys on
//! the daemon: clients receive the model list without ever seeing the key.

use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;

use crate::conversation::ProviderKind;
use crate::error::AppError;

const MODELS_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MODELS: usize = 500;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

/// Process-wide client for model catalog requests, so each listing reuses the
/// connection pool and TLS setup. Redirects are not followed: reqwest only
/// strips `Authorization` on a cross-host redirect, not `x-api-key`. Callers
/// still set a per-request timeout.
pub(crate) fn http_client() -> Result<&'static reqwest::Client, AppError> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| {
            AppError::ProviderUnavailable(format!("HTTP client unavailable: {error}"))
        })?;
    Ok(CLIENT.get_or_init(|| client))
}

/// `(base_url, api_key)` for a stored profile's settingsConfig.
fn endpoint_credentials(agent: ProviderKind, settings: &Value) -> (Option<String>, Option<String>) {
    super::projection(agent)
        .map(|projection| projection.endpoint_credentials(settings))
        .unwrap_or((None, None))
}

/// Whether the endpoint speaks Anthropic's API: Claude Code, and DeepSeek
/// Harness routes on the Anthropic Messages protocol.
fn anthropic_style(agent: ProviderKind, settings: &Value) -> bool {
    match agent {
        ProviderKind::ClaudeCode => true,
        ProviderKind::DeepseekHarness => super::dsh::anthropic_style(settings),
        _ => false,
    }
}

fn push_unique(urls: &mut Vec<String>, candidate: String) {
    if !urls.contains(&candidate) {
        urls.push(candidate);
    }
}

/// Candidate `/models` URLs for a provider base URL.
///
/// Anthropic-style gateways normally expose `{base}/v1/models`, but some
/// third-party compatibility layers (e.g. `https://api.deepseek.com/anthropic`)
/// omit `/models` under their Anthropic sub-path and mount it at the parent
/// path instead. Fallback candidates stay on the same origin.
pub(crate) fn model_listing_urls(anthropic: bool, base_url: &str) -> Vec<String> {
    let base = base_url.trim().trim_end_matches('/');
    let mut urls = Vec::new();
    if anthropic && !base.ends_with("/v1") {
        push_unique(&mut urls, format!("{base}/v1/models"));
    }
    push_unique(&mut urls, format!("{base}/models"));
    if anthropic {
        if let Ok(parsed) = reqwest::Url::parse(base) {
            let path = parsed.path().trim_end_matches('/');
            let parent_path = path
                .strip_suffix("/anthropic/v1")
                .or_else(|| path.strip_suffix("/anthropic"));
            if let Some(parent_path) = parent_path {
                let mut parent = parsed.clone();
                parent.set_query(None);
                parent.set_fragment(None);
                parent.set_path(parent_path);
                let parent_base = parent.as_str().trim_end_matches('/');
                push_unique(&mut urls, format!("{parent_base}/v1/models"));
                push_unique(&mut urls, format!("{parent_base}/models"));
            }
        }
    }
    urls
}

/// Fetch `GET {base}/models` with the profile's credentials and normalize the
/// response to `[{id, name}]`.
pub async fn fetch_models(agent: ProviderKind, settings: &Value) -> Result<Value, AppError> {
    let (base_url, api_key) = endpoint_credentials(agent, settings);
    let api_key = api_key
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let base_url = base_url
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            (agent == ProviderKind::ClaudeCode && api_key.is_some())
                .then(|| DEFAULT_ANTHROPIC_BASE_URL.to_owned())
        })
        .ok_or_else(|| {
            AppError::InvalidRequest(format!(
                "{} provider has no base URL in settingsConfig",
                agent.as_str()
            ))
        })?;
    let anthropic = anthropic_style(agent, settings);
    let urls = model_listing_urls(anthropic, &base_url);

    let client = http_client()?;
    let mut last_status = None;
    let mut response = None;
    for (index, url) in urls.iter().enumerate() {
        if agent == ProviderKind::ClaudeCode {
            let target = reqwest::Url::parse(url).map_err(|_| AppError::ClaudeRegionUnverified)?;
            crate::provider::claude_region::check_http(client, &target).await?;
        }
        let mut request = client.get(url);
        if let Some(key) = api_key.as_deref() {
            request = request
                .header("authorization", format!("Bearer {key}"))
                .header("x-api-key", key);
        }
        if anthropic {
            request = request.header("anthropic-version", "2023-06-01");
        }
        let resp = request
            .timeout(MODELS_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                AppError::ProviderUnavailable(format!("model listing failed: {error}"))
            })?;
        let status = resp.status();
        if status.is_success() {
            response = Some(resp);
            break;
        }
        last_status = Some(status);
        let can_fallback = matches!(
            status,
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
        ) && index + 1 < urls.len();
        if !can_fallback {
            break;
        }
    }
    let response = response.ok_or_else(|| {
        AppError::ProviderUnavailable(format!(
            "model listing returned HTTP {}",
            last_status.unwrap_or(reqwest::StatusCode::NOT_FOUND)
        ))
    })?;
    let payload: Value = response.json().await.map_err(|error| {
        AppError::ProviderUnavailable(format!("model listing response invalid: {error}"))
    })?;

    // Accept the common `{data: [{id, ...}]}` shape plus a bare `[{id}]` array.
    let entries = payload
        .get("data")
        .or_else(|| payload.get("models"))
        .unwrap_or(&payload)
        .as_array()
        .cloned()
        .unwrap_or_default();
    let models: Vec<Value> = entries
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.to_owned();
            let name = item
                .get("display_name")
                .or_else(|| item.get("displayName"))
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_owned();
            Some(json!({ "id": id, "name": name }))
        })
        .take(MAX_MODELS)
        .collect();
    Ok(json!({ "models": models }))
}

#[cfg(test)]
mod tests {
    use super::{anthropic_style, fetch_models, model_listing_urls};
    use crate::conversation::ProviderKind;
    use axum::{routing::get, Json, Router};
    use serde_json::json;

    #[test]
    fn claude_models_url_avoids_doubling_v1_and_adds_fallbacks() {
        assert_eq!(
            model_listing_urls(true, "https://api.anthropic.com"),
            vec![
                "https://api.anthropic.com/v1/models",
                "https://api.anthropic.com/models",
            ]
        );
        assert_eq!(
            model_listing_urls(true, "https://gw.example.com/v1/"),
            vec!["https://gw.example.com/v1/models"]
        );
        assert_eq!(
            model_listing_urls(false, "https://gw.example.com/v1"),
            vec!["https://gw.example.com/v1/models"]
        );
        assert_eq!(
            model_listing_urls(true, "https://api.deepseek.com/anthropic"),
            vec![
                "https://api.deepseek.com/anthropic/v1/models",
                "https://api.deepseek.com/anthropic/models",
                "https://api.deepseek.com/v1/models",
                "https://api.deepseek.com/models",
            ]
        );
        assert_eq!(
            model_listing_urls(true, "https://gw.example.com/proxy/anthropic/v1"),
            vec![
                "https://gw.example.com/proxy/anthropic/v1/models",
                "https://gw.example.com/proxy/v1/models",
                "https://gw.example.com/proxy/models",
            ]
        );
    }

    #[tokio::test]
    async fn claude_fetch_models_falls_back_from_anthropic_subpath_404_to_parent_models() {
        let app = Router::new().route(
            "/models",
            get(|| async {
                Json(json!({
                    "data": [
                        { "id": "deepseek-chat", "display_name": "DeepSeek Chat" },
                        { "id": "deepseek-reasoner" }
                    ]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let settings = json!({
            "env": {
                "ANTHROPIC_BASE_URL": format!("http://{addr}/anthropic"),
                "ANTHROPIC_AUTH_TOKEN": "sk-test"
            }
        });
        let result = fetch_models(ProviderKind::ClaudeCode, &settings)
            .await
            .unwrap();
        assert_eq!(
            result,
            json!({
                "models": [
                    { "id": "deepseek-chat", "name": "DeepSeek Chat" },
                    { "id": "deepseek-reasoner", "name": "deepseek-reasoner" }
                ]
            })
        );
        server.abort();
    }

    #[test]
    fn dsh_routes_follow_their_wire_protocol() {
        let route = |api: &str| json!({"api": api});
        assert!(anthropic_style(
            ProviderKind::DeepseekHarness,
            &route("anthropic-messages")
        ));
        assert!(!anthropic_style(
            ProviderKind::DeepseekHarness,
            &route("openai-completions")
        ));
        assert!(anthropic_style(ProviderKind::ClaudeCode, &json!({})));
        assert!(!anthropic_style(ProviderKind::Codex, &json!({})));
    }
}
