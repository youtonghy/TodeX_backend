//! Automatic conversation title generation.
//!
//! Calls a user-configured lightweight model service (OpenAI, Gemini, DeepSeek,
//! or an OpenAI-compatible endpoint) to turn a conversation's opening prompt
//! into a short, readable title. API keys live only in
//! `<data_dir>/auto-title.json` (0600) and never reach clients; prompt text and
//! generated titles are never written to disk or logs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent_providers::MASKED_SECRET;
use crate::error::AppError;

const STORE_FILE: &str = "auto-title.json";
const STORE_VERSION: u32 = 1;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const GENERATE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_DETAIL_CHARS: usize = 300;
const MAX_FIELD_CHARS: usize = 2048;
const MAX_PROMPT_CHARS: usize = 1500;
const MAX_REPLY_CHARS: usize = 600;
const MAX_TITLE_CHARS: usize = 48;

const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com/v1";
const OPENAI_MODEL: &str = "gpt-4o-mini";
const GEMINI_MODEL: &str = "gemini-2.5-flash";
const DEEPSEEK_MODEL: &str = "deepseek-chat";

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum AutoTitleProvider {
    Openai,
    Gemini,
    Deepseek,
    OpenaiCompatible,
}

impl AutoTitleProvider {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Openai => "OpenAI",
            Self::Gemini => "Gemini",
            Self::Deepseek => "DeepSeek",
            Self::OpenaiCompatible => "OpenAI-compatible",
        }
    }

    fn default_base_url(self) -> &'static str {
        match self {
            Self::Openai => OPENAI_BASE_URL,
            Self::Gemini => GEMINI_BASE_URL,
            Self::Deepseek => DEEPSEEK_BASE_URL,
            Self::OpenaiCompatible => "",
        }
    }

    fn default_model(self) -> &'static str {
        match self {
            Self::Openai => OPENAI_MODEL,
            Self::Gemini => GEMINI_MODEL,
            Self::Deepseek => DEEPSEEK_MODEL,
            Self::OpenaiCompatible => "",
        }
    }

    fn is_ready(self, service: &ServiceSettings) -> bool {
        match self {
            Self::Openai | Self::Gemini | Self::Deepseek => !service.api_key.is_empty(),
            Self::OpenaiCompatible => !service.base_url.is_empty() && !service.model.is_empty(),
        }
    }
}

/// One service's connection. Empty `base_url` and `model` mean the provider's
/// defaults (except for `openai-compatible`, where both are required).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ServiceSettings {
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
}

impl std::fmt::Debug for ServiceSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceSettings")
            .field("has_api_key", &!self.api_key.is_empty())
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .finish()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AutoTitleSettings {
    /// Automatically generate titles on the first prompt of conversations
    /// created with `autoTitle: true`.
    #[serde(default)]
    pub enabled: bool,
    /// Selected model service; `None` disables LLM-based title generation.
    #[serde(default)]
    pub provider: Option<AutoTitleProvider>,
    /// Optional language code (e.g. `zh`, `en`); empty matches the prompt's
    /// language.
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub openai: ServiceSettings,
    #[serde(default)]
    pub gemini: ServiceSettings,
    #[serde(default)]
    pub deepseek: ServiceSettings,
    #[serde(default)]
    pub openai_compatible: ServiceSettings,
}

#[derive(Serialize, Deserialize)]
struct StoreData {
    version: u32,
    settings: AutoTitleSettings,
}

/// What clients see: keys masked, plus whether the picked service is ready.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutoTitleView {
    #[serde(flatten)]
    pub settings: AutoTitleSettings,
    pub ready: bool,
}

impl AutoTitleSettings {
    fn service(&self, provider: AutoTitleProvider) -> &ServiceSettings {
        match provider {
            AutoTitleProvider::Openai => &self.openai,
            AutoTitleProvider::Gemini => &self.gemini,
            AutoTitleProvider::Deepseek => &self.deepseek,
            AutoTitleProvider::OpenaiCompatible => &self.openai_compatible,
        }
    }

    fn services_mut(&mut self) -> [(AutoTitleProvider, &mut ServiceSettings); 4] {
        [
            (AutoTitleProvider::Openai, &mut self.openai),
            (AutoTitleProvider::Gemini, &mut self.gemini),
            (AutoTitleProvider::Deepseek, &mut self.deepseek),
            (
                AutoTitleProvider::OpenaiCompatible,
                &mut self.openai_compatible,
            ),
        ]
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.provider
            .is_some_and(|provider| provider.is_ready(self.service(provider)))
    }

