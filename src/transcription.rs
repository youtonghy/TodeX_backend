//! Speech to text for the clients' voice input.
//!
//! A client records a short clip, sends it as 16-bit PCM WAV and gets the
//! transcript back; the daemon calls the speech service the user picked, so
//! API keys stay in `<data_dir>/transcription.json` (0600) and never reach a
//! client. WAV is the one format all three services accept (DeepSeek takes
//! only WAV and Ogg Opus). Audio is never written to disk or logged.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::body::Bytes;
use base64::Engine as _;
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent_providers::MASKED_SECRET;
use crate::error::AppError;

const STORE_FILE: &str = "transcription.json";
const STORE_VERSION: u32 = 1;

/// One clip fits one signed request body, and DeepSeek's own file limit.
pub(crate) const MAX_AUDIO_BYTES: usize = 8 * 1024 * 1024;
const DEEPSEEK_MAX_MS: u64 = 120_000;
const DEFAULT_MAX_MS: u64 = 240_000;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_DETAIL_CHARS: usize = 300;
const MAX_FIELD_CHARS: usize = 2048;

const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com/v1";
const OPENAI_MODEL: &str = "gpt-transcribe";
const GEMINI_MODEL: &str = "gemini-3.5-transcribe";

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TranscriptionProvider {
    Openai,
    Gemini,
    Deepseek,
}

impl TranscriptionProvider {
    fn label(self) -> &'static str {
        match self {
            Self::Openai => "OpenAI",
            Self::Gemini => "Gemini",
            Self::Deepseek => "DeepSeek",
        }
    }

    fn default_base_url(self) -> &'static str {
        match self {
            Self::Openai => OPENAI_BASE_URL,
            Self::Gemini => GEMINI_BASE_URL,
            Self::Deepseek => DEEPSEEK_BASE_URL,
        }
    }

    fn default_model(self) -> Option<&'static str> {
        match self {
            Self::Openai => Some(OPENAI_MODEL),
            Self::Gemini => Some(GEMINI_MODEL),
            Self::Deepseek => None,
        }
    }

    /// The longest clip the service (or one request body) takes.
    fn max_duration_ms(self) -> u64 {
        match self {
            Self::Deepseek => DEEPSEEK_MAX_MS,
            Self::Openai | Self::Gemini => DEFAULT_MAX_MS,
        }
    }
}

/// One service's connection. Empty `base_url` and `model` mean the default.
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
pub(crate) struct TranscriptionSettings {
    /// The service in use; `None` turns voice input off.
    #[serde(default)]
    pub provider: Option<TranscriptionProvider>,
    /// Expected language (e.g. `zh`); empty detects it. DeepSeek always
    /// detects the language itself.
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub openai: ServiceSettings,
    #[serde(default)]
    pub gemini: ServiceSettings,
    #[serde(default)]
    pub deepseek: ServiceSettings,
}

#[derive(Serialize, Deserialize)]
struct StoreData {
    version: u32,
    settings: TranscriptionSettings,
}

/// What clients see: keys masked, plus what they need to record a clip.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TranscriptionView {
    #[serde(flatten)]
    pub settings: TranscriptionSettings,
    /// Whether the picked service has what it needs to transcribe.
    pub ready: bool,
    /// Longest clip the picked service takes.
    pub max_duration_ms: u64,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Transcript {
    pub text: String,
    pub provider: TranscriptionProvider,
    pub duration_ms: u64,
}

impl TranscriptionSettings {
    fn service(&self, provider: TranscriptionProvider) -> &ServiceSettings {
        match provider {
            TranscriptionProvider::Openai => &self.openai,
            TranscriptionProvider::Gemini => &self.gemini,
            TranscriptionProvider::Deepseek => &self.deepseek,
        }
    }

    fn services_mut(&mut self) -> [(TranscriptionProvider, &mut ServiceSettings); 3] {
        [
            (TranscriptionProvider::Openai, &mut self.openai),
            (TranscriptionProvider::Gemini, &mut self.gemini),
            (TranscriptionProvider::Deepseek, &mut self.deepseek),
        ]
    }