    pub(crate) fn should_auto_generate(&self) -> bool {
        self.enabled && self.is_ready()
    }

    pub(crate) fn view(mut self) -> AutoTitleView {
        let ready = self.is_ready();
        for (_, service) in self.services_mut() {
            if !service.api_key.is_empty() {
                service.api_key = MASKED_SECRET.to_owned();
            }
        }
        AutoTitleView {
            ready,
            settings: self,
        }
    }
}

fn store_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STORE_FILE)
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn load(data_dir: &Path) -> Result<AutoTitleSettings, AppError> {
    let path = store_path(data_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(AutoTitleSettings::default());
        }
        Err(error) => return Err(error.into()),
    };
    let data: StoreData = serde_json::from_slice(&bytes)
        .map_err(|_| AppError::Conflict(format!("{} is not valid", path.display())))?;
    if data.version != STORE_VERSION {
        return Err(AppError::Conflict(format!(
            "{} has unsupported version {}",
            path.display(),
            data.version
        )));
    }
    Ok(data.settings)
}

/// Stores `input`; a masked key keeps the stored one only while the endpoint
/// stays the same.
pub(crate) fn save(
    data_dir: &Path,
    mut input: AutoTitleSettings,
) -> Result<AutoTitleSettings, AppError> {
    let _guard = lock();
    let stored = load(data_dir)?;
    input.language = checked_language(&input.language)?;
    for (provider, service) in input.services_mut() {
        let before = stored.service(provider);
        for field in [
            &mut service.api_key,
            &mut service.base_url,
            &mut service.model,
        ] {
            *field = field.trim().to_owned();
            if field.len() > MAX_FIELD_CHARS || field.chars().any(char::is_control) {
                return Err(AppError::InvalidRequest(format!(
                    "a {} setting is too long or has control characters",
                    provider.label()
                )));
            }
        }
        service.base_url = checked_base_url(&service.base_url)?;
        if service.api_key == MASKED_SECRET {
            if before.api_key.is_empty() {
                return Err(AppError::InvalidRequest(format!(
                    "no {} API key is stored to keep",
                    provider.label()
                )));
            }
            if endpoint(provider, service) != endpoint(provider, before) {
                return Err(AppError::InvalidRequest(format!(
                    "enter the {} API key again to use it with another base URL",
                    provider.label()
                )));
            }
            service.api_key = before.api_key.clone();
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&StoreData {
        version: STORE_VERSION,
        settings: input.clone(),
    })?;
    bytes.push(b'\n');
    crate::secure_fs::write_owner_only_atomic(&store_path(data_dir), &bytes)?;
    Ok(input)
}

fn checked_language(language: &str) -> Result<String, AppError> {
    let language = language.trim();
    let valid = language.len() <= 16
        && language
            .chars()
            .all(|value| value.is_ascii_alphanumeric() || value == '-');
    if !valid {
        return Err(AppError::InvalidRequest(
            "the language must be a code such as en or zh".to_owned(),
        ));
    }
    Ok(language.to_owned())
}

fn checked_base_url(base_url: &str) -> Result<String, AppError> {
    let base_url = base_url.trim_end_matches('/');
    if base_url.is_empty() {
        return Ok(String::new());
    }
    let valid = reqwest::Url::parse(base_url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    if !valid {
        return Err(AppError::InvalidRequest(
            "the base URL must be an http(s) address without credentials or a query".to_owned(),
        ));
    }
    Ok(base_url.to_owned())
}

fn endpoint(provider: AutoTitleProvider, service: &ServiceSettings) -> &str {
    if service.base_url.is_empty() {
        provider.default_base_url()
    } else {
        &service.base_url
    }
}

fn model(provider: AutoTitleProvider, service: &ServiceSettings) -> &str {
    if service.model.is_empty() {
        provider.default_model()
    } else {
        &service.model
    }
}

/// Redirects are not followed so credentials and prompts cannot leave the
/// configured host.
fn http_client() -> Result<&'static reqwest::Client, AppError> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(GENERATE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| {
            AppError::ProviderUnavailable(format!("HTTP client unavailable: {error}"))
        })?;
    Ok(CLIENT.get_or_init(|| client))
}

/// Generates a short conversation title from `prompt` (and an optional excerpt
/// of the first assistant `reply`).
pub(crate) async fn generate(
    settings: &AutoTitleSettings,
    prompt: &str,
    reply: Option<&str>,
) -> Result<String, AppError> {
    let provider = settings
        .provider
        .ok_or_else(|| AppError::Conflict("auto title has no model service set up".to_owned()))?;
    let service = settings.service(provider);
    if !provider.is_ready(service) {
        return Err(AppError::Conflict(format!(
            "auto title {} settings are incomplete",
            provider.label()
        )));
    }
    let prompt_excerpt = truncate_chars(prompt.trim(), MAX_PROMPT_CHARS);
    if prompt_excerpt.is_empty() {
        return Err(AppError::InvalidRequest(
            "prompt text is required to generate a title".to_owned(),
        ));
    }
    let reply_excerpt = reply
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| truncate_chars(text, MAX_REPLY_CHARS));

    let request = build_request(
        provider,
        service,
        &settings.language,
        prompt_excerpt,
        reply_excerpt,
    )?;
    let response = request.send().await.map_err(|error| {
        let reason = if error.is_timeout() {
            "the request timed out".to_owned()
        } else {
            error.without_url().to_string()
        };
        AppError::ProviderUnavailable(format!("{}: {reason}", provider.label()))
    })?;
    let status = response.status();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let body = read_limited(provider, response).await?;
    let payload = serde_json::from_slice::<Value>(&body).ok();
    if !status.is_success() {
        let detail = error_detail(payload.as_ref(), &service.api_key);
        return Err(upstream_error(provider, status, retry_after, &detail));
    }
    let raw = payload
        .as_ref()
        .and_then(|payload| extract_text(provider, payload))
        .ok_or_else(|| {
            AppError::ProviderUnavailable(format!(
                "{} returned an unexpected response",
                provider.label()
            ))
        })?;
    clean_title(&raw).ok_or_else(|| {
        AppError::ProviderUnavailable(format!("{} returned an empty title", provider.label()))
    })
}

fn system_prompt(language: &str) -> String {
    let mut text = "Generate a concise, clear conversation title summarizing the user's intent. \
        Keep it short (4 to 24 characters for CJK, or 3 to 8 words for English). \
        Do not wrap in quotes, do not include markdown, prefixes, or trailing punctuation. \
        Reply with ONLY the title."
        .to_owned();
    if language.is_empty() {
        text.push_str(" Use the same language as the user's message.");
    } else {
        text.push_str(" Write the title in language code: ");
        text.push_str(language);
        text.push('.');
    }
    text
}

fn user_prompt(prompt: &str, reply: Option<&str>) -> String {
    match reply {
        Some(reply) if !reply.is_empty() => {
            format!("User message:\n{prompt}\n\nAssistant reply excerpt:\n{reply}")
        }
        _ => prompt.to_owned(),
    }
}

fn build_request(
    provider: AutoTitleProvider,
    service: &ServiceSettings,
    language: &str,
    prompt: &str,
    reply: Option<&str>,
) -> Result<reqwest::RequestBuilder, AppError> {
    let client = http_client()?;
    let base = endpoint(provider, service);
    let model_name = model(provider, service);
    let system = system_prompt(language);
    let user = user_prompt(prompt, reply);

    Ok(match provider {
        AutoTitleProvider::Openai
        | AutoTitleProvider::Deepseek
        | AutoTitleProvider::OpenaiCompatible => {
            let mut body = json!({
                "model": model_name,
                "messages": [
                    { "role": "system", "content": system },
                    { "role": "user", "content": user },
                ],
            });
            if uses_max_completion_tokens(model_name) {
                body["max_completion_tokens"] = json!(128);
            } else {
                body["max_tokens"] = json!(128);
            }
            let mut builder = client.post(format!("{base}/chat/completions")).json(&body);
            if !service.api_key.is_empty() {
                builder = builder.bearer_auth(&service.api_key);
            }
            builder
        }
        AutoTitleProvider::Gemini => {
            let mut url = reqwest::Url::parse(base)
                .map_err(|_| AppError::InvalidRequest("invalid Gemini base URL".to_owned()))?;
            url.path_segments_mut()
                .map_err(|()| AppError::InvalidRequest("invalid Gemini base URL".to_owned()))?
                .pop_if_empty()
                .extend([
                    "models",
                    &format!(
                        "{}:generateContent",
                        model_name.strip_prefix("models/").unwrap_or(model_name)
                    ),
                ]);
            client
                .post(url)
                .header("x-goog-api-key", &service.api_key)
                .json(&json!({
                    "systemInstruction": { "parts": [{ "text": system }] },
                    "contents": [{ "role": "user", "parts": [{ "text": user }] }],
                    "generationConfig": { "maxOutputTokens": 256 },
                }))
        }
    })
}