    pub(crate) fn view(mut self) -> TranscriptionView {
        let ready = self
            .provider
            .is_some_and(|provider| !self.service(provider).api_key.is_empty());
        for (_, service) in self.services_mut() {
            if !service.api_key.is_empty() {
                service.api_key = MASKED_SECRET.to_owned();
            }
        }
        TranscriptionView {
            ready,
            max_duration_ms: self
                .provider
                .map_or(DEFAULT_MAX_MS, TranscriptionProvider::max_duration_ms),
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

pub(crate) fn load(data_dir: &Path) -> Result<TranscriptionSettings, AppError> {
    let path = store_path(data_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(TranscriptionSettings::default());
        }
        Err(error) => return Err(error.into()),
    };
    // The parse error is left out of the message: it can quote the file.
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

/// Stores `input`; a masked key keeps the stored one. A kept key only goes
/// to the address it was entered for, so changing the base URL asks for the
/// key again instead of sending it to a new host.
pub(crate) fn save(
    data_dir: &Path,
    mut input: TranscriptionSettings,
) -> Result<TranscriptionSettings, AppError> {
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

fn endpoint(provider: TranscriptionProvider, service: &ServiceSettings) -> &str {
    if service.base_url.is_empty() {
        provider.default_base_url()
    } else {
        &service.base_url
    }
}

fn model(provider: TranscriptionProvider, service: &ServiceSettings) -> &str {
    if service.model.is_empty() {
        provider.default_model().unwrap_or_default()
    } else {
        &service.model
    }
}

/// The clip's length, after checking it is 16-bit PCM WAV.
fn wav_duration_ms(audio: &[u8]) -> Result<u64, AppError> {
    let invalid = || AppError::InvalidRequest("the audio must be 16-bit PCM WAV".to_owned());
    if audio.len() < 12 || &audio[..4] != b"RIFF" || &audio[8..12] != b"WAVE" {
        return Err(invalid());
    }
    let mut rest = &audio[12..];
    let mut byte_rate = None;
    while rest.len() >= 8 {
        let size = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
        let (id, body) = (&rest[..4], &rest[8..]);
        match id {
            b"fmt " => {
                if size < 16 || body.len() < 16 {
                    return Err(invalid());
                }
                let short = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
                let channels = u64::from(short(2));
                let rate = u64::from(u32::from_le_bytes([body[4], body[5], body[6], body[7]]));
                if short(0) != 1 || short(14) != 16 || !(1..=2).contains(&channels) || rate == 0 {
                    return Err(invalid());
                }
                byte_rate = Some(rate * channels * 2);
            }
            b"data" => {
                let byte_rate = byte_rate.ok_or_else(invalid)?;
                let bytes = size.min(body.len()) as u64;
                if bytes == 0 {
                    return Err(AppError::InvalidRequest("the audio is empty".to_owned()));
                }
                return Ok(bytes * 1000 / byte_rate);
            }
            _ => {}
        }
        // Chunks are padded to an even length.
        rest = body
            .get(size.saturating_add(size & 1)..)
            .unwrap_or_default();
    }
    Err(invalid())
}

/// Redirects are not followed: they would carry the Gemini key header and
/// the recording to another host.
fn http_client() -> Result<&'static reqwest::Client, AppError> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TRANSCRIBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| {
            AppError::ProviderUnavailable(format!("HTTP client unavailable: {error}"))
        })?;
    Ok(CLIENT.get_or_init(|| client))
}

/// Transcribes one WAV clip with the picked service.
pub(crate) async fn transcribe(
    settings: &TranscriptionSettings,
    audio: Bytes,
) -> Result<Transcript, AppError> {
    let provider = settings
        .provider
        .ok_or_else(|| AppError::Conflict("voice input has no speech service set up".to_owned()))?;
    let service = settings.service(provider);
    if service.api_key.is_empty() {
        return Err(AppError::Conflict(format!(
            "voice input has no {} API key",
            provider.label()
        )));
    }
    if audio.len() > MAX_AUDIO_BYTES {
        return Err(AppError::PayloadTooLarge(
            "a recording is limited to 8 MiB".to_owned(),
        ));
    }
    let duration_ms = wav_duration_ms(&audio)?;
    if duration_ms > provider.max_duration_ms() {
        return Err(AppError::PayloadTooLarge(format!(
            "{} takes recordings of up to {} seconds",
            provider.label(),
            provider.max_duration_ms() / 1000
        )));
    }
    let request = request(provider, service, &settings.language, audio)?;
    let response = request.send().await.map_err(|error| {
        // `without_url`: the address is the user's, not part of the failure.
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
    let text = payload
        .as_ref()
        .and_then(|payload| transcript_text(provider, payload))
        .ok_or_else(|| {
            AppError::ProviderUnavailable(format!(
                "{} returned an unexpected response",
                provider.label()
            ))
        })?;
    Ok(Transcript {
        text: text.trim().to_owned(),
        provider,
        duration_ms,
    })
}

fn request(
    provider: TranscriptionProvider,
    service: &ServiceSettings,
    language: &str,
    audio: Bytes,
) -> Result<reqwest::RequestBuilder, AppError> {
    let client = http_client()?;
    let base = endpoint(provider, service);
    let model = model(provider, service);
    let file = |audio: Bytes| {
        let length = audio.len() as u64;
        Part::stream_with_length(audio, length)
            .file_name("speech.wav")
            .mime_str("audio/wav")
            .map_err(|error| AppError::Anyhow(error.into()))
    };
    Ok(match provider {
        TranscriptionProvider::Openai => {
            let mut form = Form::new()
                .text("model", model.to_owned())
                .text("response_format", "json")
                .part("file", file(audio)?);
            if !language.is_empty() {
                // `gpt-transcribe` replaced the singular field with a list.
                let field = if model == OPENAI_MODEL {
                    "languages[]"
                } else {
                    "language"
                };
                form = form.text(field, language.to_owned());
            }
            client
                .post(format!("{base}/audio/transcriptions"))
                .bearer_auth(&service.api_key)
                .multipart(form)
        }
        TranscriptionProvider::Deepseek => client
            .post(format!("{base}/tools/asr"))
            .bearer_auth(&service.api_key)
            .multipart(Form::new().part("file", file(audio)?)),
        TranscriptionProvider::Gemini => {
            let mut url = reqwest::Url::parse(base)
                .map_err(|_| AppError::InvalidRequest("invalid Gemini base URL".to_owned()))?;
            // A pushed segment is escaped, so a model name cannot change the path.
            url.path_segments_mut()
                .map_err(|()| AppError::InvalidRequest("invalid Gemini base URL".to_owned()))?
                .pop_if_empty()
                .extend([
                    "models",
                    &format!(
                        "{}:generateContent",
                        model.strip_prefix("models/").unwrap_or(model)
                    ),
                ]);
            let languages = if language.is_empty() {
                vec![]
            } else {
                vec![language]
            };
            client
                .post(url)
                .header("x-goog-api-key", &service.api_key)
                .json(&json!({
                    "contents": [{ "parts": [{ "inlineData": {
                        "mimeType": "audio/wav",
                        "data": base64::engine::general_purpose::STANDARD.encode(&audio),
                    } }] }],
                    "generationConfig": {
                        "audioTranscriptionConfig": { "languageCodes": languages },
                    },
                }))
        }
    })
}

async fn read_limited(
    provider: TranscriptionProvider,
    mut response: reqwest::Response,
) -> Result<Vec<u8>, AppError> {
    let mut body = Vec::new();
    loop {
        let chunk = response.chunk().await.map_err(|error| {
            AppError::ProviderUnavailable(format!("{}: {}", provider.label(), error.without_url()))
        })?;
        let Some(chunk) = chunk else { return Ok(body) };
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(AppError::ProviderUnavailable(format!(
                "{} returned too much data",
                provider.label()
            )));
        }
        body.extend_from_slice(&chunk);
    }
}

fn transcript_text(provider: TranscriptionProvider, payload: &Value) -> Option<String> {
    match provider {
        TranscriptionProvider::Openai | TranscriptionProvider::Deepseek => {
            payload.get("text")?.as_str().map(str::to_owned)
        }
        TranscriptionProvider::Gemini => {
            let candidate = payload.get("candidates")?.get(0)?;
            // A silent clip ends normally without any parts.
            let Some(parts) = candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
            else {
                return (candidate.get("finishReason").and_then(Value::as_str) == Some("STOP"))
                    .then(String::new);
            };
            Some(
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect(),
            )
        }
    }
}

/// The service's own explanation, shortened, with the key removed in case
/// the service echoes it.
fn error_detail(payload: Option<&Value>, api_key: &str) -> String {
    let Some(payload) = payload else {
        return String::new();
    };
    payload
        .pointer("/error/message")
        .or_else(|| payload.get("message"))
        .or_else(|| payload.get("error"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .replace(api_key, "[redacted]")
        .chars()
        .filter(|value| !value.is_control())
        .take(MAX_DETAIL_CHARS)
        .collect()
}

/// Never 401/403: clients take those for a failed device signature.
fn upstream_error(
    provider: TranscriptionProvider,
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
        413 => AppError::PayloadTooLarge(format!("{label} refused the recording{suffix}")),
        429 => AppError::RateLimited {
            message: format!("{label} is rate limiting this key{suffix}"),
            retry_after_secs: retry_after.unwrap_or(5),
        },
        400..=499 => AppError::InvalidRequest(format!("{label} returned HTTP {status}{suffix}")),
        _ => AppError::ProviderUnavailable(format!("{label} returned HTTP {status}{suffix}")),
    }
}

#[cfg(test)]
pub(crate) fn test_wav(milliseconds: usize) -> Vec<u8> {
    let data = vec![0u8; 16 * milliseconds * 2];
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
    wav.extend_from_slice(&data);
    wav
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Request;
    use axum::http::StatusCode;
    use std::sync::Arc;

    fn temp_dir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("todex-transcription-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn settings(provider: TranscriptionProvider, base_url: &str) -> TranscriptionSettings {
        let service = ServiceSettings {
            api_key: "secret-key".to_owned(),
            base_url: base_url.to_owned(),
            model: String::new(),
        };
        TranscriptionSettings {
            provider: Some(provider),
            language: "zh".to_owned(),
            openai: service.clone(),
            gemini: service.clone(),
            deepseek: service,
        }
    }

    struct Seen {
        path: String,
        auth: String,
        body: String,
    }

    /// A speech service that answers every request with `answer`.
    async fn service(status: StatusCode, answer: Value) -> (String, Arc<Mutex<Option<Seen>>>) {
        let seen = Arc::new(Mutex::new(None));
        let record = seen.clone();
        let app = axum::Router::new().fallback(move |request: Request| {
            let (record, answer) = (record.clone(), answer.clone());
            async move {
                let (parts, body) = request.into_parts();
                let header = |name: &str| {
                    parts
                        .headers
                        .get(name)
                        .map(|value| value.to_str().unwrap().to_owned())
                };
                let auth = header("authorization")
                    .or_else(|| header("x-goog-api-key"))
                    .unwrap_or_default();
                let path = parts.uri.path().to_owned();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                *record.lock().unwrap() = Some(Seen {
                    path,
                    auth,
                    body: String::from_utf8_lossy(&body).into_owned(),
                });
                (status, axum::Json(answer))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}/v1"), seen)
    }

    #[tokio::test]
    async fn each_service_gets_its_own_request_shape() {
        for (provider, answer, path, auth, expected) in [
            (
                TranscriptionProvider::Openai,
                json!({ "text": " 你好 ", "languages": [] }),
                "/v1/audio/transcriptions",
                "Bearer secret-key",
                vec!["gpt-transcribe", "name=\"languages[]\"", "audio/wav"],
            ),
            (
                TranscriptionProvider::Deepseek,
                json!({ "request_id": "r", "text": "你好", "duration_ms": 1000 }),
                "/v1/tools/asr",
                "Bearer secret-key",
                vec!["name=\"file\"; filename=\"speech.wav\""],
            ),
            (
                TranscriptionProvider::Gemini,
                json!({ "candidates": [{ "content": { "parts": [{ "text": "你" }, { "text": "好" }] } }] }),
                "/v1/models/gemini-3.5-transcribe:generateContent",
                "secret-key",
                vec![
                    "\"languageCodes\":[\"zh\"]",
                    "\"mimeType\":\"audio/wav\"",
                    "UklGR",
                ],
            ),
        ] {
            let (base, seen) = service(StatusCode::OK, answer).await;
            let transcript = transcribe(&settings(provider, &base), test_wav(1000).into())
                .await
                .unwrap();
            assert_eq!(transcript.text, "你好");
            assert_eq!(transcript.duration_ms, 1000);
            let seen = seen.lock().unwrap().take().unwrap();
            assert_eq!(seen.path, path);
            assert_eq!(seen.auth, auth);
            for part in expected {
                assert!(seen.body.contains(part), "{provider:?}: {part}");
            }
        }
    }

    #[tokio::test]
    async fn service_failures_never_look_like_a_failed_device_signature() {
        for (status, code) in [
            (StatusCode::UNAUTHORIZED, "CONFLICT"),
            (StatusCode::FORBIDDEN, "CONFLICT"),
            (StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE"),
            (StatusCode::TOO_MANY_REQUESTS, "RATE_LIMITED"),
            (StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
            (StatusCode::SERVICE_UNAVAILABLE, "PROVIDER_UNAVAILABLE"),
        ] {
            let (base, _) = service(
                status,
                json!({ "error": { "message": "bad secret-key given" } }),
            )
            .await;
            let error = transcribe(
                &settings(TranscriptionProvider::Openai, &base),
                test_wav(100).into(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code(), code, "{status}");
            let message = error.to_string();
            assert!(message.contains("bad [redacted] given"), "{message}");
        }
    }

    #[tokio::test]
    async fn recordings_are_checked_before_they_are_sent() {
        let unreachable = "http://127.0.0.1:1/v1";
        let deepseek = settings(TranscriptionProvider::Deepseek, unreachable);
        let code = |result: Result<Transcript, AppError>| result.unwrap_err().code();
        assert_eq!(
            code(transcribe(&deepseek, test_wav(121_000).into()).await),
            "PAYLOAD_TOO_LARGE"
        );
        for bad in [b"webm".to_vec(), test_wav(0), {
            let mut float = test_wav(10);
            float[20] = 3;
            float
        }] {
            assert_eq!(
                code(transcribe(&deepseek, bad.into()).await),
                "INVALID_REQUEST"
            );
        }
        assert_eq!(
            code(transcribe(&TranscriptionSettings::default(), test_wav(10).into()).await),
            "CONFLICT"
        );
        assert_eq!(wav_duration_ms(&test_wav(121_000)).unwrap(), 121_000);
    }

    #[test]
    fn keys_are_masked_and_kept_only_for_the_same_address() {
        let dir = temp_dir();
        assert!(!load(&dir).unwrap().view().ready);
        let saved = save(&dir, settings(TranscriptionProvider::Deepseek, "")).unwrap();
        let view = saved.view();
        assert!(view.ready);
        assert_eq!(view.max_duration_ms, DEEPSEEK_MAX_MS);
        assert!(!serde_json::to_string(&view).unwrap().contains("secret-key"));

        // Writing the masked view back keeps the stored keys.
        let mut edited = view.settings;
        edited.provider = Some(TranscriptionProvider::Openai);
        edited.openai.model = " whisper-1 ".to_owned();
        save(&dir, edited.clone()).unwrap();
        let stored = load(&dir).unwrap();
        assert_eq!(stored.openai.api_key, "secret-key");
        assert_eq!(stored.openai.model, "whisper-1");

        edited.openai.base_url = "https://elsewhere.example/v1".to_owned();
        assert!(matches!(
            save(&dir, edited.clone()),
            Err(AppError::InvalidRequest(_))
        ));
        edited.openai.api_key = String::new();
        save(&dir, edited.clone()).unwrap();
        assert!(!load(&dir).unwrap().view().ready);
        edited.openai.api_key = MASKED_SECRET.to_owned();
        assert!(save(&dir, edited.clone()).is_err(), "no key to keep");

        edited.openai.api_key = "new".to_owned();
        for bad in ["ftp://x", "https://user:pw@x/v1", "https://x/v1?key=1"] {
            edited.openai.base_url = bad.to_owned();
            assert!(save(&dir, edited.clone()).is_err(), "{bad}");
        }
        let _ = fs::remove_dir_all(dir);
    }
}