fn uses_max_completion_tokens(model_name: &str) -> bool {
    let lower = model_name.to_ascii_lowercase();
    lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
        || lower.starts_with("gpt-5")
}

async fn read_limited(
    provider: AutoTitleProvider,
    mut response: reqwest::Response,
) -> Result<Vec<u8>, AppError> {
    let mut body = Vec::new();
    loop {
        let chunk = response.chunk().await.map_err(|error| {
            AppError::ProviderUnavailable(format!("{}: {}", provider.label(), error.without_url()))
        })?;
        let Some(chunk) = chunk else {
            return Ok(body);
        };
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(AppError::ProviderUnavailable(format!(
                "{} returned too much data",
                provider.label()
            )));
        }
        body.extend_from_slice(&chunk);
    }
}

fn extract_text(provider: AutoTitleProvider, payload: &Value) -> Option<String> {
    match provider {
        AutoTitleProvider::Openai
        | AutoTitleProvider::Deepseek
        | AutoTitleProvider::OpenaiCompatible => {
            let content = payload.pointer("/choices/0/message/content")?;
            match content {
                Value::String(text) => Some(text.clone()),
                Value::Array(parts) => Some(
                    parts
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .collect::<String>(),
                ),
                _ => None,
            }
        }
        AutoTitleProvider::Gemini => {
            let parts = payload
                .pointer("/candidates/0/content/parts")
                .and_then(Value::as_array)?;
            // Skip Gemini thought parts (`thought: true`) so only the answer
            // text becomes the title.
            Some(
                parts
                    .iter()
                    .filter(|part| {
                        !part
                            .get("thought")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    })
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<String>(),
            )
        }
    }
}

/// Normalizes a generated or provider-supplied title into a clean single line.
pub(crate) fn clean_title(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut text = line.trim();
    // Strip common markdown or label prefixes.
    loop {
        let stripped = text
            .trim_start_matches('#')
            .trim_start_matches(['-', '*', '•'])
            .trim();
        let stripped = strip_prefix_ci(stripped, "title:")
            .or_else(|| stripped.strip_prefix("标题："))
            .or_else(|| stripped.strip_prefix("标题:"))
            .map(str::trim)
            .unwrap_or(stripped);
        if stripped.len() == text.len() {
            break;
        }
        text = stripped;
    }
    // Strip matching outer quotes/brackets and trailing sentence punctuation.
    loop {
        let next = strip_matching_pair(text)
            .trim()
            .trim_end_matches(['.', '。', '!', '！', '?', '？', ':', '：', ';', '；'])
            .trim();
        if next.len() == text.len() {
            break;
        }
        text = next;
    }
    // Collapse whitespace and drop control characters.
    let collapsed = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>();
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bounded = truncate_chars(trimmed, MAX_TITLE_CHARS).trim_end();
    (!bounded.is_empty()).then(|| bounded.to_owned())
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn strip_matching_pair(text: &str) -> &str {
    const PAIRS: [(char, char); 7] = [
        ('"', '"'),
        ('\'', '\''),
        ('`', '`'),
        ('「', '」'),
        ('《', '》'),
        ('“', '”'),
        ('‘', '’'),
    ];
    for (open, close) in PAIRS {
        if let Some(inner) = text.strip_prefix(open).and_then(|s| s.strip_suffix(close)) {
            return inner;
        }
    }
    text
}

fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

fn error_detail(payload: Option<&Value>, api_key: &str) -> String {
    let Some(payload) = payload else {
        return String::new();
    };
    let raw = payload
        .pointer("/error/message")
        .or_else(|| payload.get("message"))
        .or_else(|| payload.get("error"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let redacted = if api_key.is_empty() {
        raw.to_owned()
    } else {
        raw.replace(api_key, "[redacted]")
    };
    redacted
        .chars()
        .filter(|value| !value.is_control())
        .take(MAX_DETAIL_CHARS)
        .collect()
}

/// Never 401/403: clients take those for a failed device signature.
fn upstream_error(
    provider: AutoTitleProvider,
    status: reqwest::StatusCode,
    retry_after: Option<u64>,
    detail: &str,
) -> AppError {
    let label = provider.label();
    let suffix = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    match status.as_u16() {
        401 | 403 => AppError::Conflict(format!("{label} refused the API key{suffix}")),
        429 => AppError::RateLimited {
            message: format!("{label} is rate limiting this key{suffix}"),
            retry_after_secs: retry_after.unwrap_or(5),
        },
        400..=499 => AppError::InvalidRequest(format!("{label} returned HTTP {status}{suffix}")),
        _ => AppError::ProviderUnavailable(format!("{label} returned HTTP {status}{suffix}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Request;
    use axum::http::StatusCode;
    use std::sync::Arc;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("todex-auto-title-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn clean_title_strips_quotes_prefixes_and_punctuation() {
        assert_eq!(
            clean_title("  \"排查 TodeX Desktop 渲染加载失败。\" \n多余说明").as_deref(),
            Some("排查 TodeX Desktop 渲染加载失败")
        );
        assert_eq!(
            clean_title("# Title: `Fix WebView reload!`").as_deref(),
            Some("Fix WebView reload")
        );
        assert_eq!(
            clean_title("标题：《优化侧边栏布局》；").as_deref(),
            Some("优化侧边栏布局")
        );
        assert_eq!(clean_title("   \n  "), None);
    }

    #[test]
    fn settings_roundtrip_masks_and_keeps_key_on_same_endpoint() {
        let dir = temp_dir();
        let mut initial = AutoTitleSettings {
            enabled: true,
            provider: Some(AutoTitleProvider::Openai),
            language: "zh".to_owned(),
            ..Default::default()
        };
        initial.openai.api_key = "sk-test-123".to_owned();
        save(&dir, initial).unwrap();

        let view = load(&dir).unwrap().view();
        assert!(view.ready);
        assert_eq!(view.settings.openai.api_key, MASKED_SECRET);

        // Saving back with the masked key on the same endpoint keeps the key.
        let mut update = view.settings;
        update.openai.model = "gpt-4o-mini".to_owned();
        let saved = save(&dir, update).unwrap();
        assert_eq!(saved.openai.api_key, "sk-test-123");

        // Changing base URL with the masked key is rejected.
        let mut redirected = saved.view().settings;
        redirected.openai.base_url = "https://other.example/v1".to_owned();
        let err = save(&dir, redirected).unwrap_err();
        assert!(matches!(err, AppError::InvalidRequest(_)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn generate_supports_openai_and_gemini_endpoints() {
        async fn mock_server(
            handler: impl Fn(String, String) -> (StatusCode, Value) + Send + Sync + 'static,
        ) -> String {
            let handler = Arc::new(handler);
            let app = axum::Router::new().fallback(move |req: Request| {
                let handler = handler.clone();
                async move {
                    let path = req.uri().path().to_owned();
                    let auth = req
                        .headers()
                        .get("authorization")
                        .or_else(|| req.headers().get("x-goog-api-key"))
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let (status, body) = handler(path, auth);
                    (status, axum::Json(body))
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            format!("http://{addr}")
        }

        let base = mock_server(|path, auth| {
            if path.ends_with("/chat/completions") {
                assert_eq!(auth, "Bearer secret-openai");
                (
                    StatusCode::OK,
                    json!({
                        "choices": [{
                            "message": { "content": "「修复渲染进程加载失败」" }
                        }]
                    }),
                )
            } else if path.contains(":generateContent") {
                assert_eq!(auth, "secret-gemini");
                (
                    StatusCode::OK,
                    json!({
                        "candidates": [{
                            "content": {
                                "parts": [
                                    { "thought": true, "text": "thinking..." },
                                    { "text": "Fix renderer load error." }
                                ]
                            }
                        }]
                    }),
                )
            } else {
                (StatusCode::NOT_FOUND, json!({}))
            }
        })
        .await;

        let mut openai_settings = AutoTitleSettings {
            enabled: true,
            provider: Some(AutoTitleProvider::Openai),
            ..Default::default()
        };
        openai_settings.openai.api_key = "secret-openai".to_owned();
        openai_settings.openai.base_url = format!("{base}/v1");
        let title = generate(
            &openai_settings,
            "TodeX renderer failed to load -102 ERR_CONNECTION_REFUSED",
            None,
        )
        .await
        .unwrap();
        assert_eq!(title, "修复渲染进程加载失败");

        let mut gemini_settings = AutoTitleSettings {
            enabled: true,
            provider: Some(AutoTitleProvider::Gemini),
            ..Default::default()
        };
        gemini_settings.gemini.api_key = "secret-gemini".to_owned();
        gemini_settings.gemini.base_url = format!("{base}/v1beta");
        let title = generate(
            &gemini_settings,
            "TodeX renderer failed to load -102 ERR_CONNECTION_REFUSED",
            None,
        )
        .await
        .unwrap();
        assert_eq!(title, "Fix renderer load error");
    }
}
