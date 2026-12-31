use axum::extract::ws::Message;
use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::process::Command as StdCommand;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tower::ServiceExt;
use uuid::Uuid;

use super::*;
use crate::config::{AgentConfig, Config, PairingEncryption, SecurityConfig};
use crate::conversation::{ConversationEvent, ConversationManifest, ProviderKind};
use crate::conversation::{ConversationEventHub, ConversationStore};
use crate::device_auth::test_support::TestDevice;
use crate::server::ws::socket::{send_with_deadline, Outbound, SendFailure};
use crate::time::TimestampExt;
use crate::workspace_paths::canonical_workspace_roots;
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, Semaphore};

#[cfg(unix)]
#[tokio::test]
async fn private_create_needs_a_workspace_and_echoes_ephemeral() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("todex-v2-private-{}", uuid::Uuid::new_v4()));
    let workspace = root.join("workspaces").join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let codex = root.join("codex");
    std::fs::write(&codex, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut config = Config {
        data_dir: root.join("data"),
        workspace_roots: vec![root.join("workspaces")],
        ..Config::default()
    };
    config.agent.codex_bin = codex.display().to_string();
    let state = AppState::new_for_tests(config).await.unwrap();
    let request =
        |body: Value| -> CreateConversationRequest { serde_json::from_value(body).unwrap() };
    for body in [
        json!({"provider": "codex", "scratchWorkspace": true, "ephemeral": true}),
        json!({"provider": "codex", "ephemeral": true}),
        json!({"provider": "grok-build", "workspace": workspace, "ephemeral": true}),
    ] {
        let error = create_requested_conversation(&state, "local", request(body.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "INVALID_REQUEST", "{body}: {error}");
    }
    let manifest = create_requested_conversation(
        &state,
        "local",
        request(json!({"provider": "codex", "workspace": workspace, "ephemeral": true})),
    )
    .await
    .unwrap();
    assert_eq!(serde_json::to_value(&manifest).unwrap()["ephemeral"], true);
    let normal = create_requested_conversation(
        &state,
        "local",
        request(json!({"provider": "codex", "workspace": workspace})),
    )
    .await
    .unwrap();
    assert!(serde_json::to_value(&normal)
        .unwrap()
        .get("ephemeral")
        .is_none());
    state
        .conversations
        .delete_owned("local", &manifest.id)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// A websocket half whose peer never drains: every send stays pending.
struct StalledSink;

impl futures_util::Sink<Message> for StalledSink {
    type Error = axum::Error;

    fn poll_ready(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Pending
    }

    fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
        unreachable!("poll_ready never admits an item")
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Pending
    }

    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Pending
    }
}

#[tokio::test]
async fn socket_send_to_a_stalled_peer_hits_the_deadline() {
    let mut sink = StalledSink;
    let result = send_with_deadline(
        Duration::from_millis(20),
        sink.send(Message::Ping(Default::default())),
    )
    .await;
    assert_eq!(result, Err(SendFailure::Stalled));
}

#[tokio::test]
async fn queue_send_distinguishes_a_full_queue_from_a_closed_one() {
    let (outgoing, receiver) = mpsc::channel::<Outbound>(1);
    send_with_deadline(Duration::from_millis(20), outgoing.send(json!(1).into()))
        .await
        .unwrap();
    let full = send_with_deadline(Duration::from_millis(20), outgoing.send(json!(2).into())).await;
    assert_eq!(full, Err(SendFailure::Stalled));
    drop(receiver);
    let closed =
        send_with_deadline(Duration::from_millis(20), outgoing.send(json!(3).into())).await;
    assert_eq!(closed, Err(SendFailure::Closed));
}

/// Enroll a deterministic test device against the state's data directory.
/// The authenticator reloads the registry file when it changes on disk, so
/// enrolling after `AppState::new` is enough.
fn enroll(data_dir: &Path) -> TestDevice {
    let device = TestDevice::new(11);
    device.enroll(data_dir);
    device
}

#[tokio::test]
async fn conversation_list_leaves_agent_call_children_out_unless_asked() {
    let root = std::env::temp_dir().join(format!("todex-v2-children-{}", Uuid::new_v4()));
    let workspace = root.join("workspaces").join("project");
    fs::create_dir_all(&workspace).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let mut config = Config {
        data_dir: root.join("data"),
        workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
        ..Config::default()
    };
    config.security.enable_auth = true;
    config.agent.codex_bin = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let state = AppState::new_for_tests(config).await.unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let parent = state
        .conversations
        .create_owned("local", ProviderKind::Codex, workspace.clone(), None, None)
        .await
        .unwrap();
    let child = state
        .conversations
        .create_child_owned(
            "local",
            ProviderKind::Codex,
            workspace,
            None,
            None,
            &parent.id,
            None,
        )
        .await
        .unwrap();
    let get = |uri: String| {
        let app = app.clone();
        let request = signed_request(&device, "GET", &uri, "");
        async move {
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                    .unwrap();
            body
        }
    };
    let ids = |body: &Value| {
        body["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|manifest| manifest["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let listed = get("/v2/conversations".to_owned()).await;
    assert_eq!(ids(&listed), std::slice::from_ref(&parent.id));
    assert!(listed["conversations"][0]
        .get("parentConversationId")
        .is_none());
    let all = get("/v2/conversations?includeChildren=true".to_owned()).await;
    let mut all_ids = ids(&all);
    all_ids.sort();
    let mut expected = vec![parent.id.clone(), child.id.clone()];
    expected.sort();
    assert_eq!(all_ids, expected);
    let listed_child = all["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|manifest| manifest["id"] == child.id.as_str())
        .unwrap();
    assert_eq!(listed_child["parentConversationId"], parent.id.as_str());
    // A child is still reachable by id.
    let fetched = get(format!("/v2/conversations/{}", child.id)).await;
    assert_eq!(fetched["parentConversationId"], parent.id.as_str());
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn container_deployment_publishes_mappings_and_refuses_image_cli_changes() {
    let root = std::env::temp_dir().join(format!("todex-v2-container-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspace");
    fs::create_dir_all(&workspace_root).unwrap();
    let executable = std::env::current_exe().unwrap();
    let mut config = Config {
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root.clone()],
        deployment: crate::config::DeploymentConfig {
            kind: crate::config::Deployment::Container,
            advertise_url: Some("http://127.0.0.1:7345".to_owned()),
            image_cli_dirs: vec![executable.parent().unwrap().to_path_buf()],
            path_mappings: vec![crate::config::PathMapping {
                host_path: r"C:\Users\me\code".to_owned(),
                backend_path: workspace_root.join("code").display().to_string(),
            }],
        },
        ..Config::default()
    };
    config.agent.codex_bin = executable.display().to_string();
    let state = AppState::new_for_tests(config).await.unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);
    let read = |response: axum::response::Response| async move {
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice::<Value>(&body).unwrap())
    };

    let (_, anonymous) = read(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/v2/version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(anonymous["deployment"], "container");
    assert!(anonymous.get("pathMappings").is_none());
    assert!(anonymous.get("data_dir").is_none());

    let (_, signed) = read(
        app.clone()
            .oneshot(signed_request(&device, "GET", "/v2/version", ""))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(signed["deployment"], "container");
    assert_eq!(
        signed["pathMappings"],
        json!([{
            "hostPath": r"C:\Users\me\code",
            "backendPath": workspace_root.join("code").display().to_string(),
        }])
    );

    for action in ["upgrade", "install"] {
        let uri = format!("/v2/providers/codex/{action}");
        let (status, body) = read(
            app.clone()
                .oneshot(signed_request(&device, "POST", &uri, ""))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{action}: {body}");
        assert_eq!(body["code"], "CLI_MANAGED_BY_IMAGE", "{action}");
    }
    let _ = fs::remove_dir_all(root);
}

fn signed_request(device: &TestDevice, method: &str, uri: &str, body: &str) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    for (name, value) in device.sign(method, uri, body.as_bytes()) {
        builder = builder.header(name, value);
    }
    builder.body(Body::from(body.to_owned())).unwrap()
}

/// Buffer an already-built request body and attach a device signature.
/// Keeps the existing builder-style test bodies intact.
async fn resign(device: &TestDevice, request: Request<Body>) -> Request<Body> {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 32 * 1024 * 1024).await.unwrap();
    let mut request = Request::from_parts(parts, Body::from(bytes.clone()));
    let uri = request.uri().to_string();
    let method = request.method().as_str().to_owned();
    for (name, value) in device.sign(&method, &uri, &bytes) {
        request.headers_mut().insert(name, value.parse().unwrap());
    }
    request
}

#[cfg(unix)]
#[tokio::test]
async fn git_workspace_operations_require_auth_and_idle_agent() {
    let root = std::env::temp_dir().join(format!("todex-v2-git-workspace-{}", Uuid::new_v4()));
    let workspace = root.join("workspaces/project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".into(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![root.join("workspaces")],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".into(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: vec![],
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let app = crate::server::loopback_test_router(state.clone());
    let device = enroll(&root.join("data"));
    let request = |device: Option<&TestDevice>, operation: Value| {
        let body = json!({"workspacePath":workspace, "operation":operation}).to_string();
        match device {
            Some(device) => signed_request(device, "POST", "/v2/git/operation", &body),
            None => Request::builder()
                .method("POST")
                .uri("/v2/git/operation")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        }
    };
    let auth = Some(&device);
    let init = json!({"action":"init"});
    assert_eq!(
        app.clone()
            .oneshot(request(None, init.clone()))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.clone()
            .oneshot(request(auth, json!({"action":"init", "command":"unsafe"})))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.clone()
            .oneshot(request(auth, init))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let read_uri = format!("/v2/git/workspace?workspacePath={}", workspace.display());
    assert_eq!(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri(&read_uri)
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let snapshot = app
        .clone()
        .oneshot(signed_request(&device, "GET", &read_uri, ""))
        .await
        .unwrap();
    assert_eq!(snapshot.status(), StatusCode::OK);
    let payload: Value =
        serde_json::from_slice(&to_bytes(snapshot.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(payload["initialized"], true);
    assert_eq!(payload["branches"], json!([]));
    let status_uri = format!("/v2/git/status?workspacePath={}", workspace.display());
    assert_eq!(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri(&status_uri)
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let status = app
        .clone()
        .oneshot(signed_request(&device, "GET", &status_uri, ""))
        .await
        .unwrap();
    assert_eq!(status.status(), StatusCode::OK);
    let status: Value =
        serde_json::from_slice(&to_bytes(status.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(status["initialized"], true);
    assert_eq!(status["worktreeKind"], "main");
    assert_eq!(status["changedFiles"], 0);
    assert_eq!(status["additions"], 0);
    assert_eq!(status["deletions"], 0);
    assert_eq!(status["statsTruncated"], false);
    assert_eq!(status["upstream"], Value::Null);
    assert_eq!(status["ahead"], Value::Null);
    assert_eq!(status["behind"], Value::Null);
    let log_uri = format!(
        "/v2/git/log?workspacePath={}&skip=0&limit=5",
        workspace.display()
    );
    assert_eq!(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri(&log_uri)
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let log = app
        .clone()
        .oneshot(signed_request(&device, "GET", &log_uri, ""))
        .await
        .unwrap();
    assert_eq!(log.status(), StatusCode::OK);
    let log: Value =
        serde_json::from_slice(&to_bytes(log.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(log["initialized"], true);
    assert_eq!(log["commits"], json!([]));
    assert_eq!(log["hasMore"], false);
    let bad_limit = format!("/v2/git/log?workspacePath={}&limit=0", workspace.display());
    assert_eq!(
        app.clone()
            .oneshot(signed_request(&device, "GET", &bad_limit, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let mut manifest = crate::conversation::ConversationManifest::new(
        ProviderKind::Pi,
        fs::canonicalize(&workspace).unwrap(),
        None,
        None,
    );
    manifest.status = crate::conversation::ConversationStatus::Running;
    ConversationStore::new(state.config.data_dir.clone())
        .await
        .unwrap()
        .create(manifest)
        .await
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(request(auth, json!({"action":"push"})))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let outside = app
        .oneshot(signed_request(
            &device,
            "GET",
            &format!("/v2/git/workspace?workspacePath={}", root.display()),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(outside.status(), StatusCode::FORBIDDEN);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn browser_url_allowlist_accepts_only_loopback_hosts() {
    for url in [
        "http://localhost",
        "http://127.0.0.1:5173",
        "http://[::1]:3000",
    ] {
        let parsed = reqwest::Url::parse(&validate_browser_url(url).unwrap()).unwrap();
        assert!(
            is_allowed_browser_target(&parsed),
            "expected allowed URL: {url}"
        );
    }
    for url in [
        "https://example.com",
        "http://192.168.1.2",
        "http://localhost.evil",
    ] {
        let parsed = reqwest::Url::parse(&validate_browser_url(url).unwrap()).unwrap();
        assert!(
            !is_allowed_browser_target(&parsed),
            "expected blocked URL: {url}"
        );
    }
}

#[tokio::test]
async fn v2_http_requires_auth_and_persists_an_owned_conversation() {
    let root = std::env::temp_dir().join(format!("todex-v2-http-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());

    let unauthenticated = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v2/providers")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    for (method, uri) in [
        ("GET", "/v2/ssh/hosts"),
        ("POST", "/v2/ssh/hosts/web/test"),
        ("POST", "/v2/ssh/keys/id_ed25519/deploy"),
        ("PUT", "/v2/ssh/hosts/web/agent-access"),
        ("GET", "/v2/ssh/settings"),
        ("PUT", "/v2/ssh/settings"),
        ("GET", "/v2/ssh/capabilities"),
        ("GET", "/v2/ssh/agent-output-filter"),
        ("GET", "/v2/ssh/agent-local"),
        ("PUT", "/v2/ssh/agent-local"),
        ("GET", "/v2/ssh/agent-approval"),
        ("PUT", "/v2/ssh/agent-approval"),
        ("PUT", "/v2/ssh/agent-output-filter"),
        ("POST", "/v2/ftp/sites"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }

    let settings = app
        .clone()
        .oneshot(signed_request(&device, "GET", "/v2/ssh/settings", ""))
        .await
        .unwrap();
    assert_eq!(settings.status(), StatusCode::OK);
    let settings_body = to_bytes(settings.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&settings_body).unwrap(),
        json!({
            "serverAliveEnabled": false,
            "serverAliveInterval": 15,
            "serverAliveCountMax": 3,
            "acceptNewHostKeys": true,
            "pqKexPolicy": "prefer",
        })
    );
    let caps = app
        .clone()
        .oneshot(signed_request(&device, "GET", "/v2/ssh/capabilities", ""))
        .await
        .unwrap();
    assert_eq!(caps.status(), StatusCode::OK);
    let caps_body: Value =
        serde_json::from_slice(&to_bytes(caps.into_body(), 4096).await.unwrap()).unwrap();
    assert!(caps_body["postQuantumKexSupported"].is_boolean());
    assert!(caps_body["supportedKeyAlgorithms"].is_array());
    // A body from a client without the host key setting keeps it on.
    let enabled = r#"{"serverAliveEnabled":true,"serverAliveInterval":20,"serverAliveCountMax":4}"#;
    let saved = app
        .clone()
        .oneshot(signed_request(&device, "PUT", "/v2/ssh/settings", enabled))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    let defaults = std::fs::read_to_string(root.join("data/ssh/defaults.conf")).unwrap();
    assert!(defaults.contains("ServerAliveInterval 20\n  ServerAliveCountMax 4\n"));
    let out_of_range =
        r#"{"serverAliveEnabled":true,"serverAliveInterval":1,"serverAliveCountMax":4}"#;
    let rejected = app
        .clone()
        .oneshot(signed_request(
            &device,
            "PUT",
            "/v2/ssh/settings",
            out_of_range,
        ))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

    let filter = app
        .clone()
        .oneshot(signed_request(
            &device,
            "GET",
            "/v2/ssh/agent-output-filter",
            "",
        ))
        .await
        .unwrap();
    assert_eq!(filter.status(), StatusCode::OK);
    let all_on = json!({
        "enabled": true,
        "categories": {
            "privateKey": true, "publicKey": true, "credential": true,
            "bankCard": true, "idCard": true, "proxyCredential": true,
            "urlToken": false, "highEntropy": false, "uuid": false,
            "email": false, "phone": false, "publicIp": false,
        },
        "customKeys": [],
    });
    assert_eq!(
        serde_json::from_slice::<Value>(&to_bytes(filter.into_body(), 4096).await.unwrap())
            .unwrap(),
        all_on
    );
    let mut changed = all_on.clone();
    changed["categories"]["publicKey"] = json!(false);
    changed["categories"]["uuid"] = json!(true);
    changed["customKeys"] = json!(["router_pin"]);
    let saved = app
        .clone()
        .oneshot(signed_request(
            &device,
            "PUT",
            "/v2/ssh/agent-output-filter",
            &changed.to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    let store: Value =
        serde_json::from_slice(&std::fs::read(root.join("data/ssh/store.json")).unwrap()).unwrap();
    assert_eq!(store["agentOutputFilter"], changed);
    // A client that predates the newer switches keeps them as saved.
    let old_client = json!({
        "enabled": true,
        "categories": {
            "privateKey": true, "publicKey": true, "credential": true,
            "bankCard": true, "idCard": true,
        },
    });
    let merged = app
        .clone()
        .oneshot(signed_request(
            &device,
            "PUT",
            "/v2/ssh/agent-output-filter",
            &old_client.to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(merged.status(), StatusCode::OK);
    let merged: Value =
        serde_json::from_slice(&to_bytes(merged.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(merged["categories"]["publicKey"], true);
    assert_eq!(merged["categories"]["uuid"], true);
    assert_eq!(merged["customKeys"], json!(["router_pin"]));
    for invalid in [
        r#"{"enabled":true}"#.to_owned(),
        json!({ "enabled": true, "categories": all_on["categories"], "extra": 1 }).to_string(),
        json!({ "enabled": true, "categories": { "future": true } }).to_string(),
        json!({ "enabled": true, "categories": {}, "customKeys": ["has space"] }).to_string(),
    ] {
        let rejected = app
            .clone()
            .oneshot(signed_request(
                &device,
                "PUT",
                "/v2/ssh/agent-output-filter",
                &invalid,
            ))
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }

    for (method, body, status, expected) in [
        ("GET", "", StatusCode::OK, json!({ "enabled": false })),
        (
            "PUT",
            r#"{"enabled":true}"#,
            StatusCode::OK,
            json!({ "enabled": true }),
        ),
        ("GET", "", StatusCode::OK, json!({ "enabled": true })),
        (
            "PUT",
            r#"{"enabled":true,"x":1}"#,
            StatusCode::BAD_REQUEST,
            Value::Null,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(signed_request(&device, method, "/v2/ssh/agent-local", body))
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{method} {body}");
        if status == StatusCode::OK {
            let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
        }
    }

    for (method, body, status, expected) in [
        (
            "GET",
            "",
            StatusCode::OK,
            json!({ "enabled": true, "scope": "host" }),
        ),
        (
            "PUT",
            r#"{"enabled":true,"scope":"command"}"#,
            StatusCode::OK,
            json!({ "enabled": true, "scope": "command" }),
        ),
        (
            "GET",
            "",
            StatusCode::OK,
            json!({ "enabled": true, "scope": "command" }),
        ),
        (
            "PUT",
            r#"{"enabled":false}"#,
            StatusCode::BAD_REQUEST,
            Value::Null,
        ),
        (
            "PUT",
            r#"{"enabled":true,"scope":"server"}"#,
            StatusCode::BAD_REQUEST,
            Value::Null,
        ),
        (
            "PUT",
            r#"{"enabled":false,"scope":"host","x":1}"#,
            StatusCode::BAD_REQUEST,
            Value::Null,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(signed_request(
                &device,
                method,
                "/v2/ssh/agent-approval",
                body,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{method} {body}");
        if status == StatusCode::OK {
            let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
        }
    }

    let providers = app
        .clone()
        .oneshot(signed_request(&device, "GET", "/v2/providers", ""))
        .await
        .unwrap();
    assert_eq!(providers.status(), StatusCode::OK);
    let providers_body = to_bytes(providers.into_body(), 1024 * 1024).await.unwrap();
    let providers_json: Value = serde_json::from_slice(&providers_body).unwrap();
    let codex_actions = providers_json["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "codex")
        .unwrap()["capabilities"]["controlActions"]
        .as_array()
        .unwrap();
    for action in ["cancel", "interrupt", "followUp", "retry"] {
        assert!(
            codex_actions.iter().any(|value| value == action),
            "missing {action}"
        );
    }

    assert!(codex_actions.iter().any(|value| value == "fork"));
    assert!(codex_actions.iter().any(|value| value == "compact"));
    assert!(!codex_actions.iter().any(|value| value == "resume"));
    for provider in providers_json["providers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|provider| provider["id"] != "codex")
    {
        let actions = provider["capabilities"]["controlActions"]
            .as_array()
            .unwrap();
        assert!(!actions.iter().any(|value| value == "resume"));
        let id = provider["id"].as_str().unwrap();
        assert_eq!(
            actions.iter().any(|value| value == "fork"),
            matches!(id, "claude-code" | "grok-build" | "pi" | "opencode" | "omp")
        );
        assert_eq!(actions.iter().any(|value| value == "compact"), id == "pi");
    }

    let pi_capabilities = &providers_json["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "pi")
        .unwrap()["capabilities"];
    assert_eq!(pi_capabilities["runtimeStop"], true);
    assert_eq!(pi_capabilities["sessionCommands"], true);
    assert_eq!(pi_capabilities["extensionMessages"], true);
    assert!(pi_capabilities["extensionUi"]
        .as_array()
        .unwrap()
        .iter()
        .any(|method| method == "set_editor_text"));

    let create = app
        .clone()
        .oneshot(signed_request(
            &device,
            "POST",
            "/v2/conversations",
            &json!({
                "provider": "codex",
                "workspace": workspace,
                "title": "HTTP fixture",
            })
            .to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(create.status(), StatusCode::OK);
    let created: ConversationManifest =
        serde_json::from_slice(&to_bytes(create.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(created.owner_id, "local");
    let commands = app
        .clone()
        .oneshot(signed_request(
            &device,
            "GET",
            &format!(
                "/v2/providers/commands?conversationId={}&provider=pi&workspace=/untrusted-spoof",
                created.id
            ),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(commands.status(), StatusCode::OK);
    let catalog: Value =
        serde_json::from_slice(&to_bytes(commands.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(catalog["provider"], "codex");
    assert_eq!(catalog["conversationId"], created.id);
    assert_eq!(catalog["catalogSource"], "discovery");
    assert!(!catalog["commands"].as_array().unwrap().is_empty());
    let foreign = state
        .conversations
        .create_owned(
            "other-owner",
            ProviderKind::Pi,
            created.workspace.clone(),
            None,
            None,
        )
        .await
        .unwrap();
    for (method, uri) in [
        (
            "GET",
            format!("/v2/providers/commands?conversationId={}", foreign.id),
        ),
        (
            "POST",
            format!("/v2/conversations/{}/runtime/stop", foreign.id),
        ),
        (
            "POST",
            format!("/v2/conversations/{}/background-tasks/stop", foreign.id),
        ),
    ] {
        let denied = app
            .clone()
            .oneshot(signed_request(&device, method, &uri, ""))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    }
    let pi = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Pi,
            created.workspace.clone(),
            None,
            None,
        )
        .await
        .unwrap();
    let stopped = app
        .clone()
        .oneshot(signed_request(
            &device,
            "POST",
            &format!("/v2/conversations/{}/runtime/stop", pi.id),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(stopped.status(), StatusCode::OK);
    // Only providers that can stop background tasks take the request.
    let unsupported = app
        .clone()
        .oneshot(signed_request(
            &device,
            "POST",
            &format!("/v2/conversations/{}/background-tasks/stop", created.id),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(unsupported.status(), StatusCode::NOT_IMPLEMENTED);

    let replay = app
        .oneshot(signed_request(
            &device,
            "GET",
            &format!(
                "/v2/conversations/{}/events?historyEncryption=1",
                created.id
            ),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);

    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_turns_list_user_messages_and_page_their_events() {
    let root = std::env::temp_dir().join(format!("todex-v2-turns-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let manifest = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace,
            Some("Reverse replay fixture".to_owned()),
            None,
        )
        .await
        .unwrap();
    let store = ConversationStore::new(state.config.data_dir.clone())
        .await
        .unwrap();
    for index in 1..=8 {
        store
            .append(&manifest.id, "fixture.event", json!({ "index": index }))
            .await
            .unwrap();
    }

    let mut prompts = Vec::new();
    for index in 1..=9u64 {
        let (event_type, payload) = if index % 3 == 1 {
            (
                "message.created",
                json!({ "role": "user", "content": format!("prompt {index}") }),
            )
        } else {
            ("fixture.event", json!({ "index": index }))
        };
        let event = store
            .append(&manifest.id, event_type, payload)
            .await
            .unwrap();
        if event_type == "message.created" {
            prompts.push(event.sequence);
        }
    }
    let [first, second, third] = prompts[..] else {
        panic!("three prompts")
    };
    let get = |query: String| {
        let app = app.clone();
        let device = &device;
        let path = format!(
            "/v2/conversations/{}/turns?historyEncryption=1{query}",
            manifest.id
        );
        async move {
            let response = app
                .oneshot(signed_request(device, "GET", &path, ""))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            serde_json::from_slice::<Value>(
                &to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
            )
            .unwrap()
        }
    };
    let sequences_of = |body: &Value| {
        body["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["sequence"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };

    let newest = get("&limit=2".to_owned()).await;
    assert_eq!(newest["sequences"], json!(prompts));
    assert_eq!(sequences_of(&newest), vec![second, third]);
    assert_eq!(newest["events"][1]["type"], "message.created");
    assert_eq!(newest["hasMore"], true);
    assert_eq!(newest["beforeSequence"], second - 1);

    let rest = get(format!("&beforeSequence={}&limit=2", second - 1)).await;
    assert_eq!(sequences_of(&rest), vec![first]);
    assert_eq!(rest["hasMore"], false);

    // Only prompts after the ones a client already holds.
    let since = get(format!("&afterSequence={second}")).await;
    assert_eq!(sequences_of(&since), vec![third]);
    assert_eq!(since["hasMore"], false);
    assert_eq!(since["sequences"], json!(prompts));

    let response = app
        .clone()
        .oneshot(signed_request(
            &device,
            "GET",
            &format!("/v2/conversations/{}/turns", manifest.id),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);

    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_events_before_sequence_pages_backward() {
    let root = std::env::temp_dir().join(format!("todex-v2-events-before-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let manifest = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace,
            Some("Reverse replay fixture".to_owned()),
            None,
        )
        .await
        .unwrap();
    let store = ConversationStore::new(state.config.data_dir.clone())
        .await
        .unwrap();
    for index in 1..=8 {
        store
            .append(&manifest.id, "fixture.event", json!({ "index": index }))
            .await
            .unwrap();
    }

    let response = app
        .clone()
        .oneshot(signed_request(
            &device,
            "GET",
            &format!(
                "/v2/conversations/{}/events?historyEncryption=1&beforeSequence=8&limit=3",
                manifest.id
            ),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    let events = body["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["sequence"], 6);
    assert_eq!(events[2]["sequence"], 8);
    assert_eq!(body["hasMore"], true);

    let head = app
        .oneshot(signed_request(
            &device,
            "GET",
            &format!(
                "/v2/conversations/{}/events?historyEncryption=1&beforeSequence=5&limit=10",
                manifest.id
            ),
            "",
        ))
        .await
        .unwrap();
    let head_body: Value =
        serde_json::from_slice(&to_bytes(head.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(head_body["events"].as_array().unwrap().len(), 5);
    assert_eq!(head_body["hasMore"], false);

    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_subscription_replays_through_high_water_and_clamps_future_cursors() {
    let root = std::env::temp_dir().join(format!("todex-v2-replay-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let mut state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let store = ConversationStore::new(state.config.data_dir.clone())
        .await
        .unwrap();
    let hub = ConversationEventHub::default();
    state.conversations =
        ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
    state.conversation_hub = hub.clone();
    let manifest = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace,
            Some("Replay fixture".to_owned()),
            None,
        )
        .await
        .unwrap();
    for index in 1..=3 {
        store
            .append(&manifest.id, "fixture.event", json!({ "index": index }))
            .await
            .unwrap();
    }

    let (outgoing, mut events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let (replayed, ack) = subscribe_and_collect(
        &state,
        &outgoing,
        &mut events,
        &mut subscriptions,
        "subscribe-1",
        json!({
            "conversationId": manifest.id,
            "afterSequence": 0,
            "limit": 1,
        }),
    )
    .await;
    assert_eq!(ack["type"], "server.result");
    assert_eq!(ack["payload"]["nextSequence"], 4);
    assert_eq!(ack["payload"]["hasMore"], false);

    let mut sequences = Vec::new();
    for event in &replayed {
        assert_eq!(event["delivery"], "replay");
        sequences.push(event["payload"]["sequence"].as_u64().unwrap());
    }
    assert_eq!(sequences, vec![1, 2, 3, 4]);
    subscriptions.abort_all();

    let (future_outgoing, mut future_events) = mpsc::channel(16);
    let mut future_subscriptions = WsSubscriptions::declared();
    let (replayed, ack) = subscribe_and_collect(
        &state,
        &future_outgoing,
        &mut future_events,
        &mut future_subscriptions,
        "subscribe-future",
        json!({
            "conversationId": manifest.id,
            "afterSequence": 10_000,
        }),
    )
    .await;
    assert!(replayed.is_empty());
    assert_eq!(ack["payload"]["nextSequence"], 4);
    assert!(matches!(
        future_events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    let live = store
        .append(&manifest.id, "fixture.live", json!({}))
        .await
        .unwrap();
    hub.publish(live);
    let received = tokio::time::timeout(Duration::from_secs(1), future_events.recv())
        .await
        .expect("future-cursor subscription should receive a live event")
        .expect("future-cursor subscription channel should remain open")
        .into_value();
    assert_eq!(received["payload"]["sequence"], 5);
    assert_eq!(received["delivery"], "live");
    // A late publisher must not make a persisted predecessor disappear.
    let sixth = store
        .append(&manifest.id, "fixture.live", json!({}))
        .await
        .unwrap();
    let seventh = store
        .append(&manifest.id, "fixture.live", json!({}))
        .await
        .unwrap();
    hub.publish(seventh);
    hub.publish(sixth);
    for expected in [6, 7] {
        let received = tokio::time::timeout(Duration::from_secs(1), future_events.recv())
            .await
            .unwrap()
            .unwrap()
            .into_value();
        assert_eq!(received["payload"]["sequence"], expected);
        assert_eq!(
            received["delivery"],
            if expected == 6 { "replay" } else { "live" }
        );
    }
    future_subscriptions.abort_all();
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_subscription_backfill_honors_summary_detail_and_cap() {
    let root = std::env::temp_dir().join(format!("todex-v2-backfill-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let mut state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let store = ConversationStore::new(state.config.data_dir.clone())
        .await
        .unwrap();
    let hub = ConversationEventHub::default();
    state.conversations =
        ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
    state.conversation_hub = hub.clone();
    let manifest = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace,
            Some("Backfill fixture".to_owned()),
            None,
        )
        .await
        .unwrap();
    let tool_event = |index: u64| {
        json!({
            "turnId": "turn-1",
            "block": {"id": format!("call-{index}"), "category": "tool", "phase": "completed", "turnId": "turn-1"},
            "toolCallId": format!("call-{index}"),
            "result": "x".repeat(4096),
        })
    };
    for index in 1..=5 {
        store
            .append(&manifest.id, "provider.event", tool_event(index))
            .await
            .unwrap();
    }
    let (outgoing, mut events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();

    let (_, invalid) = subscribe_and_collect(
        &state,
        &outgoing,
        &mut events,
        &mut subscriptions,
        "bad-detail",
        json!({"conversationId": manifest.id, "detail": "compact"}),
    )
    .await;
    assert_eq!(invalid["type"], "server.error");
    assert_eq!(invalid["payload"]["code"], "INVALID_REQUEST");

    let (replayed, ack) = subscribe_and_collect(
        &state,
        &outgoing,
        &mut events,
        &mut subscriptions,
        "capped",
        json!({
            "conversationId": manifest.id,
            // Sequence 1 is `conversation.created`.
            "afterSequence": 1,
            "limit": 2,
            "detail": "summary",
            "backfillLimit": 3,
        }),
    )
    .await;
    let result = &ack["payload"];
    assert_eq!(result["nextSequence"], 4);
    assert_eq!(result["hasMore"], true);
    assert_eq!(result["lastSequence"], 6);
    assert_eq!(replayed.len(), 3);
    for (event, expected) in replayed.iter().zip(2..=4) {
        assert_eq!(event["delivery"], "replay");
        assert_eq!(event["payload"]["sequence"], expected);
        assert_eq!(event["payload"]["payload"]["detailStub"], true);
        assert!(event["payload"]["payload"].get("result").is_none());
    }
    assert!(events.try_recv().is_err(), "backfill must stop at the cap");

    // Live delivery resumes after the high-water mark; the capped range is
    // left to HTTP paging instead of being replayed as a gap.
    let live = store
        .append(&manifest.id, "provider.event", tool_event(6))
        .await
        .unwrap();
    hub.publish(live);
    let received = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap()
        .into_value();
    assert_eq!(received["delivery"], "live");
    assert_eq!(received["payload"]["sequence"], 7);
    assert_eq!(received["payload"]["payload"]["result"], "x".repeat(4096));
    subscriptions.abort_all();

    // A cap covering the backlog behaves like an uncapped subscription.
    let (outgoing, mut events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let (replayed, ack) = subscribe_and_collect(
        &state,
        &outgoing,
        &mut events,
        &mut subscriptions,
        "covered",
        json!({"conversationId": manifest.id, "afterSequence": 5, "backfillLimit": 10}),
    )
    .await;
    assert_eq!(ack["payload"]["nextSequence"], 7);
    assert_eq!(ack["payload"]["hasMore"], false);
    assert_eq!(replayed.len(), 2);
    for (event, expected) in replayed.iter().zip([6, 7]) {
        assert_eq!(event["payload"]["sequence"], expected);
        assert_eq!(event["payload"]["payload"]["result"], "x".repeat(4096));
    }
    subscriptions.abort_all();
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_http_responses_are_gzipped_without_breaking_signatures_or_websockets() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let root = std::env::temp_dir().join(format!("todex-v2-gzip-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let store = ConversationStore::new(state.config.data_dir.clone())
        .await
        .unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let manifest = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace,
            Some("Gzip fixture".to_owned()),
            None,
        )
        .await
        .unwrap();
    for index in 1..=20 {
        store
            .append(
                &manifest.id,
                "fixture.event",
                json!({ "index": index, "text": "history ".repeat(64) }),
            )
            .await
            .unwrap();
    }
    let uri = format!(
        "/v2/conversations/{}/events?historyEncryption=1&afterSequence=0&limit=200",
        manifest.id
    );
    let mut request = signed_request(&device, "GET", &uri, "");
    request
        .headers_mut()
        .insert("accept-encoding", "gzip".parse().unwrap());
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-encoding"], "gzip");
    let compressed = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(&compressed[..2], &[0x1f, 0x8b]);

    let plain = app
        .clone()
        .oneshot(signed_request(&device, "GET", &uri, ""))
        .await
        .unwrap();
    assert!(plain.headers().get("content-encoding").is_none());
    let plain = to_bytes(plain.into_body(), 1024 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&plain).unwrap();
    // `conversation.created` plus the fixtures.
    assert_eq!(body["events"].as_array().unwrap().len(), 21);
    assert!(compressed.len() * 4 < plain.len());

    let mut small = Request::builder()
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    small
        .headers_mut()
        .insert("accept-encoding", "gzip".parse().unwrap());
    let small = app.clone().oneshot(small).await.unwrap();
    assert!(small.headers().get("content-encoding").is_none());

    // Browsers send Accept-Encoding on the upgrade request as well.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut upgrade = format!("ws://{addr}/v2/ws?{}", device.sign_query("/v2/ws"))
        .into_client_request()
        .unwrap();
    upgrade
        .headers_mut()
        .insert("accept-encoding", "gzip, deflate".parse().unwrap());
    let (mut ws, response) = tokio_tungstenite::connect_async(upgrade)
        .await
        .expect("websocket upgrade with accept-encoding");
    assert!(response.headers().get("content-encoding").is_none());
    ws.send(WsMessage::Text(
        json!({ "id": "ping-1", "type": "server.ping", "payload": {} })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let ping = wait_for_ws_message(&mut ws, |message| {
        message["id"] == "ping-1" && message["type"] == "server.result"
    })
    .await;
    assert_eq!(ping["payload"]["pong"], true);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_unsubscribe_releases_the_subscription_slot() {
    let root = std::env::temp_dir().join(format!("todex-v2-unsub-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let mut state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let store = ConversationStore::new(state.config.data_dir.clone())
        .await
        .unwrap();
    let hub = ConversationEventHub::default();
    state.conversations =
        ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
    state.conversation_hub = hub.clone();
    let manifest = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace,
            Some("Unsubscribe fixture".to_owned()),
            None,
        )
        .await
        .unwrap();

    let (outgoing, mut events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    let (_, subscribed) = subscribe_and_collect(
        &state,
        &outgoing,
        &mut events,
        &mut subscriptions,
        "sub",
        json!({ "conversationId": manifest.id }),
    )
    .await;
    assert_eq!(subscribed["payload"]["subscribed"], true);
    assert_eq!(subscriptions.tasks.len(), 1);

    let result = dispatch_command_inner(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        "local",
        &V2Command {
            id: "unsub".to_owned(),
            command_type: "conversation.unsubscribe".to_owned(),
            payload: json!({ "conversationId": manifest.id }),
        },
    )
    .await
    .unwrap();
    assert_eq!(result["unsubscribed"], true);
    assert!(subscriptions.active.lock().await.is_empty());
    assert!(subscriptions.tasks.is_empty());
    assert!(
        !hub.has_channel(&manifest.id),
        "unsubscribe reclaims the channel"
    );

    // Unsubscribing an absent conversation is idempotent, and the freed
    // slot accepts a fresh subscription.
    let repeated = dispatch_command_inner(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        "local",
        &V2Command {
            id: "unsub-again".to_owned(),
            command_type: "conversation.unsubscribe".to_owned(),
            payload: json!({ "conversationId": manifest.id }),
        },
    )
    .await
    .unwrap();
    assert_eq!(repeated["unsubscribed"], false);

    let (_, resubscribed) = subscribe_and_collect(
        &state,
        &outgoing,
        &mut events,
        &mut subscriptions,
        "resub",
        json!({ "conversationId": manifest.id }),
    )
    .await;
    assert_eq!(resubscribed["payload"]["subscribed"], true);
    subscriptions.abort_all();
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_follow_up_queue_commands_route_to_the_backend_queue() {
    let root = std::env::temp_dir().join(format!("todex-v2-queue-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let manifest = state
        .conversations
        .create_owned("local", ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let (outgoing, _events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    macro_rules! run {
        ($id:expr, $type:expr, $payload:expr $(,)?) => {{
            assert!(is_v2_native_command($type));
            dispatch_command_inner(
                &state,
                &outgoing,
                &mut subscriptions,
                &event_scope,
                "local",
                "local",
                &V2Command {
                    id: $id.to_owned(),
                    command_type: $type.to_owned(),
                    payload: $payload,
                },
            )
            .await
        }};
    }
    let listed = run!(
        "list",
        "conversation.queue.list",
        json!({ "conversationId": manifest.id }),
    )
    .unwrap();
    assert_eq!(listed["conversationId"], manifest.id);
    assert_eq!(listed["queue"]["items"], json!([]));
    assert_eq!(listed["queue"]["paused"], false);
    let cleared = run!(
        "clear",
        "conversation.queue.clear",
        json!({ "conversationId": manifest.id }),
    )
    .unwrap();
    assert_eq!(cleared["queue"]["items"], json!([]));
    let missing_id = run!(
        "remove",
        "conversation.queue.remove",
        json!({ "conversationId": manifest.id }),
    )
    .unwrap_err();
    assert_eq!(missing_id.code(), "INVALID_REQUEST");
    let absent = run!(
        "remove-absent",
        "conversation.queue.remove",
        json!({ "conversationId": manifest.id, "itemId": "absent" }),
    )
    .unwrap_err();
    assert_eq!(absent.code(), "NOT_FOUND");

    let added = run!(
        "add",
        "conversation.queue.add",
        json!({
            "conversationId": manifest.id,
            "itemId": "held",
            "text": "candidate",
            "paused": true,
            "content": [{ "type": "image", "data": "aGk=", "mimeType": "image/png" }],
            "skills": [],
        }),
    )
    .unwrap();
    assert_eq!(added["status"], "queued");
    let listed = run!(
        "list-held",
        "conversation.queue.list",
        json!({ "conversationId": manifest.id }),
    )
    .unwrap();
    assert_eq!(listed["queue"]["paused"], true);
    assert_eq!(listed["queue"]["pauseReason"], "user");
    assert_eq!(listed["queue"]["items"][0]["id"], "held");
    let paused = run!(
        "pause",
        "conversation.queue.pause",
        json!({ "conversationId": manifest.id }),
    )
    .unwrap();
    assert_eq!(paused["conversationId"], manifest.id);
    assert_eq!(paused["queue"]["pauseReason"], "user");

    let missing_take_id = run!(
        "take-no-id",
        "conversation.queue.take",
        json!({ "conversationId": manifest.id }),
    )
    .unwrap_err();
    assert_eq!(missing_take_id.code(), "INVALID_REQUEST");
    let taken = run!(
        "take",
        "conversation.queue.take",
        json!({ "conversationId": manifest.id, "itemId": "held" }),
    )
    .unwrap();
    assert_eq!(taken["conversationId"], manifest.id);
    assert_eq!(taken["itemId"], "held");
    assert_eq!(taken["item"]["text"], "candidate");
    assert_eq!(
        taken["item"]["content"],
        json!([{ "type": "image", "data": "aGk=", "mimeType": "image/png" }])
    );
    assert_eq!(taken["queue"]["items"], json!([]));
    assert_eq!(taken["queue"]["paused"], false);
    let taken_again = run!(
        "take-again",
        "conversation.queue.take",
        json!({ "conversationId": manifest.id, "itemId": "held" }),
    )
    .unwrap_err();
    assert_eq!(taken_again.code(), "NOT_FOUND");

    // Read positions: the add above marked the conversation read up to
    // where it stood, and its queue events came after.
    let last = state
        .conversations
        .get(&manifest.id)
        .await
        .unwrap()
        .last_sequence;
    let mut announcements = state.events.subscribe();
    let read = run!(
        "read",
        "conversation.read",
        json!({ "conversationId": manifest.id, "sequence": last + 10 }),
    )
    .unwrap();
    assert_eq!(read["conversationId"], manifest.id);
    assert_eq!(read["readSequence"], last);
    let stored = state.conversations.get(&manifest.id).await.unwrap();
    assert_eq!(stored.read_sequence, Some(last));
    assert_eq!(serde_json::to_value(&stored).unwrap()["readSequence"], last);
    let mut read_events = || {
        let mut found = Vec::new();
        while let Ok(event) = announcements.try_recv() {
            if event.event_type == "conversation.read" {
                found.push(event.payload.clone());
            }
        }
        found
    };
    assert_eq!(
        read_events(),
        vec![json!({ "conversationId": manifest.id, "readSequence": last })]
    );
    // Already there: nothing is written or announced.
    run!(
        "read-again",
        "conversation.read",
        json!({ "conversationId": manifest.id }),
    )
    .unwrap();
    assert!(read_events().is_empty());
    let fresh = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::ClaudeCode,
            root.join("workspaces").join("project"),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(fresh.read_sequence, None);
    let first = run!(
        "read-fresh",
        "conversation.read",
        json!({ "conversationId": fresh.id }),
    )
    .unwrap();
    assert_eq!(first["readSequence"], fresh.last_sequence);
    assert_eq!(
        read_events(),
        vec![json!({ "conversationId": fresh.id, "readSequence": fresh.last_sequence })]
    );
    let unknown = run!(
        "read-unknown",
        "conversation.read",
        json!({ "conversationId": Uuid::new_v4().to_string() }),
    )
    .unwrap_err();
    assert_eq!(unknown.code(), "NOT_FOUND");

    let at = (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1)).to_rfc3339();
    let scheduled = run!(
        "schedule",
        "conversation.schedule",
        json!({ "conversationId": manifest.id, "at": at }),
    )
    .unwrap();
    assert_eq!(scheduled["conversationId"], manifest.id);
    assert_eq!(scheduled["queue"]["paused"], true);
    assert_eq!(scheduled["queue"]["pauseReason"], "scheduled");
    assert!(scheduled["schedule"]["at"].is_string());
    assert!(scheduled["schedule"].get("interrupted").is_none());
    let stored = state.conversations.get(&manifest.id).await.unwrap();
    assert_eq!(
        serde_json::to_value(&stored).unwrap()["schedule"],
        scheduled["schedule"]
    );
    let refused = run!(
        "prompt-scheduled",
        "conversation.prompt",
        json!({ "conversationId": manifest.id, "text": "now" }),
    )
    .unwrap_err();
    assert_eq!(refused.code(), "INVALID_REQUEST");
    let past = run!(
        "schedule-past",
        "conversation.schedule",
        json!({ "conversationId": manifest.id, "at": "2020-01-01T00:00:00Z" }),
    )
    .unwrap_err();
    assert_eq!(past.code(), "INVALID_REQUEST");
    let cancelled = run!(
        "unschedule",
        "conversation.schedule",
        json!({ "conversationId": manifest.id, "at": null }),
    )
    .unwrap();
    assert_eq!(cancelled["schedule"], Value::Null);
    assert_eq!(cancelled["queue"]["paused"], false);
    let stored = state.conversations.get(&manifest.id).await.unwrap();
    assert!(serde_json::to_value(&stored)
        .unwrap()
        .get("schedule")
        .is_none());
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_subscribe_beyond_limit_is_rejected() {
    let root = std::env::temp_dir().join(format!("todex-v2-sublimit-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let mut state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let store = ConversationStore::new(state.config.data_dir.clone())
        .await
        .unwrap();
    let hub = ConversationEventHub::default();
    state.conversations =
        ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
    state.conversation_hub = hub.clone();
    let manifest = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace,
            Some("Limit fixture".to_owned()),
            None,
        )
        .await
        .unwrap();

    let (outgoing, _events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    subscriptions
        .active
        .lock()
        .await
        .extend((0..MAX_WS_SUBSCRIPTIONS).map(|index| format!("occupied-{index}")));
    let error = start_subscription(
        &state,
        &outgoing,
        &mut subscriptions,
        "local",
        &V2Command {
            id: "over-limit".to_owned(),
            command_type: "conversation.subscribe".to_owned(),
            payload: json!({ "conversationId": manifest.id }),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "INVALID_REQUEST");
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn recursive_workspace_entries_match_nested_paths() {
    let root = make_temp_workspace("recursive-match");
    fs::create_dir_all(root.join("src/server")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("src/server/routes.rs"), "").unwrap();
    fs::write(root.join("docs/routes.md"), "").unwrap();
    fs::write(root.join("README.md"), "").unwrap();

    let entries = list_workspace_entries(
        std::slice::from_ref(&root),
        &root,
        Path::new("routes"),
        false,
        20,
    )
    .await
    .unwrap();
    let paths = entry_paths(&entries);

    assert_eq!(paths, vec!["docs/routes.md", "src/server/routes.rs"]);

    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_entries_do_not_follow_symlinks_out_of_the_root() {
    let base = fs::canonicalize(make_temp_workspace("entries-symlink")).unwrap();
    let root = base.join("root");
    let outside = base.join("outside");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(outside.join("secret")).unwrap();
    fs::write(outside.join("secret/key.pem"), "").unwrap();
    fs::write(root.join("src/lib.rs"), "").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
    std::os::unix::fs::symlink(root.join("src"), root.join("inside")).unwrap();
    let roots = [root.clone()];

    for query in ["escape", "escape/secret"] {
        let entries = list_workspace_entries(&roots, &root, Path::new(query), true, 20)
            .await
            .unwrap();
        assert!(entries.is_empty(), "{query}: {:?}", entry_paths(&entries));
    }
    let entries = list_workspace_entries(&roots, &root, Path::new("key"), false, 20)
        .await
        .unwrap();
    assert!(entries.is_empty(), "{:?}", entry_paths(&entries));
    // A symlink that stays inside the root still lists.
    let entries = list_workspace_entries(&roots, &root, Path::new("inside"), true, 20)
        .await
        .unwrap();
    assert_eq!(entry_paths(&entries), vec!["inside/lib.rs"]);
    // A cwd that itself resolves outside the roots lists nothing.
    let entries = list_workspace_entries(&roots, &root.join("escape"), Path::new(""), false, 20)
        .await
        .unwrap();
    assert!(entries.is_empty());

    let _ = fs::remove_dir_all(base);
}

#[tokio::test]
async fn recursive_workspace_entries_hide_hidden_paths_until_requested() {
    let root = make_temp_workspace("hidden-match");
    fs::create_dir_all(root.join(".config")).unwrap();
    fs::write(root.join(".config/settings.json"), "").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/settings.json"), "").unwrap();

    let visible = list_workspace_entries(
        std::slice::from_ref(&root),
        &root,
        Path::new("settings"),
        false,
        20,
    )
    .await
    .unwrap();
    assert_eq!(entry_paths(&visible), vec!["src/settings.json"]);

    let hidden = list_workspace_entries(
        std::slice::from_ref(&root),
        &root,
        Path::new(".config"),
        false,
        20,
    )
    .await
    .unwrap();
    assert_eq!(
        entry_paths(&hidden),
        vec![".config/", ".config/settings.json"]
    );

    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn scratch_workspace_conversations_get_their_own_folder() {
    let root = std::env::temp_dir().join(format!("todex-v2-scratch-{}", Uuid::new_v4()));
    let workspace_root = root.join("projects");
    let project = workspace_root.join("app");
    fs::create_dir_all(&project).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root.clone()],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let scratch_root = fs::canonicalize(root.join("data").join("workspace")).unwrap();

    let version = app
        .clone()
        .oneshot(signed_request(&device, "GET", "/v2/version", ""))
        .await
        .unwrap();
    let version_json: Value =
        serde_json::from_slice(&to_bytes(version.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(
        version_json["workspace_roots"],
        json!([workspace_root.display().to_string()])
    );
    // No mappings configured: the field is omitted.
    assert!(version_json.get("pathMappings").is_none());
    assert_eq!(version_json["deployment"], "host");
    assert_eq!(
        version_json["scratch_workspace_root"],
        root.join("data").join("workspace").display().to_string()
    );

    let mut folders = Vec::new();
    for _ in 0..2 {
        let create = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                "/v2/conversations",
                &json!({ "provider": "codex", "scratchWorkspace": true }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(create.status(), StatusCode::OK);
        let created: ConversationManifest =
            serde_json::from_slice(&to_bytes(create.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert!(created.scratch_workspace);
        assert_eq!(created.workspace, scratch_root.join(&created.id));
        assert!(created.workspace.is_dir());
        folders.push(created.workspace);
    }
    assert_ne!(folders[0], folders[1]);

    for body in [
        json!({ "provider": "codex", "scratchWorkspace": true, "workspace": project }),
        json!({ "provider": "codex" }),
    ] {
        let rejected = app
            .clone()
            .oneshot(signed_request(
                &device,
                "POST",
                "/v2/conversations",
                &body.to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    }

    let regular = state
        .conversations
        .create_owned("local", ProviderKind::Codex, project.clone(), None, None)
        .await
        .unwrap();
    assert!(!regular.scratch_workspace);

    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn multiple_workspace_roots_accept_workspaces_under_any_root() {
    let root = std::env::temp_dir().join(format!("todex-v2-multi-root-{}", Uuid::new_v4()));
    let primary = root.join("primary");
    let secondary = root.join("secondary");
    let extra = root.join("extra");
    let workspace_a = primary.join("app-a");
    let workspace_b = secondary.join("app-b");
    let outside = root.join("outside").join("app");
    fs::create_dir_all(&workspace_a).unwrap();
    fs::create_dir_all(&workspace_b).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![primary.clone(), secondary.clone(), extra.clone()],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);

    let version = app
        .clone()
        .oneshot(signed_request(&device, "GET", "/v2/version", ""))
        .await
        .unwrap();
    assert_eq!(version.status(), StatusCode::OK);
    let version_json: Value =
        serde_json::from_slice(&to_bytes(version.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(
        version_json["workspace_root"],
        primary.display().to_string()
    );
    assert_eq!(
        version_json["workspace_roots"],
        json!([
            primary.display().to_string(),
            secondary.display().to_string(),
            extra.display().to_string(),
        ])
    );

    let workspace_entry = |name: &str, path: &Path| {
        json!({
            "id": format!("client-{name}"),
            "name": name,
            "path": path.display().to_string(),
            "sessionId": "session",
            "tenantId": "local",
            "threadId": "",
            "model": "gpt-5",
            "reasoningEffort": null,
            "approvalPolicy": "on-request",
            "sandboxMode": "workspace-write",
            "serviceTier": null,
            "localAdapterState": "idle",
            "createdAt": 1,
            "updatedAt": 1
        })
    };
    let payload = json!({
        "workspaces": [
            workspace_entry("a", &workspace_a),
            workspace_entry("b", &workspace_b),
            workspace_entry("outside", &outside),
        ]
    })
    .to_string();
    let response = app
        .clone()
        .oneshot(signed_request(&device, "PUT", "/v2/workspaces", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(body["workspaces"].as_array().unwrap().len(), 2);
    assert_eq!(body["rejected"].as_array().unwrap().len(), 1);
    assert_eq!(body["rejected"][0]["name"], "outside");
    assert_eq!(body["rejected"][0]["code"], "WORKSPACE_PATH_OUTSIDE_ROOT");

    let directories_uri = format!("/v2/workspace/directories?path={}", secondary.display());
    let directories = app
        .clone()
        .oneshot(signed_request(&device, "GET", &directories_uri, ""))
        .await
        .unwrap();
    assert_eq!(directories.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &to_bytes(directories.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let canonical_secondary = fs::canonicalize(&secondary).unwrap();
    let canonical_primary = fs::canonicalize(&primary).unwrap();
    let canonical_extra = fs::canonicalize(&extra).unwrap();
    assert_eq!(body["root"], canonical_secondary.display().to_string());
    assert_eq!(body["current"], canonical_secondary.display().to_string());
    assert_eq!(body["parent"], Value::Null);
    assert_eq!(
        body["roots"],
        json!([
            canonical_primary.display().to_string(),
            canonical_secondary.display().to_string(),
            canonical_extra.display().to_string(),
        ])
    );
    let names: Vec<&str> = body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    assert_eq!(names, vec!["app-b"]);

    let directories = app
        .clone()
        .oneshot(signed_request(
            &device,
            "GET",
            "/v2/workspace/directories",
            "",
        ))
        .await
        .unwrap();
    assert_eq!(directories.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &to_bytes(directories.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["current"], canonical_primary.display().to_string());

    let create_directory = |parent: &Path, name: &str| {
        let payload = json!({ "parent": parent.display().to_string(), "name": name }).to_string();
        signed_request(&device, "POST", "/v2/workspace/directories", &payload)
    };
    let created = app
        .clone()
        .oneshot(create_directory(&secondary, " new-app "))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(created.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    let new_app = canonical_secondary.join("new-app");
    assert!(new_app.is_dir());
    assert_eq!(body["current"], new_app.display().to_string());
    assert_eq!(body["root"], canonical_secondary.display().to_string());
    assert_eq!(body["parent"], canonical_secondary.display().to_string());

    for (parent, name, status) in [
        (&secondary, "new-app", StatusCode::CONFLICT),
        (&secondary, "..", StatusCode::BAD_REQUEST),
        (&secondary, "a/b", StatusCode::BAD_REQUEST),
        (&secondary, "  ", StatusCode::BAD_REQUEST),
        (&outside, "escape", StatusCode::FORBIDDEN),
    ] {
        let response = app
            .clone()
            .oneshot(create_directory(parent, name))
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{name:?} under {parent:?}");
    }
    assert!(!outside.join("escape").exists());

    let _ = fs::remove_dir_all(root);
}

#[test]
fn new_directory_name_must_be_one_component() {
    assert_eq!(validate_new_directory_name(" demo ").unwrap(), "demo");
    // Hidden folders stay allowed (listings skip them).
    for name in [".hidden", "a.b", "日本語", "café"] {
        assert_eq!(validate_new_directory_name(name).unwrap(), name);
    }
    for name in ["", "  ", ".", "..", " .. "] {
        assert!(validate_new_directory_name(name).is_err(), "{name:?}");
    }
    // Separators, drive prefixes and Windows wildcards, everywhere.
    for name in [
        "a/b",
        "a\\b",
        "C:evil",
        "D:x",
        "a:b",
        "a*b",
        "a?b",
        "a\"b",
        "a<b",
        "a>b",
        "a|b",
        "/abs",
        "\\\\server\\share",
    ] {
        assert!(validate_new_directory_name(name).is_err(), "{name:?}");
    }
    // Control and invisible formatting characters.
    for name in [
        "a\nb",
        "a\tb",
        "a\u{0}b",
        "a\u{7f}b",
        "a\u{85}b",
        "a\u{202E}b",
        "a\u{202A}b",
        "a\u{2066}b",
        "a\u{2069}b",
        "a\u{200B}b",
        "a\u{200D}b",
        "a\u{200F}b",
        "\u{FEFF}a",
        "a\u{AD}b",
        "a\u{E0041}b",
    ] {
        assert!(validate_new_directory_name(name).is_err(), "{name:?}");
    }
    // 255 bytes after trimming, counted in bytes, not characters.
    assert!(validate_new_directory_name(&"x".repeat(255)).is_ok());
    assert!(validate_new_directory_name(&format!("  {}  ", "x".repeat(255))).is_ok());
    assert!(validate_new_directory_name(&"x".repeat(256)).is_err());
    assert!(validate_new_directory_name(&"€".repeat(85)).is_ok());
    assert!(validate_new_directory_name(&"€".repeat(86)).is_err());
}

#[test]
fn windows_reserved_names_include_extensions_and_superscripts() {
    for name in [
        "CON",
        "con",
        "Prn",
        "aux",
        "NUL",
        "nul.txt",
        "NUL.tar.gz",
        "COM1",
        "com9",
        "LPT1",
        "lpt9",
        "COM¹",
        "LPT³",
        "con .txt",
    ] {
        assert!(is_windows_reserved_name(name), "{name:?}");
    }
    for name in [
        "CONSOLE", "nulls", "COM0", "COM10", "LPT", "com", "xCON", "a.CON", "COM⁴",
    ] {
        assert!(!is_windows_reserved_name(name), "{name:?}");
    }
}

#[cfg(windows)]
#[test]
fn new_directory_name_rejects_windows_only_names() {
    for name in ["C:evil", "D:x", "CON", "nul.txt", "foo.", "foo.."] {
        assert!(validate_new_directory_name(name).is_err(), "{name:?}");
    }
}

#[cfg(not(windows))]
#[test]
fn new_directory_name_keeps_names_only_windows_refuses() {
    for name in ["CON", "nul.txt", "foo."] {
        assert_eq!(validate_new_directory_name(name).unwrap(), name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_workspace_directory_is_atomic_and_never_follows_a_symlink() {
    let root = std::env::temp_dir().join(format!("todex-v2-mkdir-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);
    let parent = fs::canonicalize(root.join("workspaces/project")).unwrap();
    let create = |name: &str| {
        let payload = json!({ "parent": parent.display().to_string(), "name": name }).to_string();
        app.clone().oneshot(signed_request(
            &device,
            "POST",
            "/v2/workspace/directories",
            &payload,
        ))
    };

    // Two requests for one name race: exactly one creates it.
    let (first, second) = tokio::join!(create("race"), create("race"));
    let mut statuses = [first.unwrap().status(), second.unwrap().status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    assert!(parent.join("race").is_dir());

    // A dangling symlink at the name is an existing entry, not a path to
    // create through.
    #[cfg(unix)]
    {
        let target = root.join("outside-target");
        std::os::unix::fs::symlink(&target, parent.join("link")).unwrap();
        let response = create("link").await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(!target.exists());
        assert!(fs::symlink_metadata(parent.join("link"))
            .unwrap()
            .file_type()
            .is_symlink());
    }
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn create_workspace_directory_answers_every_failure_with_the_error_envelope() {
    let root = std::env::temp_dir().join(format!("todex-v2-mkdir-errors-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);
    let project = fs::canonicalize(root.join("workspaces/project")).unwrap();
    let parent = project.display().to_string();
    let uri = "/v2/workspace/directories";
    async fn check(response: axum::response::Response, status: StatusCode, code: &str) {
        assert_eq!(response.status(), status);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(body["code"], code, "{body}");
        assert!(body["message"].is_string(), "{body}");
    }

    // Malformed bodies.
    for body in [
        json!({ "parent": parent }).to_string(),
        json!({ "parent": parent, "name": 1 }).to_string(),
        json!({ "parent": parent, "name": "x", "extra": true }).to_string(),
        "{".to_owned(),
    ] {
        let response = app
            .clone()
            .oneshot(signed_request(&device, "POST", uri, &body))
            .await
            .unwrap();
        check(response, StatusCode::BAD_REQUEST, "INVALID_REQUEST").await;
    }
    let body = json!({ "parent": parent, "name": "typed" }).to_string();
    for content_type in [Some("text/plain"), None] {
        let mut request = Request::builder().method("POST").uri(uri);
        if let Some(content_type) = content_type {
            request = request.header("content-type", content_type);
        }
        let request = resign(&device, request.body(Body::from(body.clone())).unwrap()).await;
        let response = app.clone().oneshot(request).await.unwrap();
        check(response, StatusCode::BAD_REQUEST, "INVALID_REQUEST").await;
    }
    assert!(!project.join("typed").exists());

    let create = |parent: &Path, name: &str| {
        let payload = json!({ "parent": parent.display().to_string(), "name": name }).to_string();
        app.clone()
            .oneshot(signed_request(&device, "POST", uri, &payload))
    };
    // A parent that is missing, or is a file.
    let response = create(&project.join("missing"), "x").await.unwrap();
    check(response, StatusCode::NOT_FOUND, "WORKSPACE_PATH_NOT_FOUND").await;
    fs::write(project.join("file"), "").unwrap();
    let response = create(&project.join("file"), "x").await.unwrap();
    check(response, StatusCode::BAD_REQUEST, "INVALID_REQUEST").await;

    // A parent the daemon may not write to (root ignores the mode).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = project.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::create_dir(locked.join("probe")).is_err() {
            let response = create(&locked, "x").await.unwrap();
            check(response, StatusCode::FORBIDDEN, "UNAUTHORIZED").await;
            assert!(!locked.join("x").exists());
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn create_directory_errors_map_to_api_errors() {
    use std::io::{Error, ErrorKind};
    let target = Path::new("/w/x");
    for (error, code) in [
        (Error::from(ErrorKind::AlreadyExists), "CONFLICT"),
        (Error::from(ErrorKind::PermissionDenied), "UNAUTHORIZED"),
        (Error::from(ErrorKind::NotFound), "WORKSPACE_PATH_NOT_FOUND"),
        (Error::from(ErrorKind::InvalidFilename), "INVALID_REQUEST"),
        (Error::from(ErrorKind::StorageFull), "STORAGE_LOW"),
        (Error::from(ErrorKind::Other), "IO_ERROR"),
    ] {
        assert_eq!(create_directory_error(error, "x", target).code(), code);
    }
    // What the OS reports for a name or path that is too long.
    #[cfg(unix)]
    assert_eq!(
        create_directory_error(Error::from_raw_os_error(libc::ENAMETOOLONG), "x", target).code(),
        "INVALID_REQUEST"
    );
}

#[tokio::test]
async fn workspace_directories_lists_only_directories_under_root() {
    let root = make_temp_workspace("directory-browser");
    fs::create_dir_all(root.join("app")).unwrap();
    fs::create_dir_all(root.join("backend")).unwrap();
    fs::create_dir_all(root.join(".hidden")).unwrap();
    fs::write(root.join("README.md"), "").unwrap();

    let entries = list_workspace_directories(
        &canonical_workspace_roots(std::slice::from_ref(&root)),
        &root,
        20,
    )
    .await
    .unwrap();
    let paths = entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect::<Vec<_>>();

    assert_eq!(paths, vec!["app", "backend"]);
    assert!(entries
        .iter()
        .all(|entry| entry.kind == WorkspaceEntryKind::Directory));
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn workspace_directories_skip_symlink_escape() {
    let root = make_temp_workspace("directory-browser-symlink");
    let outside = make_temp_workspace("directory-browser-outside");
    fs::create_dir_all(root.join("safe")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();

    let entries = list_workspace_directories(
        &canonical_workspace_roots(std::slice::from_ref(&root)),
        &root,
        20,
    )
    .await
    .unwrap();
    let names = entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect::<Vec<_>>();

    assert_eq!(names, vec!["safe"]);
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(outside);
}

#[tokio::test]
async fn v2_http_resources_cover_version_workspaces_files_and_browser_guards() {
    let root = std::env::temp_dir().join(format!("todex-v2-http-res-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::write(workspace.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(workspace.join("README.md"), "# readme").unwrap();
    let outside = root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "nope").unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);

    // `/v2/version` mirrors the unauthenticated daemon self-check contract.
    let version = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v2/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(version.status(), StatusCode::OK);
    let version_body = to_bytes(version.into_body(), 1024 * 1024).await.unwrap();
    let version_json: serde_json::Value = serde_json::from_slice(&version_body).unwrap();
    assert_eq!(version_json["name"], "todex-agentd");
    assert_eq!(
        version_json["historyEncryption"],
        HISTORY_ENCRYPTION_VERSION
    );
    // A host daemon says so to anyone.
    assert_eq!(version_json["deployment"], "host");
    // Paths are only for authenticated callers.
    for field in [
        "data_dir",
        "workspace_root",
        "workspace_roots",
        "pathMappings",
    ] {
        assert!(version_json.get(field).is_none(), "{field} leaked");
    }

    // Workspace endpoints require a paired device signature.
    let unauthenticated = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v2/workspaces")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

    let workspace_payload = json!({
        "workspaces": [{
            "id": "client-generated",
            "name": "project",
            "path": workspace.display().to_string(),
            "sessionId": "session-project",
            "tenantId": "local",
            "threadId": "",
            "model": "gpt-5",
            "reasoningEffort": null,
            "approvalPolicy": "on-request",
            "sandboxMode": "workspace-write",
            "serviceTier": null,
            "localAdapterState": "idle",
            "createdAt": 1,
            "updatedAt": 1
        }]
    })
    .to_string();
    let replaced = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("PUT")
                    .uri("/v2/workspaces")
                    .header("content-type", "application/json")
                    .body(Body::from(workspace_payload.clone()))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(replaced.status(), StatusCode::OK);
    let replaced_body = to_bytes(replaced.into_body(), 1024 * 1024).await.unwrap();
    let replaced_json: Value = serde_json::from_slice(&replaced_body).unwrap();
    let workspace_id = replaced_json["workspaces"][0]["id"].as_str().unwrap();

    // Workspaces carry no trust state any more.
    let trust = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .uri(format!("/v2/workspaces/{workspace_id}/trust"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(trust.status(), StatusCode::NOT_FOUND);

    let entries = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .uri(format!(
                        "/v2/workspace/entries?cwd={}&query=main",
                        workspace.display()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(entries.status(), StatusCode::OK);
    let entries_body = to_bytes(entries.into_body(), 1024 * 1024).await.unwrap();
    let entries_json: serde_json::Value = serde_json::from_slice(&entries_body).unwrap();
    assert_eq!(entries_json["entries"][0]["path"], "src/main.rs");

    let directories = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .uri(format!(
                        "/v2/workspace/directories?path={}",
                        workspace.display()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(directories.status(), StatusCode::OK);

    let file = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .uri(format!(
                        "/v2/workspace/file?path={}",
                        workspace.join("README.md").display()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(file.status(), StatusCode::OK);
    let file_body = to_bytes(file.into_body(), 1024 * 1024).await.unwrap();
    let file_json: serde_json::Value = serde_json::from_slice(&file_body).unwrap();
    assert_eq!(file_json["mimeType"], "text/markdown");
    assert_eq!(file_json["text"], "# readme");
    assert!(file_json.get("dataUrl").is_none());

    for (name, text) in [
        ("notes.txt", "plain notes"),
        ("Sources/App.swift", "struct App {}"),
        ("script.rb", "puts 'hi'"),
    ] {
        let path = workspace.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, text).unwrap();
        let response = app
            .clone()
            .oneshot(
                resign(
                    &device,
                    Request::builder()
                        .uri(format!("/v2/workspace/file?path={}", path.display()))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["mimeType"], "text/plain");
        assert_eq!(value["text"], text);
    }

    let preview_request = |path: &Path, authenticated: bool| {
        let uri = format!("/v2/workspace/file?path={}", path.display());
        if authenticated {
            signed_request(&device, "GET", &uri, "")
        } else {
            Request::builder().uri(uri).body(Body::empty()).unwrap()
        }
    };
    for (name, mime, bytes) in [
        ("preview.png", "image/png", b"\x89PNG\r\n\x1a\n".as_slice()),
        (
            "preview.svg",
            "image/svg+xml",
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".as_slice(),
        ),
    ] {
        let path = workspace.join(name);
        fs::write(&path, bytes).unwrap();
        let response = app
            .clone()
            .oneshot(preview_request(&path, true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["mimeType"], mime);
        assert_eq!(
            value["dataUrl"],
            format!("data:{mime};base64,{}", BASE64_STANDARD.encode(bytes))
        );
        assert!(value["text"].is_null());
        let unauthorized = app
            .clone()
            .oneshot(preview_request(&path, false))
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    }
    let outside_image = outside.join("preview.png");
    fs::write(&outside_image, b"image").unwrap();
    let escaped_image = app
        .clone()
        .oneshot(preview_request(&outside_image, true))
        .await
        .unwrap();
    assert_eq!(escaped_image.status(), StatusCode::FORBIDDEN);
    let large_image = workspace.join("large-preview.png");
    fs::File::create(&large_image)
        .unwrap()
        .set_len(8 * 1024 * 1024 + 1)
        .unwrap();
    let oversized_image = app
        .clone()
        .oneshot(preview_request(&large_image, true))
        .await
        .unwrap();
    assert_eq!(oversized_image.status(), StatusCode::BAD_REQUEST);
    let large_text = workspace.join("large-preview.md");
    fs::File::create(&large_text)
        .unwrap()
        .set_len(1024 * 1024 + 1)
        .unwrap();
    let oversized_text = app
        .clone()
        .oneshot(preview_request(&large_text, true))
        .await
        .unwrap();
    assert_eq!(oversized_text.status(), StatusCode::BAD_REQUEST);

    // Source files whose extension is not in the MIME whitelist still
    // preview as text, while non-UTF-8 payloads stay unpreviewable.
    let brewfile = workspace.join("Brewfile");
    fs::write(&brewfile, "brew \"ripgrep\"\n").unwrap();
    let brewfile_response = app
        .clone()
        .oneshot(preview_request(&brewfile, true))
        .await
        .unwrap();
    assert_eq!(brewfile_response.status(), StatusCode::OK);
    let brewfile_body = to_bytes(brewfile_response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let brewfile_json: serde_json::Value = serde_json::from_slice(&brewfile_body).unwrap();
    assert_eq!(brewfile_json["mimeType"], "application/octet-stream");
    assert_eq!(brewfile_json["text"], "brew \"ripgrep\"\n");
    let binary = workspace.join("preview.bin");
    fs::write(&binary, [0x00u8, 0x9f, 0x92, 0x96, 0xff]).unwrap();
    let binary_response = app
        .clone()
        .oneshot(preview_request(&binary, true))
        .await
        .unwrap();
    assert_eq!(binary_response.status(), StatusCode::OK);
    let binary_body = to_bytes(binary_response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let binary_json: serde_json::Value = serde_json::from_slice(&binary_body).unwrap();
    assert!(binary_json["text"].is_null());

    let save_request = |path: &Path, text: &str, expected: &str, authenticated: bool| {
        let body = json!({
            "path": path, "text": text, "expectedText": expected,
        })
        .to_string();
        if authenticated {
            signed_request(&device, "PUT", "/v2/workspace/file", &body)
        } else {
            Request::builder()
                .method("PUT")
                .uri("/v2/workspace/file")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        }
    };
    let readme = workspace.join("README.md");
    let unauthorized = app
        .clone()
        .oneshot(save_request(&readme, "new", "# readme", false))
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(fs::read_to_string(&readme).unwrap(), "# readme");

    let outside_file = outside.join("secret.txt");
    let escaped_save = app
        .clone()
        .oneshot(save_request(&outside_file, "changed", "nope", true))
        .await
        .unwrap();
    assert_eq!(escaped_save.status(), StatusCode::FORBIDDEN);
    assert_eq!(fs::read_to_string(&outside_file).unwrap(), "nope");
    #[cfg(unix)]
    {
        let link = workspace.join("escape.md");
        std::os::unix::fs::symlink(&outside_file, &link).unwrap();
        let escaped_link = app
            .clone()
            .oneshot(save_request(&link, "changed", "nope", true))
            .await
            .unwrap();
        assert_eq!(escaped_link.status(), StatusCode::FORBIDDEN);
    }
    let missing_save = app
        .clone()
        .oneshot(save_request(&workspace.join("new.md"), "new", "", true))
        .await
        .unwrap();
    assert_eq!(missing_save.status(), StatusCode::NOT_FOUND);
    assert!(!workspace.join("new.md").exists());

    let saved = app
        .clone()
        .oneshot(save_request(&readme, "# edited 中文", "# readme", true))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    let saved_body = to_bytes(saved.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&saved_body).unwrap(),
        json!({ "saved": true })
    );
    assert_eq!(fs::read_to_string(&readme).unwrap(), "# edited 中文");
    let stale = app
        .clone()
        .oneshot(save_request(&readme, "stale", "# readme", true))
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(fs::read_to_string(&readme).unwrap(), "# edited 中文");

    let (first, second) = tokio::join!(
        app.clone()
            .oneshot(save_request(&readme, "first", "# edited 中文", true)),
        app.clone()
            .oneshot(save_request(&readme, "second", "# edited 中文", true)),
    );
    let statuses = [first.unwrap().status(), second.unwrap().status()];
    assert!(statuses.contains(&StatusCode::OK));
    assert!(statuses.contains(&StatusCode::CONFLICT));
    assert!(["first", "second"].contains(&fs::read_to_string(&readme).unwrap().as_str()));

    let invalid = workspace.join("invalid.md");
    fs::write(&invalid, [0xff]).unwrap();
    let invalid_save = app
        .clone()
        .oneshot(save_request(&invalid, "valid", "�", true))
        .await
        .unwrap();
    assert_eq!(invalid_save.status(), StatusCode::BAD_REQUEST);
    assert_eq!(fs::read(&invalid).unwrap(), [0xff]);
    let binary = workspace.join("image.png");
    fs::write(&binary, "binary").unwrap();
    let binary_save = app
        .clone()
        .oneshot(save_request(&binary, "text", "binary", true))
        .await
        .unwrap();
    assert_eq!(binary_save.status(), StatusCode::BAD_REQUEST);

    let large = "x".repeat(MAX_WORKSPACE_TEXT_BYTES + 1);
    let too_large = app
        .clone()
        .oneshot(save_request(&readme, &large, "first", true))
        .await
        .unwrap();
    assert_eq!(too_large.status(), StatusCode::BAD_REQUEST);
    fs::write(&invalid, &large).unwrap();
    let large_existing = app
        .clone()
        .oneshot(save_request(&invalid, "small", "", true))
        .await
        .unwrap();
    assert_eq!(large_existing.status(), StatusCode::BAD_REQUEST);
    // Escaped JSON with two full-size strings must survive the body limit.
    let boundary = "\n".repeat(MAX_WORKSPACE_TEXT_BYTES);
    fs::write(&invalid, &boundary).unwrap();
    let boundary_save = app
        .clone()
        .oneshot(save_request(&invalid, &boundary, &boundary, true))
        .await
        .unwrap();
    assert_eq!(boundary_save.status(), StatusCode::OK);

    let escaped = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .uri(format!(
                        "/v2/workspace/file?path={}",
                        outside.join("secret.txt").display()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(escaped.status(), StatusCode::FORBIDDEN);

    let missing = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .uri(format!(
                        "/v2/workspace/file?path={}",
                        workspace.join("missing.rs").display()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let browser_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let browser_address = browser_listener.local_addr().unwrap();
    let browser_server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut stream, _) = browser_listener.accept().await.unwrap();
        let mut request = [0_u8; 1024];
        let _ = stream.read(&mut request).await.unwrap();
        let body = b"<h1>loopback</h1>";
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(headers.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
    });
    let fetched_browser = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/browser/fetch")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "url": format!("http://{browser_address}/") }).to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    browser_server.await.unwrap();
    assert_eq!(fetched_browser.status(), StatusCode::OK);
    let browser_body = to_bytes(fetched_browser.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let browser_json: serde_json::Value = serde_json::from_slice(&browser_body).unwrap();
    assert_eq!(browser_json["status"], 200);
    assert_eq!(browser_json["contentType"], "text/html; charset=utf-8");
    assert_eq!(browser_json["body"], "<h1>loopback</h1>");

    let redirect_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_address = redirect_listener.local_addr().unwrap();
    let redirect_server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut stream, _) = redirect_listener.accept().await.unwrap();
        let mut request = [0_u8; 1024];
        let _ = stream.read(&mut request).await.unwrap();
        stream
            .write_all(
                b"HTTP/1.1 302 Found\r\nLocation: https://example.com/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });
    let blocked_redirect = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/browser/fetch")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "url": format!("http://{redirect_address}/") }).to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    redirect_server.await.unwrap();
    assert_eq!(blocked_redirect.status(), StatusCode::SERVICE_UNAVAILABLE);

    let blocked_browser = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/browser/fetch")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "url": "http://169.254.169.254/latest/meta-data" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(blocked_browser.status(), StatusCode::BAD_REQUEST);

    let _ = fs::remove_dir_all(root);
}

/// A loopback upstream for `/v2/browser/proxy`: one request per
/// connection, answered by path. `/echo` returns the raw request it
/// received with two `Set-Cookie` headers; `/redirect` a 302; anything
/// else a 404.
async fn spawn_proxy_upstream() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                let head_end = loop {
                    let read = stream.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map(|value| value.trim().parse::<usize>().unwrap())
                    .unwrap_or(0);
                while request.len() < head_end + length {
                    let read = stream.read(&mut buffer).await.unwrap();
                    assert_ne!(read, 0, "request body ended early");
                    request.extend_from_slice(&buffer[..read]);
                }
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let response = if path.starts_with("/echo") {
                    let mut response = format!(
                        "HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nContent-Encoding: identity\r\nSet-Cookie: a=1; Path=/\r\nSet-Cookie: b=2; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        request.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(&request);
                    response
                } else if path.starts_with("/redirect") {
                    b"HTTP/1.1 302 Found\r\nLocation: /echo\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else {
                    b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing".to_vec()
                };
                stream.write_all(&response).await.unwrap();
                let _ = stream.shutdown().await;
            });
        }
    });
    (address, server)
}

fn proxied_headers(response: &axum::response::Response) -> Vec<(String, String)> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let encoded = response
        .headers()
        .get("x-todex-proxy-headers")
        .expect("x-todex-proxy-headers")
        .to_str()
        .unwrap();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).unwrap()).unwrap()
}

fn proxied_status(response: &axum::response::Response) -> &str {
    response
        .headers()
        .get("x-todex-proxy-status")
        .expect("x-todex-proxy-status")
        .to_str()
        .unwrap()
}

async fn error_code(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn v2_browser_proxy_forwards_loopback_requests_and_streams_the_answer() {
    let root = std::env::temp_dir().join(format!("todex-v2-browser-proxy-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);
    let (upstream, server) = spawn_proxy_upstream().await;
    let proxy =
        |payload: Value| signed_request(&device, "POST", "/v2/browser/proxy", &payload.to_string());

    // GET: page headers pass through, connection/host/TodeX headers do
    // not, and repeated response headers stay separate pairs.
    let response = app
        .clone()
        .oneshot(proxy(json!({
            "method": "GET",
            "url": format!("http://{upstream}/echo?t=1"),
            "headers": [
                ["cookie", "session=abc"],
                ["accept", "*/*"],
                ["if-none-match", "\"v1\""],
                ["origin", format!("http://{upstream}")],
                ["host", "evil.example"],
                ["connection", "x-secret"],
                ["x-todex-device-id", "spoofed"],
                ["content-length", "99"],
            ],
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(proxied_status(&response), "201");
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let headers = proxied_headers(&response);
    let set_cookies: Vec<&str> = headers
        .iter()
        .filter(|(name, _)| name == "set-cookie")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(set_cookies, ["a=1; Path=/", "b=2; Path=/"]);
    assert!(headers
        .iter()
        .any(|(name, value)| name == "content-encoding" && value == "identity"));
    assert!(!headers.iter().any(|(name, _)| name == "connection"));
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let echoed = String::from_utf8_lossy(&body).to_ascii_lowercase();
    assert!(echoed.starts_with("get /echo?t=1 http/1.1\r\n"), "{echoed}");
    assert!(echoed.contains("\r\ncookie: session=abc\r\n"), "{echoed}");
    assert!(echoed.contains("\r\nif-none-match: \"v1\"\r\n"), "{echoed}");
    assert!(
        echoed.contains(&format!("\r\nhost: {upstream}\r\n")),
        "{echoed}"
    );
    assert!(!echoed.contains("evil.example"), "{echoed}");
    assert!(!echoed.contains("x-secret"), "{echoed}");
    assert!(!echoed.contains("x-todex"), "{echoed}");
    assert!(!echoed.contains("content-length"), "{echoed}");

    // POST: the base64 body arrives byte for byte.
    let payload: Vec<u8> = (0..=255_u8).cycle().take(70_000).collect();
    let response = app
        .clone()
        .oneshot(proxy(json!({
            "method": "POST",
            "url": format!("http://{upstream}/echo"),
            "headers": [["content-type", "application/octet-stream"]],
            "body": BASE64_STANDARD.encode(&payload),
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(proxied_status(&response), "201");
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert!(body.starts_with(b"POST /echo HTTP/1.1\r\n"));
    assert!(body.ends_with(&payload));
    let head = String::from_utf8_lossy(&body[..body.len() - payload.len()]).to_ascii_lowercase();
    assert!(head.contains("\r\ncontent-length: 70000\r\n"), "{head}");

    // 3xx comes back as-is for the preview browser to follow.
    let response = app
        .clone()
        .oneshot(proxy(
            json!({ "method": "GET", "url": format!("http://{upstream}/redirect") }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(proxied_status(&response), "302");
    assert!(proxied_headers(&response)
        .iter()
        .any(|(name, value)| name == "location" && value == "/echo"));

    // Upstream errors are answers too: wrapper 200, real status inside.
    let response = app
        .clone()
        .oneshot(proxy(
            json!({ "method": "GET", "url": format!("http://{upstream}/nope") }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(proxied_status(&response), "404");
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(&body[..], b"missing");

    // Only loopback targets.
    let (status, error) = error_code(
        app.clone()
            .oneshot(proxy(
                json!({ "method": "GET", "url": "http://169.254.169.254/latest/meta-data" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "INVALID_REQUEST");

    // Invalid methods are refused.
    for method in ["GE T", "", "CONNECT"] {
        let (status, error) = error_code(
            app.clone()
                .oneshot(proxy(
                    json!({ "method": method, "url": format!("http://{upstream}/echo") }),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method:?}");
        assert_eq!(error["code"], "INVALID_REQUEST");
    }

    // A closed port is a distinct, named failure.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_address = closed.local_addr().unwrap();
    drop(closed);
    let (status, error) = error_code(
        app.clone()
            .oneshot(proxy(
                json!({ "method": "GET", "url": format!("http://{closed_address}/") }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(error["code"], "BROWSER_TARGET_UNREACHABLE");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains(&closed_address.to_string()),
        "{error}"
    );

    // Without a device signature nothing is forwarded.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v2/browser/proxy")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "method": "GET", "url": format!("http://{upstream}/echo") })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    server.abort();
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn workspace_sync_skips_missing_paths_and_reports_them() {
    let root = std::env::temp_dir().join(format!("todex-v2-ws-reject-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let missing = workspace_root.join("gone");
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);

    let workspace_entry = |name: &str, path: &Path| {
        json!({
            "id": format!("client-{name}"),
            "name": name,
            "path": path.display().to_string(),
            "sessionId": "session",
            "tenantId": "local",
            "threadId": "",
            "model": "gpt-5",
            "reasoningEffort": null,
            "approvalPolicy": "on-request",
            "sandboxMode": "workspace-write",
            "serviceTier": null,
            "localAdapterState": "idle",
            "createdAt": 1,
            "updatedAt": 1
        })
    };
    let partial_payload = json!({
        "workspaces": [
            workspace_entry("project", &workspace),
            workspace_entry("gone", &missing),
        ]
    })
    .to_string();
    let partial = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("PUT")
                    .uri("/v2/workspaces")
                    .header("content-type", "application/json")
                    .body(Body::from(partial_payload))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(partial.status(), StatusCode::OK);
    let partial_body = to_bytes(partial.into_body(), 1024 * 1024).await.unwrap();
    let partial_json: Value = serde_json::from_slice(&partial_body).unwrap();
    assert_eq!(partial_json["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(partial_json["rejected"].as_array().unwrap().len(), 1);
    assert_eq!(partial_json["rejected"][0]["name"], "gone");
    assert_eq!(
        partial_json["rejected"][0]["code"],
        "WORKSPACE_PATH_NOT_FOUND"
    );

    let all_bad_payload = json!({
        "workspaces": [workspace_entry("gone", &missing)]
    })
    .to_string();
    let all_bad = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("PUT")
                    .uri("/v2/workspaces")
                    .header("content-type", "application/json")
                    .body(Body::from(all_bad_payload))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(all_bad.status(), StatusCode::OK);
    let all_bad_body = to_bytes(all_bad.into_body(), 1024 * 1024).await.unwrap();
    let all_bad_json: Value = serde_json::from_slice(&all_bad_body).unwrap();
    assert_eq!(all_bad_json["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(all_bad_json["rejected"].as_array().unwrap().len(), 1);
    assert_eq!(all_bad_json["rejected"][0]["name"], "gone");

    // A stored record whose directory disappears later must not break
    // syncs: it is reported under `rejected` instead of failing the PUT.
    let stored_id = partial_json["workspaces"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    fs::remove_dir_all(&workspace).unwrap();
    let other = root.join("workspaces").join("other");
    fs::create_dir_all(&other).unwrap();
    let stale_payload = json!({ "workspaces": [workspace_entry("other", &other)] }).to_string();
    let stale = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("PUT")
                    .uri("/v2/workspaces")
                    .header("content-type", "application/json")
                    .body(Body::from(stale_payload))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::OK);
    let stale_body = to_bytes(stale.into_body(), 1024 * 1024).await.unwrap();
    let stale_json: Value = serde_json::from_slice(&stale_body).unwrap();
    assert_eq!(stale_json["workspaces"].as_array().unwrap().len(), 1);
    assert!(stale_json["rejected"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == stored_id && item["code"] == "WORKSPACE_PATH_NOT_FOUND"));

    // GET reports the stale record the same way.
    let list = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("GET")
                    .uri("/v2/workspaces")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let list_body = to_bytes(list.into_body(), 1024 * 1024).await.unwrap();
    let list_json: Value = serde_json::from_slice(&list_body).unwrap();
    assert_eq!(list_json["workspaces"].as_array().unwrap().len(), 1);
    assert!(list_json["rejected"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == stored_id));

    // DELETE must still succeed for a workspace whose path is gone so
    // clients can drop it for good instead of resurrecting it on sync.
    let deleted = app
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/v2/workspaces/{stored_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let deleted_body = to_bytes(deleted.into_body(), 1024 * 1024).await.unwrap();
    let deleted_json: Value = serde_json::from_slice(&deleted_body).unwrap();
    assert_eq!(deleted_json["deleted"], true);

    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn git_http_api_scans_runs_fixed_actions_and_enforces_root_boundary() {
    let root = std::env::temp_dir().join(format!("todex-v2-git-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    let outside = root.join("outside");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let app = crate::server::loopback_test_router(state.clone());
    let device = enroll(&root.join("data"));

    let scan = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .uri(format!(
                        "/v2/git/scan?workspacePath={}",
                        workspace.display()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(scan.status(), StatusCode::OK);
    let scan_body = to_bytes(scan.into_body(), 2 * 1024 * 1024).await.unwrap();
    let scan_json: serde_json::Value = serde_json::from_slice(&scan_body).unwrap();
    assert_eq!(scan_json["repositories"][0]["initialEligible"], true);
    assert_eq!(scan_json["repositories"][0]["branch"], "UNINITIALIZED");

    let init_status = StdCommand::new("git")
        .args(["-C", workspace.to_str().unwrap(), "init"])
        .status()
        .unwrap();
    assert!(init_status.success());
    fs::write(workspace.join("README.md"), "hello\n").unwrap();
    // Configure identity locally so the test does not depend on a user's
    // global Git configuration.
    for (key, value) in [
        ("user.email", "todex-test@example.invalid"),
        ("user.name", "TodeX Test"),
    ] {
        let status = StdCommand::new("git")
            .args(["-C", workspace.to_str().unwrap(), "config", key, value])
            .status()
            .unwrap();
        assert!(status.success());
    }

    let initial = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/git/run")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "workspacePath": workspace,
                            "action": "initial",
                            "message": "Initial API commit",
                            "includeUnstaged": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(initial.status(), StatusCode::OK);
    let initial_body = to_bytes(initial.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let initial_json: serde_json::Value = serde_json::from_slice(&initial_body).unwrap();
    assert_eq!(initial_json["action"], "initial");
    assert!(initial_json["repositoryPath"]
        .as_str()
        .unwrap()
        .ends_with("/project"));

    fs::write(workspace.join("README.md"), "changed\n").unwrap();
    let marker = outside.join("injected");
    #[cfg(unix)]
    let hook_marker = {
        use std::os::unix::fs::PermissionsExt;
        let hook_marker = outside.join("hook-ran");
        let hook = workspace.join(".git/hooks/pre-commit");
        fs::write(
            &hook,
            format!("#!/bin/sh\ntouch \"{}\"\n", hook_marker.display()),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        hook_marker
    };
    let malicious_message = format!("$(touch {})", marker.display());
    let commit = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/git/run")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "workspacePath": workspace,
                            "action": "commit",
                            "message": malicious_message,
                            "includeUnstaged": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(commit.status(), StatusCode::OK);
    assert!(
        !marker.exists(),
        "commit message must never be interpreted by a shell"
    );
    #[cfg(unix)]
    assert!(!hook_marker.exists(), "repository hooks must be disabled");

    let nested = workspace.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let nested_target = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/git/run")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "workspacePath": nested, "action": "push" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(nested_target.status(), StatusCode::BAD_REQUEST);

    let linked_workspace = state.config.primary_workspace_root().join("linked");
    let external_git_dir = outside.join("linked.git");
    let linked_status = StdCommand::new("git")
        .args([
            "init",
            "--separate-git-dir",
            external_git_dir.to_str().unwrap(),
            linked_workspace.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(linked_status.success());
    let external_metadata = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/git/run")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "workspacePath": linked_workspace, "action": "push" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(external_metadata.status(), StatusCode::FORBIDDEN);

    fs::write(workspace.join("README.md"), "partial push\n").unwrap();
    let partial = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/git/run")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "workspacePath": workspace,
                            "action": "commit-push",
                            "message": "Commit before expected push failure",
                            "includeUnstaged": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(partial.status(), StatusCode::BAD_GATEWAY);
    let partial_body = to_bytes(partial.into_body(), 1024 * 1024).await.unwrap();
    let partial_json: serde_json::Value = serde_json::from_slice(&partial_body).unwrap();
    assert_eq!(partial_json["code"], "GIT_PARTIAL_SUCCESS");

    let escaped = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/git/run")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "workspacePath": outside,
                            "action": "push"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(escaped.status(), StatusCode::FORBIDDEN);

    let invalid_action = app
        .clone()
        .oneshot(
            resign(
                &device,
                Request::builder()
                    .method("POST")
                    .uri("/v2/git/run")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "workspacePath": workspace,
                            "action": "reset --hard"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await
        .unwrap();
    assert_eq!(invalid_action.status(), StatusCode::BAD_REQUEST);
    let invalid_body = to_bytes(invalid_action.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let invalid_json: serde_json::Value = serde_json::from_slice(&invalid_body).unwrap();
    assert_eq!(invalid_json["code"], "INVALID_REQUEST");

    let audit = fs::read_to_string(state.config.data_dir.join("audit/audit.jsonl")).unwrap();
    assert!(audit.contains("git.audit"));
    assert!(audit.contains("commit"));
    assert!(audit.contains("partial"));
    // Read-only Git endpoints (here: scan) are not audited.
    assert!(!audit.contains("\"action\":\"scan\""));
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v1_routes_are_retired_and_return_404() {
    let root = std::env::temp_dir().join(format!("todex-v1-404-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    fs::create_dir_all(&workspace_root).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: false,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let app = crate::server::loopback_test_router(state);

    for (method, path) in [
        ("GET", "/v1/version"),
        ("GET", "/v1/workspaces"),
        ("PUT", "/v1/workspaces"),
        ("GET", "/v1/workspace/entries"),
        ("GET", "/v1/workspace/directories"),
        ("GET", "/v1/workspace/file"),
        ("POST", "/v1/browser/fetch"),
        ("GET", "/v1/ws"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{method} {path} must stay retired"
        );
    }

    let _ = fs::remove_dir_all(root);
}

fn entry_paths(entries: &[WorkspaceEntry]) -> Vec<String> {
    entries.iter().map(|entry| entry.path.clone()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_ws_accepts_signed_query_and_dispatches_legacy_and_resume_commands() {
    let root = std::env::temp_dir().join(format!("todex-v2-ws-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            // Exercises the legacy gateway plane.
            legacy_codex_gateway: true,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();

    // Seed a gateway session with two events; only the event after the
    // client cursor should come back via session.resume.
    for index in 1..=2u64 {
        state
            .codex_gateway
            .append_event(
                "cdxs_resume",
                crate::codex_gateway::CodexGatewayEvent::new(
                    "codex.thread.started",
                    json!({ "index": index, "threadId": format!("thread-{index}") }),
                ),
            )
            .await
            .unwrap();
    }

    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Missing device signature is rejected at handshake.
    assert!(
        tokio_tungstenite::connect_async(format!("ws://{addr}/v2/ws"))
            .await
            .is_err()
    );

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/v2/ws?{}",
        device.sign_query("/v2/ws")
    ))
    .await
    .expect("connect with signed query");

    // v2-native command: server.ping result envelope.
    ws.send(WsMessage::Text(
        json!({ "id": "ping-1", "type": "server.ping", "payload": {} })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let ping = wait_for_ws_message(&mut ws, |message| {
        message["id"] == "ping-1" && message["type"] == "server.result"
    })
    .await;
    assert_eq!(ping["payload"]["pong"], true);

    // Legacy plane: codex.local.status still flows through the scoped
    // legacy dispatcher and answers as a plain ServerEvent.
    ws.send(WsMessage::Text(
        json!({
            "id": "status-1",
            "type": "codex.local.status",
            "payload": { "codexSessionId": "cdxs_probe", "tenantId": "local" }
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let status = wait_for_ws_message(&mut ws, |message| {
        message["type"] == "codex.control.status"
            && message["payload"]["data"]["requestId"] == "status-1"
    })
    .await;
    assert_eq!(status["payload"]["data"]["codexSessionId"], "cdxs_probe");

    // session.resume replaces the transport hello: scope + replay after
    // the client cursor, answered by a v2 result envelope.
    ws.send(WsMessage::Text(
        json!({
            "id": "resume-1",
            "type": "session.resume",
            "payload": { "sessionCursors": { "cdxs_resume": 1 } }
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let replayed = wait_for_ws_message(&mut ws, |message| {
        message["type"] == "codex.thread.started" && message["payload"]["cursor"] == 2
    })
    .await;
    assert_eq!(replayed["payload"]["codex_session_id"], "cdxs_resume");
    let result = wait_for_ws_message(&mut ws, |message| {
        message["id"] == "resume-1" && message["type"] == "server.result"
    })
    .await;
    assert_eq!(result["payload"]["resumed"], json!(["cdxs_resume"]));

    let _ = ws.close(None).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_ws_auth_matrix_covers_anonymous_and_device_signed_queries() {
    let root = std::env::temp_dir().join(format!("todex-v2-ws-auth-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    fs::create_dir_all(&workspace_root).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let base = Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: false,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    };

    // Token-less deployments keep the historical local trust model: the
    // handshake succeeds under the synthetic `local` principal.
    let state = AppState::new_for_tests(base.clone()).await.unwrap();
    let app = crate::server::loopback_test_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/v2/ws"))
        .await
        .expect("anonymous connect allowed without configured token");
    ws.send(WsMessage::Text(
        json!({ "id": "ping-open", "type": "server.ping", "payload": {} })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let pong = wait_for_ws_message(&mut ws, |message| {
        message["id"] == "ping-open" && message["type"] == "server.result"
    })
    .await;
    assert_eq!(pong["payload"]["pong"], true);
    let _ = ws.close(None).await;

    // Device-secured deployments: unsigned or wrongly signed handshakes
    // fail, and a correctly signed query (browser/Electron path) succeeds.
    let mut secured = base;
    secured.security.enable_auth = true;
    let secured_data_dir = secured.data_dir.clone();
    let state = AppState::new_for_tests(secured).await.unwrap();
    let device = enroll(&secured_data_dir);
    let other = TestDevice::new(23);
    let app = crate::server::loopback_test_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    // Unknown device id.
    assert!(tokio_tungstenite::connect_async(format!(
        "ws://{addr}/v2/ws?{}",
        other.sign_query("/v2/ws")
    ))
    .await
    .is_err());
    // Legacy bearer query tokens are gone entirely.
    assert!(
        tokio_tungstenite::connect_async(format!("ws://{addr}/v2/ws?access_token=whatever"))
            .await
            .is_err()
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/v2/ws?{}",
        device.sign_query("/v2/ws")
    ))
    .await
    .expect("signed query should authenticate");
    ws.send(WsMessage::Text(
        json!({ "id": "ping-secured", "type": "server.ping", "payload": {} })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let pong = wait_for_ws_message(&mut ws, |message| {
        message["id"] == "ping-secured" && message["type"] == "server.result"
    })
    .await;
    assert_eq!(pong["payload"]["pong"], true);
    let _ = ws.close(None).await;
    let _ = fs::remove_dir_all(root);
}

/// Dispatches a subscribe the way the read loop does. The subscription
/// task answers it, so the ack is collected from the outgoing queue with
/// the backfill frames queued before it.
async fn subscribe_and_collect(
    state: &AppState,
    outgoing: &mpsc::Sender<Outbound>,
    events: &mut mpsc::Receiver<Outbound>,
    subscriptions: &mut WsSubscriptions,
    id: &str,
    payload: Value,
) -> (Vec<Value>, Value) {
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    let command = V2Command {
        id: id.to_owned(),
        command_type: "conversation.subscribe".to_owned(),
        payload,
    };
    if let Some(response) = dispatch_command(
        state,
        outgoing,
        subscriptions,
        &event_scope,
        "local",
        "local",
        command,
    )
    .await
    {
        return (Vec::new(), response);
    }
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("subscribe response timeout")
            .expect("outgoing queue open")
            .into_value();
        if frame["id"] == id {
            return (frames, frame);
        }
        frames.push(frame);
    }
}

/// App state whose supervisor publishes through a hub the test controls,
/// plus one conversation owned by `local`.
async fn subscription_fixture(
    name: &str,
) -> (
    PathBuf,
    AppState,
    ConversationStore,
    ConversationEventHub,
    ConversationManifest,
) {
    let root = std::env::temp_dir().join(format!("todex-v2-{name}-{}", Uuid::new_v4()));
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let mut state = AppState::new_for_tests(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: executable.clone(),
            claude_bin: executable.clone(),
            pi_bin: executable.clone(),
            grok_bin: executable,
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    })
    .await
    .unwrap();
    let store = ConversationStore::new(state.config.data_dir.clone())
        .await
        .unwrap();
    let hub = ConversationEventHub::default();
    state.conversations =
        ConversationSupervisor::new(state.config.clone(), store.clone(), hub.clone());
    state.conversation_hub = hub.clone();
    let manifest = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace,
            Some(format!("{name} fixture")),
            None,
        )
        .await
        .unwrap();
    (root, state, store, hub, manifest)
}

/// A client that loads only the journal's tail learns which dialogs still
/// wait below it (with their requests' sequences) and where the newest
/// goal update is, on a first subscribe and on an already-active one.
#[tokio::test]
async fn v2_subscribe_reports_pending_permissions_and_the_goal() {
    let (root, state, store, _hub, manifest) = subscription_fixture("control-state").await;
    let append = |event_type: &'static str, payload: Value| {
        let store = store.clone();
        let id = manifest.id.clone();
        async move {
            store
                .append(&id, event_type, payload)
                .await
                .unwrap()
                .sequence
        }
    };
    append(
        "permission.requested",
        json!({ "permissionId": "p1", "turnId": "t1" }),
    )
    .await;
    let waiting = append(
        "permission.requested",
        json!({ "permissionId": "p2", "turnId": "t1", "scope": "session", "lifetime": "call" }),
    )
    .await;
    append(
        "permission.resolved",
        json!({ "permissionId": "p1", "outcome": "allow_once" }),
    )
    .await;
    append(
        "goal.updated",
        json!({ "provider": "codex", "goal": { "objective": "ship" } }),
    )
    .await;
    let goal = append("goal.updated", json!({ "provider": "codex", "goal": null })).await;
    for index in 0..5 {
        append("fixture.event", json!({ "index": index })).await;
    }

    let (outgoing, mut events) = mpsc::channel(64);
    let mut subscriptions = WsSubscriptions::declared();
    let payload =
        json!({ "conversationId": manifest.id, "afterSequence": goal + 5, "backfillLimit": 0 });
    let (_, ack) = subscribe_and_collect(
        &state,
        &outgoing,
        &mut events,
        &mut subscriptions,
        "first",
        payload.clone(),
    )
    .await;
    let expected = json!([{ "permissionId": "p2", "sequence": waiting, "scope": "session", "answerable": false }]);
    assert_eq!(ack["payload"]["pendingPermissions"], expected);
    assert_eq!(ack["payload"]["goalSequence"], goal);

    let (_, again) = subscribe_and_collect(
        &state,
        &outgoing,
        &mut events,
        &mut subscriptions,
        "again",
        payload,
    )
    .await;
    assert_eq!(again["payload"]["alreadySubscribed"], true);
    assert_eq!(again["payload"]["pendingPermissions"], expected);
    assert_eq!(again["payload"]["goalSequence"], goal);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_subscribe_backfill_does_not_block_later_commands() {
    let (root, state, store, hub, manifest) = subscription_fixture("backfill-bg").await;
    for index in 0..20 {
        store
            .append(&manifest.id, "fixture.event", json!({ "index": index }))
            .await
            .unwrap();
    }
    // A one-slot queue nobody drains yet: the backfill stalls on its
    // second frame, like a slow peer behind a large journal.
    let (outgoing, mut events) = mpsc::channel(1);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    let command = |id: &str, command_type: &str, payload: Value| V2Command {
        id: id.to_owned(),
        command_type: command_type.to_owned(),
        payload,
    };
    let subscribe_payload = json!({ "conversationId": manifest.id, "limit": 1 });

    let deferred = tokio::time::timeout(
        Duration::from_secs(1),
        dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            command("sub-1", "conversation.subscribe", subscribe_payload.clone()),
        ),
    )
    .await
    .expect("subscribe must return before its backfill finishes");
    assert!(deferred.is_none(), "the subscription task sends the ack");

    let pong = tokio::time::timeout(
        Duration::from_secs(1),
        dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            command("ping-1", "server.ping", json!({})),
        ),
    )
    .await
    .expect("ping must not wait behind the backfill")
    .expect("ping is answered inline");
    assert_eq!(pong["id"], "ping-1");
    assert_eq!(pong["payload"]["pong"], true);

    // The slot is reserved before the backfill, so a quick duplicate is
    // deduplicated instead of starting a second backfill.
    let duplicate = dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        "local",
        command("sub-2", "conversation.subscribe", subscribe_payload),
    )
    .await
    .expect("duplicate subscribe is answered inline");
    assert_eq!(duplicate["payload"]["alreadySubscribed"], true);
    assert_eq!(subscriptions.tasks.len(), 1);
    assert!(!subscriptions.tasks[&manifest.id]
        .answered
        .load(std::sync::atomic::Ordering::Acquire));

    // Backfill frames, then the ack with the request id, then live.
    let mut frames = Vec::new();
    let ack = loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap()
            .into_value();
        if frame["id"] == "sub-1" {
            break frame;
        }
        frames.push(frame);
    };
    let sequences = frames
        .iter()
        .map(|frame| {
            assert_eq!(frame["delivery"], "replay");
            frame["payload"]["sequence"].as_u64().unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(sequences, (1..=21).collect::<Vec<_>>());
    assert_eq!(ack["type"], "server.result");
    assert_eq!(
        ack["payload"],
        json!({
            "conversationId": manifest.id,
            "subscribed": true,
            "nextSequence": 21,
            "hasMore": false,
            "lastSequence": 21,
            "pendingPermissions": [],
        })
    );
    let live = store
        .append(&manifest.id, "fixture.live", json!({}))
        .await
        .unwrap();
    hub.publish(live);
    let received = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap()
        .into_value();
    assert_eq!(received["delivery"], "live");
    assert_eq!(received["payload"]["sequence"], 22);

    // Connection teardown aborts the task, which reclaims the channel.
    assert!(hub.has_channel(&manifest.id));
    subscriptions.abort_all();
    tokio::time::timeout(Duration::from_secs(1), async {
        while hub.has_channel(&manifest.id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("an aborted subscription reclaims its channel");
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_unsubscribe_during_backfill_answers_the_pending_subscribe() {
    let (root, state, _store, hub, manifest) = subscription_fixture("unsub-bg").await;
    let (outgoing, mut events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    // Occupy every backfill slot so the subscription stays mid-backfill.
    let _permits = subscriptions
        .backfill_permits
        .clone()
        .acquire_many_owned(MAX_WS_CONCURRENT_BACKFILLS as u32)
        .await
        .unwrap();
    let deferred = dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        "local",
        V2Command {
            id: "sub".to_owned(),
            command_type: "conversation.subscribe".to_owned(),
            payload: json!({ "conversationId": manifest.id }),
        },
    )
    .await;
    assert!(deferred.is_none());

    let unsubscribed = dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        "local",
        V2Command {
            id: "unsub".to_owned(),
            command_type: "conversation.unsubscribe".to_owned(),
            payload: json!({ "conversationId": manifest.id }),
        },
    )
    .await
    .unwrap();
    assert_eq!(unsubscribed["payload"]["unsubscribed"], true);
    assert!(subscriptions.active.lock().await.is_empty());
    assert!(subscriptions.tasks.is_empty());
    assert!(!hub.has_channel(&manifest.id));

    // The cancelled subscribe is answered exactly once, as a result.
    let cancelled = events
        .try_recv()
        .expect("pending subscribe is answered")
        .into_value();
    assert_eq!(cancelled["id"], "sub");
    assert_eq!(cancelled["type"], "server.result");
    assert_eq!(cancelled["payload"]["subscribed"], false);
    assert_eq!(cancelled["payload"]["cancelled"], true);
    assert!(events.try_recv().is_err());
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_lagged_subscription_sends_a_scoped_lag_frame_and_replays() {
    let (root, state, store, hub, manifest) = subscription_fixture("lagged").await;
    // A one-slot queue parks the task on its first live frame while the
    // hub overruns the subscription's broadcast ring.
    let (outgoing, mut events) = mpsc::channel(1);
    let mut subscriptions = WsSubscriptions::declared();
    let (_, ack) = subscribe_and_collect(
        &state,
        &outgoing,
        &mut events,
        &mut subscriptions,
        "sub",
        json!({ "conversationId": manifest.id }),
    )
    .await;
    assert_eq!(ack["type"], "server.result");
    let published = 300;
    for index in 0..published {
        let event = store
            .append(&manifest.id, "fixture.live", json!({ "index": index }))
            .await
            .unwrap();
        hub.publish(event);
    }
    let last_sequence = 1 + published;

    let mut lag_frame = None;
    let mut delivered = Vec::new();
    while delivered.last() != Some(&last_sequence) {
        let frame = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("lagged subscription keeps delivering")
            .unwrap()
            .into_value();
        if frame["type"] == "server.error" {
            lag_frame = Some(frame);
            continue;
        }
        delivered.push(frame["payload"]["sequence"].as_u64().unwrap());
    }
    let lag_frame = lag_frame.expect("lag is reported");
    assert!(lag_frame.get("id").is_none());
    assert_eq!(lag_frame["payload"]["code"], "EVENT_STREAM_LAGGED");
    assert_eq!(lag_frame["payload"]["conversationId"], json!(manifest.id));
    assert!(lag_frame["payload"]["message"]
        .as_str()
        .unwrap()
        .contains("stream lagged"));
    assert_eq!(delivered, (2..=last_sequence).collect::<Vec<_>>());
    subscriptions.abort_all();
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_failed_backfill_frees_the_slot_before_reporting() {
    let (root, state, store, hub, manifest) = subscription_fixture("backfill-fail").await;
    // A full one-slot queue holds the failure frame back until drained.
    let (outgoing, mut events) = mpsc::channel(1);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    let subscribe = || V2Command {
        id: "sub".to_owned(),
        command_type: "conversation.subscribe".to_owned(),
        payload: json!({ "conversationId": manifest.id }),
    };
    let permits = subscriptions
        .backfill_permits
        .clone()
        .acquire_many_owned(MAX_WS_CONCURRENT_BACKFILLS as u32)
        .await
        .unwrap();
    let deferred = dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        "local",
        subscribe(),
    )
    .await;
    assert!(deferred.is_none());
    // The conversation disappears before its backfill starts.
    store.delete(&manifest.id).await.unwrap();
    outgoing
        .send(json!({ "type": "filler" }).into())
        .await
        .unwrap();
    drop(permits);

    // The slot is free before the failure can reach the client.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !subscriptions.active.lock().await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a failed subscription releases its slot before reporting");
    assert_eq!(events.recv().await.unwrap().into_value()["type"], "filler");
    let failure = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap()
        .into_value();
    assert_eq!(failure["id"], "sub");
    assert_eq!(failure["type"], "server.error");
    let retry = dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        "local",
        subscribe(),
    )
    .await
    .expect("retry is answered inline");
    assert_eq!(retry["type"], "server.error");
    assert!(retry["payload"].get("alreadySubscribed").is_none());
    assert!(!hub.has_channel(&manifest.id));
    let _ = fs::remove_dir_all(root);
}

/// An authenticated state with no real providers, for socket tests.
async fn auth_test_state(root: &Path) -> AppState {
    AppState::new_for_tests(auth_test_config(root))
        .await
        .unwrap()
}

/// [`auth_test_state`] without any history recipient, for the key
/// scenarios that register their own and count epochs. The daemon
/// cannot create a conversation without a recipient, so `count`
/// (empty) conversations are written beforehand by a keyless store.
async fn keyless_auth_test_state(root: &Path, count: usize) -> (AppState, Vec<String>) {
    let config = auth_test_config(root);
    let store = ConversationStore::new(config.data_dir.clone())
        .await
        .unwrap();
    let workspace = fs::canonicalize(root.join("workspaces").join("project")).unwrap();
    let mut ids = Vec::new();
    for _ in 0..count {
        let manifest = store
            .create(ConversationManifest::new(
                ProviderKind::ClaudeCode,
                workspace.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        ids.push(manifest.id);
    }
    drop(store);
    (AppState::new(config).await.unwrap(), ids)
}

fn auth_test_config(root: &Path) -> Config {
    let workspace_root = root.join("workspaces");
    fs::create_dir_all(workspace_root.join("project")).unwrap();
    // Conversations are created with Claude Code, which must resolve to
    // an executable; the tests never spawn it.
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: root.join("data"),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: "codex".to_owned(),
            claude_bin: executable,
            pi_bin: "pi".to_owned(),
            grok_bin: "grok".to_owned(),
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: "devin".to_owned(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: "opencode".to_owned(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: "dsh".to_owned(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: "omp".to_owned(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: "agy".to_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: BTreeMap::new(),
            ssh_bin: "ssh".to_owned(),
            provider_idle_timeout_minutes: 0,
            provider_keepalive_seconds: 300,
            provider_prewarm: true,
            legacy_codex_gateway: false,
        },
        security: SecurityConfig {
            enable_auth: true,
            enable_tls: false,
            ..Default::default()
        },
        api: Default::default(),
        deployment: Default::default(),
        ipc: Default::default(),
        update: Default::default(),
        checkpoints: Default::default(),
    }
}

async fn anonymous_test_state(root: &Path) -> AppState {
    let mut state = auth_test_state(root).await;
    Arc::make_mut(&mut state.config).security.enable_auth = false;
    state
}

fn local_request(uri: &str, host: Option<&str>, origin: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().uri(uri);
    if let Some(host) = host {
        builder = builder.header("host", host);
    }
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    builder.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn anonymous_access_is_limited_to_loopback_host_and_local_origins() {
    let root = std::env::temp_dir().join(format!("todex-v2-local-origin-{}", Uuid::new_v4()));
    let app = crate::server::loopback_test_router(anonymous_test_state(&root).await);
    let status = |host: Option<&'static str>, origin: Option<&'static str>| {
        let app = app.clone();
        async move {
            app.oneshot(local_request("/v2/workspaces", host, origin))
                .await
                .unwrap()
                .status()
        }
    };

    for (host, origin) in [
        (Some("127.0.0.1:7345"), None),
        (Some("localhost:7345"), Some("http://localhost:5173")),
        (Some("[::1]:7345"), Some("http://[::1]:5173")),
        (Some("127.0.0.1"), Some("https://127.0.0.1")),
        // The desktop app rewrites its `null` / `file://` origins to this.
        (Some("127.0.0.1:7345"), Some("todex-desktop://app")),
    ] {
        assert_eq!(
            status(host, origin).await,
            StatusCode::OK,
            "{host:?} {origin:?}"
        );
    }
    for (host, origin) in [
        // DNS rebinding: the attacker's name resolves to 127.0.0.1.
        (Some("rebind.attacker.example:7345"), None),
        (Some("192.168.1.20:7345"), None),
        (None, None),
        // Cross-site requests from a page the user has open.
        (Some("127.0.0.1:7345"), Some("https://attacker.example")),
        (
            Some("127.0.0.1:7345"),
            Some("http://localhost.attacker.example"),
        ),
        (Some("127.0.0.1:7345"), Some("chrome-extension://abcdef")),
        (Some("127.0.0.1:7345"), Some("not an origin")),
        // Any page can produce `null` from a sandboxed iframe; `file://`
        // pages are not trusted either.
        (Some("127.0.0.1:7345"), Some("null")),
        (Some("127.0.0.1:7345"), Some("file://")),
        (Some("127.0.0.1:7345"), Some("file:///Users/me/evil.html")),
        (Some("127.0.0.1:7345"), Some("todex-desktop://app.attacker")),
        (Some("127.0.0.1:7345"), Some("todex-desktop://evil")),
    ] {
        assert_eq!(
            status(host, origin).await,
            StatusCode::FORBIDDEN,
            "{host:?} {origin:?}"
        );
    }

    // `/v2/version` stays reachable but only local callers see paths.
    let version = |host: &'static str, origin: Option<&'static str>| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(local_request("/v2/version", Some(host), origin))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            serde_json::from_slice::<Value>(
                &to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
            )
            .unwrap()
        }
    };
    assert!(version("127.0.0.1:7345", None).await["data_dir"].is_string());
    let foreign = version("rebind.attacker.example:7345", None).await;
    assert_eq!(foreign["name"], "todex-agentd");
    assert!(foreign.get("data_dir").is_none());
    assert!(version("127.0.0.1:7345", Some("https://attacker.example"))
        .await
        .get("workspace_roots")
        .is_none());
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anonymous_websocket_rejects_cross_site_origins() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let root = std::env::temp_dir().join(format!("todex-v2-ws-origin-{}", Uuid::new_v4()));
    let app = crate::server::loopback_test_router(anonymous_test_state(&root).await);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let connect = |origin: &'static str| async move {
        let mut request = format!("ws://{addr}/v2/ws").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
        tokio_tungstenite::connect_async(request).await
    };
    assert!(connect("https://attacker.example").await.is_err());
    assert!(connect("null").await.is_err());
    assert!(connect("file://").await.is_err());
    let (mut ws, _) = connect("todex-desktop://app").await.unwrap();
    let _ = ws.close(None).await;
    let (mut ws, _) = connect("http://localhost:5173").await.unwrap();
    let _ = ws.close(None).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn credentials_are_checked_before_the_body_is_read() {
    let root = std::env::temp_dir().join(format!("todex-v2-auth-body-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);
    // Reading this body fails, which the middleware would report as
    // INVALID_REQUEST; UNAUTHENTICATED proves it was never polled.
    let unread_body = || {
        Body::from_stream(futures_util::stream::once(async {
            Err::<axum::body::Bytes, std::io::Error>(std::io::Error::other(
                "body must not be read before the credential check",
            ))
        }))
    };
    let anonymous = Request::post("/v2/git/run")
        .header("content-type", "application/json")
        .body(unread_body())
        .unwrap();
    let response = app.clone().oneshot(anonymous).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let stranger = TestDevice::new(42);
    let mut unknown_device = Request::post("/v2/git/run")
        .header("content-type", "application/json")
        .body(unread_body())
        .unwrap();
    for (name, value) in stranger.sign("POST", "/v2/git/run", b"{}") {
        unknown_device
            .headers_mut()
            .insert(name, value.parse().unwrap());
    }
    let response = app.clone().oneshot(unknown_device).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // A registered device gets past the credential check, so its body is
    // read (and here fails to read).
    let mut registered = Request::post("/v2/git/run")
        .header("content-type", "application/json")
        .body(unread_body())
        .unwrap();
    for (name, value) in device.sign("POST", "/v2/git/run", b"{}") {
        registered
            .headers_mut()
            .insert(name, value.parse().unwrap());
    }
    let response = app.oneshot(registered).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn cancel_accepts_an_optional_turn_id_over_rest_and_websocket() {
    let root = std::env::temp_dir().join(format!("todex-v2-cancel-turn-{}", Uuid::new_v4()));
    let state = anonymous_test_state(&root).await;
    let manifest = state
        .conversations
        .create_for_tests(
            ProviderKind::Codex,
            fs::canonicalize(root.join("workspaces/project")).unwrap(),
        )
        .await
        .unwrap();
    let app = crate::server::loopback_test_router(state.clone());
    let cancel = |body: &'static str, content_type: Option<&'static str>| {
        let app = app.clone();
        let uri = format!("/v2/conversations/{}/cancel", manifest.id);
        async move {
            let mut request = Request::post(uri).header("host", "127.0.0.1:7345");
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let response = app
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap())
        }
    };

    // No body, JSON content type or not: the reply predates turn ids.
    for content_type in [None, Some("application/json")] {
        let (status, body) = cancel("", content_type).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({ "conversationId": manifest.id, "accepted": true })
        );
    }
    let (status, body) = cancel("{}", Some("application/json")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("cancelled").is_none());
    // A named turn that is not running is a no-op, not an error.
    let (status, body) = cancel(r#"{"turnId":"turn_gone"}"#, Some("application/json")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["cancelled"], false);
    assert_eq!(body["turnId"], "turn_gone");
    assert!(body["activeTurnId"].is_null());
    let (status, _) = cancel("not json", Some("application/json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (outgoing, _events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    for (command_type, payload, cancelled) in [
        (
            "conversation.stop",
            json!({ "conversationId": manifest.id, "turnId": "turn_gone" }),
            Some(false),
        ),
        (
            "conversation.interrupt",
            json!({ "conversationId": manifest.id }),
            None,
        ),
    ] {
        let result = dispatch_command_inner(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            "local",
            &V2Command {
                id: command_type.to_owned(),
                command_type: command_type.to_owned(),
                payload,
            },
        )
        .await
        .unwrap();
        assert_eq!(result["accepted"], true);
        assert_eq!(result.get("cancelled").and_then(Value::as_bool), cancelled);
        if cancelled.is_some() {
            assert!(result["activeTurnId"].is_null());
        }
    }
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_conversation_warm_answers_over_the_socket_and_http() {
    let root = std::env::temp_dir().join(format!("todex-v2-warm-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let served = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, served).await;
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/v2/ws?{}",
        device.sign_query("/v2/ws")
    ))
    .await
    .unwrap();
    let send = |value: Value| WsMessage::Text(value.to_string().into());

    ws.send(send(
        json!({ "id": "w0", "type": "conversation.warm", "payload": { "conversationId": "nope" } }),
    ))
    .await
    .unwrap();
    assert_eq!(
        wait_for_ws_message(&mut ws, |m| m["id"] == "w0").await["type"],
        "server.error"
    );
    ws.send(send(
        json!({ "id": "w1", "type": "conversation.warm", "payload": {} }),
    ))
    .await
    .unwrap();
    assert_eq!(
        wait_for_ws_message(&mut ws, |m| m["id"] == "w1").await["type"],
        "server.error"
    );

    // The workspace no longer exists: skipped with a reason. Claude
    // Code resolves to the test binary, so the driver is available even
    // where no provider CLI is installed.
    let workspace = std::fs::canonicalize(root.join("workspaces/project")).unwrap();
    let gone = workspace.join("gone");
    fs::create_dir_all(&gone).unwrap();
    let manifest = state
        .conversations
        .create_for_tests(ProviderKind::ClaudeCode, gone.clone())
        .await
        .unwrap();
    fs::remove_dir(&gone).unwrap();
    ws.send(send(json!({ "id": "w2", "type": "conversation.warm", "payload": { "conversationId": manifest.id } })))
        .await
        .unwrap();
    let warmed = wait_for_ws_message(&mut ws, |m| m["id"] == "w2").await;
    assert_eq!(warmed["type"], "server.result", "{warmed}");
    assert_eq!(
        warmed["payload"],
        json!({ "conversationId": manifest.id, "warmed": false, "reason": "workspace_unavailable" })
    );

    let response = app
        .clone()
        .oneshot(signed_request(
            &device,
            "POST",
            &format!("/v2/conversations/{}/warm", manifest.id),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(body, warmed["payload"]);

    let foreign = state
        .conversations
        .create_owned(
            "other-owner",
            ProviderKind::ClaudeCode,
            workspace,
            None,
            None,
        )
        .await
        .unwrap();
    let denied = app
        .clone()
        .oneshot(signed_request(
            &device,
            "POST",
            &format!("/v2/conversations/{}/warm", foreign.id),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn command_lanes_chain_one_lane_and_forget_finished_ones() {
    let mut lanes = CommandLanes::default();
    let a = Some("a".to_owned());
    let mut first = lanes.enqueue(a.clone());
    assert!(first.predecessor.take().is_none());
    let mut second = lanes.enqueue(a.clone());
    let mut other = lanes.enqueue(None);
    assert!(other.predecessor.take().is_none(), "lanes are independent");
    let mut second_waits = second.predecessor.take().expect("same lane waits");
    assert!(second_waits.try_recv().is_err());
    // A finished command, however it ended, releases the next one.
    drop(first);
    assert!(second_waits.await.is_err());
    drop((second, other));
    let _b = lanes.enqueue(Some("b".to_owned()));
    assert_eq!(lanes.lanes.len(), 1, "finished lanes are dropped");

    // Queued and running commands count toward one lane's depth only.
    let mut held = (0..MAX_WS_LANE_DEPTH)
        .map(|_| lanes.enqueue(a.clone()))
        .collect::<Vec<_>>();
    assert!(lanes.is_full(&a));
    assert!(!lanes.is_full(&None) && !lanes.is_full(&Some("b".to_owned())));
    drop(held.remove(0));
    assert!(!lanes.is_full(&a), "a finished command frees its place");
    drop(held);
    assert!(!lanes.is_full(&a));
}

#[tokio::test]
async fn a_lane_answer_stuck_behind_a_full_queue_wakes_the_read_loop() {
    let root = std::env::temp_dir().join(format!("todex-v2-lane-stall-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    // A queue nobody reads, already full.
    let (outgoing, _unread) = mpsc::channel::<Outbound>(1);
    outgoing.send(json!({}).into()).await.unwrap();
    let context = LaneContext {
        state,
        owner_id: "local".to_owned(),
        device_id: "local".to_owned(),
        outgoing: outgoing.downgrade(),
        closed: Arc::default(),
        stalled: Arc::new(tokio::sync::Notify::new()),
        queue_timeout: Duration::from_millis(100),
    };
    let limit = Arc::new(Semaphore::new(1));
    context.spawn(
        limit.clone().try_acquire_owned().unwrap(),
        None,
        V2Command {
            id: "p0".to_owned(),
            command_type: "server.ping".to_owned(),
            payload: json!({}),
        },
        true,
    );
    tokio::time::timeout(Duration::from_secs(5), context.stalled.notified())
        .await
        .expect("a stalled answer must stop the connection");
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_ws_a_panicking_lane_command_is_answered_and_frees_its_lane() {
    let mut lane = StuckLane::new("lanes-panic", true, None).await;
    lane.release().await;
    lane.send(ws_command(
        "a0",
        "conversation.queue.list",
        json!({ "conversationId": lane.stuck.id, "panicForTests": true }),
    ))
    .await;
    lane.send(lane.command("a1", "conversation.queue.list"))
        .await;
    let seen = ws_answers(&mut lane.ws, |seen| {
        answered(seen, "a0") && answered(seen, "a1")
    })
    .await;
    assert_eq!(seen[0].0, "a0", "{seen:?}");
    assert_eq!(seen[0].1["type"], "server.error", "{seen:?}");
    assert_eq!(seen[0].1["payload"]["code"], "INTERNAL_ERROR", "{seen:?}");
    assert_eq!(seen[1].1["type"], "server.result", "{seen:?}");
}

type TestWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Answers in arrival order, keyed by command id, until `until` holds.
async fn ws_answers(
    ws: &mut TestWs,
    until: impl Fn(&[(String, Value)]) -> bool,
) -> Vec<(String, Value)> {
    let mut seen = Vec::new();
    while !until(&seen) {
        let message = wait_for_ws_message(ws, |m| m["id"].is_string()).await;
        seen.push((message["id"].as_str().unwrap().to_owned(), message));
    }
    seen
}

fn answered(seen: &[(String, Value)], id: &str) -> bool {
    seen.iter().any(|(seen, _)| seen == id)
}

fn ws_command(id: &str, command_type: &str, payload: Value) -> WsMessage {
    WsMessage::Text(
        json!({ "id": id, "type": command_type, "payload": payload })
            .to_string()
            .into(),
    )
}

/// A signed `/v2/ws` client on a daemon whose conversation `stuck`
/// cannot start a turn until [`Self::release`]: the CLI execution gate
/// is held for writing, so a prompt waits for it. Without
/// `prompt_succeeds`, the workspace is moved away before the release, so
/// the waiting prompt then fails.
struct StuckLane {
    root: PathBuf,
    state: AppState,
    addr: std::net::SocketAddr,
    device: TestDevice,
    ws: TestWs,
    stuck: ConversationManifest,
    prompt_succeeds: bool,
    gate: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
}

impl StuckLane {
    async fn new(name: &str, prompt_succeeds: bool, claude_bin: Option<&Path>) -> Self {
        let root = std::env::temp_dir().join(format!("todex-v2-{name}-{}", Uuid::new_v4()));
        let mut config = auth_test_config(&root);
        if let Some(claude_bin) = claude_bin {
            config.agent.claude_bin = claude_bin.display().to_string();
        }
        let state = AppState::new_for_tests(config).await.unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let ws = Self::connect(addr, &device).await;
        let workspace = std::fs::canonicalize(root.join("workspaces/project")).unwrap();
        let stuck = state
            .conversations
            .create_for_tests(ProviderKind::ClaudeCode, workspace)
            .await
            .unwrap();
        let gate = state.cli_execution_gate.clone().write_owned().await;
        Self {
            root,
            state,
            addr,
            device,
            ws,
            stuck,
            prompt_succeeds,
            gate: Some(gate),
        }
    }

    async fn connect(addr: std::net::SocketAddr, device: &TestDevice) -> TestWs {
        tokio_tungstenite::connect_async(format!(
            "ws://{addr}/v2/ws?{}",
            device.sign_query("/v2/ws")
        ))
        .await
        .unwrap()
        .0
    }

    /// A command for the stuck conversation.
    fn command(&self, id: &str, command_type: &str) -> WsMessage {
        ws_command(
            id,
            command_type,
            json!({ "conversationId": self.stuck.id, "text": "hello" }),
        )
    }

    async fn send(&mut self, message: WsMessage) {
        self.ws.send(message).await.unwrap();
    }

    async fn release(&mut self) {
        if !self.prompt_succeeds {
            let workspace = &self.stuck.workspace;
            fs::rename(workspace, workspace.with_extension("moved")).unwrap();
        }
        drop(self.gate.take());
    }
}

impl Drop for StuckLane {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The journal's terminal event for `turn_id`, once there is one.
#[cfg(unix)]
async fn terminal_turn_event(
    state: &AppState,
    conversation_id: &str,
    turn_id: &str,
) -> crate::conversation::ConversationEvent {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let terminal = state
                .conversations
                .history_for_tests(conversation_id)
                .await
                .into_iter()
                .find(|event| {
                    event.payload["turnId"] == turn_id
                        && matches!(
                            event.event_type.as_str(),
                            "turn.completed" | "turn.cancelled" | "turn.failed"
                        )
                });
            if let Some(terminal) = terminal {
                return terminal;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the turn never ended")
}

/// The turn ended because it was cancelled. A cancel that lands while
/// Claude Code is still in its startup handshake is journalled by the
/// driver as a failed initialization rather than `turn.cancelled`, and a
/// session stopped before its queued turn started fails that turn.
#[cfg(unix)]
fn assert_ended_by_cancel(terminal: &crate::conversation::ConversationEvent) {
    let cancelled = terminal.event_type == "turn.cancelled"
        || (terminal.event_type == "turn.failed"
            && terminal.payload["message"].as_str().is_some_and(|message| {
                message.contains("initialization cancelled")
                    || message.contains("session closed before the turn started")
            }));
    assert!(cancelled, "{terminal:?}");
}

/// A Claude Code stand-in that starts and never answers, so a turn only
/// ends when it is cancelled.
#[cfg(unix)]
fn silent_claude(root: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(root).unwrap();
    let path = root.join("silent-claude");
    fs::write(&path, "#!/bin/sh\nexec sleep 30\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_ws_a_stuck_conversation_command_blocks_only_its_own_lane() {
    let mut lane = StuckLane::new("lanes", false, None).await;
    let other = lane
        .state
        .conversations
        .create_for_tests(ProviderKind::ClaudeCode, lane.stuck.workspace.clone())
        .await
        .unwrap();

    // The prompt and the commands queued behind it fill the lane.
    let queued = (0..MAX_WS_LANE_DEPTH)
        .map(|index| format!("a{index}"))
        .collect::<Vec<_>>();
    lane.send(lane.command("a0", "conversation.prompt")).await;
    for id in &queued[1..] {
        lane.send(lane.command(id, "conversation.queue.list")).await;
    }
    // One past the lane's depth is refused at once; other lanes and the
    // read loop keep answering.
    lane.send(lane.command("full", "conversation.queue.list"))
        .await;
    lane.send(ws_command(
        "b0",
        "conversation.queue.list",
        json!({ "conversationId": other.id }),
    ))
    .await;
    lane.send(ws_command("p0", "server.ping", json!({}))).await;
    let early = ws_answers(&mut lane.ws, |seen| {
        ["full", "b0", "p0"].iter().all(|id| answered(seen, id))
    })
    .await;
    assert!(
        !queued.iter().any(|id| answered(&early, id)),
        "the stuck conversation answered early: {early:?}"
    );
    let full = &early.iter().find(|(id, _)| id == "full").unwrap().1;
    assert_eq!(full["type"], "server.error", "{full}");
    assert_eq!(full["payload"]["code"], "RESOURCE_EXHAUSTED", "{full}");
    let other_queue = &early.iter().find(|(id, _)| id == "b0").unwrap().1;
    assert_eq!(other_queue["type"], "server.result", "{other_queue}");

    lane.release().await;
    let rest = ws_answers(&mut lane.ws, |seen| {
        queued.iter().all(|id| answered(seen, id))
    })
    .await;
    let answers = rest
        .iter()
        .filter(|(id, _)| id.starts_with('a'))
        .collect::<Vec<_>>();
    assert_eq!(
        answers.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        queued,
        "one conversation's commands ran out of order"
    );
    // The prompt waited for the gate and saw the workspace was gone.
    assert_eq!(answers[0].1["type"], "server.error", "{}", answers[0].1);
    for (id, answer) in &answers[1..] {
        assert_eq!(answer["type"], "server.result", "{id}: {answer}");
    }
    // The drained lane has room again.
    lane.send(lane.command("again", "conversation.queue.list"))
        .await;
    let again = wait_for_ws_message(&mut lane.ws, |m| m["id"] == "again").await;
    assert_eq!(again["type"], "server.result", "{again}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_ws_queued_lane_commands_do_not_start_after_a_disconnect() {
    let mut lane = StuckLane::new("lanes-closed", false, None).await;
    // A paused queue item, so adding it has an effect but starts nothing.
    let queue_add = |id: &str, conversation_id: &str| {
        ws_command(
            id,
            "conversation.queue.add",
            json!({ "conversationId": conversation_id, "text": "later", "paused": true }),
        )
    };

    lane.send(lane.command("a0", "conversation.prompt")).await;
    for id in ["q1", "q2", "q3"] {
        lane.send(queue_add(id, &lane.stuck.id)).await;
    }
    // Answered after the queue items were queued.
    lane.send(ws_command("p0", "server.ping", json!({}))).await;
    wait_for_ws_message(&mut lane.ws, |m| m["id"] == "p0").await;

    let mut events = lane.state.events.subscribe();
    lane.ws.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while events.recv().await.unwrap().event_type != "server.websocket.disconnected" {}
    })
    .await
    .expect("the daemon never noticed the disconnect");

    // The prompt that had started finishes; the queued adds never start.
    lane.release().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let workspace = &lane.stuck.workspace;
    fs::rename(workspace.with_extension("moved"), workspace).unwrap();
    let mut ws = StuckLane::connect(lane.addr, &lane.device).await;
    ws.send(lane.command("l0", "conversation.queue.list"))
        .await
        .unwrap();
    let list = wait_for_ws_message(&mut ws, |m| m["id"] == "l0").await;
    assert_eq!(list["payload"]["queue"]["items"], json!([]), "{list}");

    // The same add on a live connection does queue an item.
    ws.send(queue_add("q4", &lane.stuck.id)).await.unwrap();
    let added = wait_for_ws_message(&mut ws, |m| m["id"] == "q4").await;
    assert_eq!(added["payload"]["status"], "queued", "{added}");
    ws.send(lane.command("l1", "conversation.queue.list"))
        .await
        .unwrap();
    let list = wait_for_ws_message(&mut ws, |m| m["id"] == "l1").await;
    assert_eq!(
        list["payload"]["queue"]["items"].as_array().unwrap().len(),
        1,
        "{list}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_ws_stop_behind_a_stuck_prompt_answers_at_once_and_cancels_the_turn() {
    let scripts = std::env::temp_dir().join(format!("todex-v2-stop-bin-{}", Uuid::new_v4()));
    let claude = silent_claude(&scripts);
    let mut lane = StuckLane::new("lanes-stop", true, Some(&claude)).await;

    lane.send(lane.command("a0", "conversation.prompt")).await;
    lane.send(ws_command(
        "s0",
        "conversation.stop",
        json!({ "conversationId": lane.stuck.id }),
    ))
    .await;
    let early = ws_answers(&mut lane.ws, |seen| answered(seen, "s0")).await;
    assert!(!answered(&early, "a0"), "{early:?}");
    let stop = &early.iter().find(|(id, _)| id == "s0").unwrap().1;
    assert_eq!(stop["type"], "server.result", "{stop}");

    lane.release().await;
    let prompt = wait_for_ws_message(&mut lane.ws, |m| m["id"] == "a0").await;
    assert_eq!(prompt["type"], "server.result", "{prompt}");
    let turn_id = prompt["payload"]["turnId"].as_str().unwrap();
    let terminal = terminal_turn_event(&lane.state, &lane.stuck.id, turn_id).await;
    assert_ended_by_cancel(&terminal);
    let _ = fs::remove_dir_all(scripts);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_ws_cancel_right_after_a_prompt_cancels_its_turn() {
    let scripts = std::env::temp_dir().join(format!("todex-v2-cancel-bin-{}", Uuid::new_v4()));
    let claude = silent_claude(&scripts);
    let mut lane = StuckLane::new("lanes-cancel", true, Some(&claude)).await;
    lane.release().await;

    // The Stop button does not know the turn id yet.
    lane.send(lane.command("a0", "conversation.prompt")).await;
    lane.send(ws_command(
        "c0",
        "conversation.cancel",
        json!({ "conversationId": lane.stuck.id }),
    ))
    .await;
    let seen = ws_answers(&mut lane.ws, |seen| {
        answered(seen, "a0") && answered(seen, "c0")
    })
    .await;
    let answer = |id: &str| &seen.iter().find(|(seen, _)| seen == id).unwrap().1;
    assert_eq!(answer("c0")["type"], "server.result", "{}", answer("c0"));
    let prompt = answer("a0");
    assert_eq!(prompt["type"], "server.result", "{prompt}");
    let turn_id = prompt["payload"]["turnId"].as_str().unwrap();
    let terminal = terminal_turn_event(&lane.state, &lane.stuck.id, turn_id).await;
    assert_ended_by_cancel(&terminal);
    let _ = fs::remove_dir_all(scripts);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_workspace_cancels_its_running_turns() {
    let root = std::env::temp_dir().join(format!("todex-v2-delete-ws-{}", Uuid::new_v4()));
    let claude = silent_claude(&root.join("bin"));
    let mut config = auth_test_config(&root);
    config.agent.claude_bin = claude.display().to_string();
    let state = AppState::new_for_tests(config).await.unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let workspace = std::fs::canonicalize(root.join("workspaces/project")).unwrap();
    let payload = json!({
        "workspaces": [{
            "id": "client-project",
            "name": "project",
            "path": workspace.display().to_string(),
            "sessionId": "session",
            "tenantId": "local",
            "threadId": "",
            "model": "gpt-5",
            "reasoningEffort": null,
            "approvalPolicy": "on-request",
            "sandboxMode": "workspace-write",
            "serviceTier": null,
            "localAdapterState": "idle",
            "createdAt": 1,
            "updatedAt": 1
        }]
    })
    .to_string();
    let synced = app
        .clone()
        .oneshot(signed_request(&device, "PUT", "/v2/workspaces", &payload))
        .await
        .unwrap();
    assert_eq!(synced.status(), StatusCode::OK);
    let synced: Value =
        serde_json::from_slice(&to_bytes(synced.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    let workspace_id = synced["workspaces"][0]["id"].as_str().unwrap().to_owned();

    // No trust step: a registered workspace runs at once.
    let manifest = state
        .conversations
        .create_for_tests(ProviderKind::ClaudeCode, workspace)
        .await
        .unwrap();
    let turn_id = state
        .conversations
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();

    let deleted = app
        .clone()
        .oneshot(signed_request(
            &device,
            "DELETE",
            &format!("/v2/workspaces/{workspace_id}"),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let deleted: Value =
        serde_json::from_slice(&to_bytes(deleted.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(
        deleted,
        json!({ "workspaceId": workspace_id, "deleted": true, "cancelledTurns": 1 })
    );
    let terminal = terminal_turn_event(&state, &manifest.id, &turn_id).await;
    assert_ended_by_cancel(&terminal);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_ws_agent_browser_watch_is_owner_only_and_executor_frames_are_retired() {
    let root = std::env::temp_dir().join(format!("todex-v2-browser-watch-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/v2/ws?{}",
        device.sign_query("/v2/ws")
    ))
    .await
    .unwrap();
    let send = |value: Value| WsMessage::Text(value.to_string().into());

    // Older desktops still register; nothing happens.
    ws.send(send(json!({ "id": "reg", "type": "executor.register", "payload": { "capabilities": ["browser", "screen"], "platform": "darwin" } })))
        .await
        .unwrap();
    let registered = wait_for_ws_message(&mut ws, |m| m["id"] == "reg").await;
    assert_eq!(registered["type"], "server.result");
    assert_eq!(registered["payload"]["retired"], true);
    ws.send(send(json!({ "type": "tunnel.open", "payload": { "streamId": "s", "conversationId": "c", "port": 5173 } })))
        .await
        .unwrap();
    let closed = wait_for_ws_message(&mut ws, |m| m["type"] == "tunnel.close").await;
    assert_eq!(closed["payload"]["streamId"], "s");

    // Only conversations the device may read can be watched.
    ws.send(send(json!({ "id": "w0", "type": "agentBrowser.watch", "payload": { "conversationId": "nope" } })))
        .await
        .unwrap();
    assert_eq!(
        wait_for_ws_message(&mut ws, |m| m["id"] == "w0").await["type"],
        "server.error"
    );
    let manifest = state
        .conversations
        .create_for_tests(
            ProviderKind::Codex,
            std::fs::canonicalize(root.join("workspaces/project")).unwrap(),
        )
        .await
        .unwrap();
    ws.send(send(json!({ "id": "w1", "type": "agentBrowser.watch", "payload": { "conversationId": manifest.id } })))
        .await
        .unwrap();
    let watching = wait_for_ws_message(&mut ws, |m| m["id"] == "w1").await;
    assert_eq!(watching["payload"]["watching"], true);
    // No tab yet: the stream says so instead of staying silent.
    let first = wait_for_ws_message(&mut ws, |m| m["type"] == "agentBrowser.frame").await;
    assert_eq!(first["payload"]["conversationId"], manifest.id);
    assert_eq!(first["payload"]["closed"], true);
    ws.send(send(json!({ "id": "u1", "type": "agentBrowser.unwatch", "payload": { "conversationId": manifest.id } })))
        .await
        .unwrap();
    assert_eq!(
        wait_for_ws_message(&mut ws, |m| m["id"] == "u1").await["payload"]["watching"],
        false
    );
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_ws_agent_browser_view_of_an_open_tab_never_starts_closed_and_ends_on_a_crash() {
    let root = std::env::temp_dir().join(format!("todex-v2-browser-tab-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/v2/ws?{}",
        device.sign_query("/v2/ws")
    ))
    .await
    .unwrap();
    let send = |value: Value| WsMessage::Text(value.to_string().into());
    let manifest = state
        .conversations
        .create_for_tests(
            ProviderKind::Codex,
            std::fs::canonicalize(root.join("workspaces/project")).unwrap(),
        )
        .await
        .unwrap();
    // A tab exists (in a scripted Chromium) before anyone watches.
    let browser = state.agent_desktop.browser().clone();
    let chromium = browser.script_chromium();
    browser
        .invoke(
            &manifest.id,
            &json!({ "id": "w", "path": "/w" }),
            "browser_open",
            &json!({ "url": "http://localhost:5173/" }),
            true,
        )
        .await
        .unwrap();
    ws.send(send(json!({ "id": "w1", "type": "agentBrowser.watch", "payload": { "conversationId": manifest.id } })))
        .await
        .unwrap();
    wait_for_ws_message(&mut ws, |m| m["id"] == "w1").await;
    // Nothing to show yet is not "closed".
    let silent = tokio::time::timeout(
        Duration::from_millis(400),
        wait_for_ws_message(&mut ws, |m| m["type"] == "agentBrowser.frame"),
    )
    .await;
    assert!(silent.is_err(), "no frame message before the first frame");
    chromium.emit(
        0,
        &json!({ "method": "Page.screencastFrame", "sessionId": "S-T1",
            "params": { "data": "AAAA", "sessionId": 1, "metadata": { "deviceWidth": 4, "deviceHeight": 2 } } }),
    );
    let frame = wait_for_ws_message(&mut ws, |m| m["type"] == "agentBrowser.frame").await;
    assert_eq!(frame["payload"]["data"], "AAAA");
    assert!(frame["payload"].get("closed").is_none());
    // The browser crashes: the view ends.
    chromium.crash(0);
    let ended = wait_for_ws_message(&mut ws, |m| {
        m["type"] == "agentBrowser.frame" && m["payload"]["closed"] == true
    })
    .await;
    assert_eq!(ended["payload"]["conversationId"], manifest.id);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn agent_desktop_routes_toggle_revoke_and_serve_shots() {
    let root = std::env::temp_dir().join(format!("todex-v2-agent-desktop-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());
    let send = |request: Request<Body>| {
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
            )
        }
    };

    let unsigned = Request::builder()
        .uri("/v2/agent-desktop")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(unsigned).await.0, StatusCode::UNAUTHORIZED);
    let (status, body) = send(signed_request(&device, "GET", "/v2/agent-desktop", "")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (
            body["enabled"].clone(),
            body["computerEnabled"].clone(),
            body["executors"].clone()
        ),
        (json!(false), json!(false), json!([]))
    );
    let (status, body) = send(signed_request(
        &device,
        "PUT",
        "/v2/agent-desktop",
        r#"{"enabled":true}"#,
    ))
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    assert!(state.agent_desktop.enabled().await);
    let (status, _) = send(signed_request(
        &device,
        "PUT",
        "/v2/agent-desktop",
        r#"{"enabled":true,"x":1}"#,
    ))
    .await;
    assert!(status.is_client_error());
    let (status, _) = send(signed_request(&device, "PUT", "/v2/agent-desktop", "{}")).await;
    assert!(status.is_client_error());
    let (_, body) = send(signed_request(
        &device,
        "PUT",
        "/v2/agent-desktop",
        r#"{"computerEnabled":true}"#,
    ))
    .await;
    assert_eq!(
        (body["enabled"].clone(), body["computerEnabled"].clone()),
        (json!(true), json!(true))
    );
    // Computer Use runs on this host; tests have no host UI to confirm.
    assert!(body["computer"]["host"].is_string());
    assert_eq!(body["computer"]["available"], false);
    assert_eq!(body["computerEngine"], "native");
    assert_eq!(
        body["computerEngines"]["agentDesktop"]["version"],
        crate::computer::agent_desktop_engine::AGENT_DESKTOP_VERSION
    );
    let (status, body) = send(signed_request(
        &device,
        "PUT",
        "/v2/agent-desktop",
        r#"{"computerEngine":"agentDesktop"}"#,
    ))
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["computerEngine"], "agentDesktop");
    assert_eq!(body["computerEnabled"], true);
    assert_eq!(body["computerEngines"]["agentDesktop"]["available"], false);
    let (status, _) = send(signed_request(
        &device,
        "PUT",
        "/v2/agent-desktop",
        r#"{"computerEngine":"warp"}"#,
    ))
    .await;
    assert!(status.is_client_error());
    send(signed_request(
        &device,
        "PUT",
        "/v2/agent-desktop",
        r#"{"computerEngine":"native"}"#,
    ))
    .await;

    let manifest = state
        .conversations
        .create_for_tests(
            ProviderKind::Codex,
            std::fs::canonicalize(root.join("workspaces/project")).unwrap(),
        )
        .await
        .unwrap();
    let uri = format!("/v2/conversations/{}/agent-desktop", manifest.id);
    let (_, body) = send(signed_request(&device, "DELETE", &uri, "")).await;
    assert_eq!(body["revoked"], false);
    state.agent_desktop.set_grant(
        &manifest.id,
        crate::agent_desktop::Grant {
            device_id: "dev_x".into(),
            device_name: "X".into(),
        },
    );
    let (_, body) = send(signed_request(&device, "DELETE", &uri, "")).await;
    assert_eq!(body["revoked"], true);
    assert!(state.agent_desktop.grant(&manifest.id).is_none());
    // Stopping only Computer Use keeps the browser grant.
    let x = || crate::agent_desktop::Grant {
        device_id: "dev_x".into(),
        device_name: "X".into(),
    };
    state.agent_desktop.set_grant(&manifest.id, x());
    state.agent_desktop.set_computer_grant(&manifest.id, x());
    state.agent_desktop.claim_screen(&manifest.id).unwrap();
    let (_, body) = send(signed_request(
        &device,
        "DELETE",
        &format!("{uri}?capability=screen"),
        "",
    ))
    .await;
    assert_eq!(body["revoked"], true);
    assert!(state.agent_desktop.computer_grant(&manifest.id).is_none());
    assert!(state.agent_desktop.grant(&manifest.id).is_some());
    assert!(state.agent_desktop.claim_screen("someone-else").is_ok());
    let (status, _) = send(signed_request(
        &device,
        "DELETE",
        &format!("{uri}?capability=disk"),
        "",
    ))
    .await;
    assert!(status.is_client_error());
    let history = state.conversations.history_for_tests(&manifest.id).await;
    assert!(history
        .iter()
        .any(|event| event.event_type == "desktop.browser.grant"
            && event.payload["status"] == "revoked"));

    // No live frame for a conversation not controlling the screen.
    let (status, _) = send(signed_request(
        &device,
        "GET",
        &format!("/v2/conversations/{}/agent-desktop/frame", manifest.id),
        "",
    ))
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let shot = state
        .agent_desktop
        .shots()
        .save(&manifest.id, b"jpeg".to_vec())
        .await
        .unwrap();
    let (status, body) = send(signed_request(
        &device,
        "GET",
        &format!("/v2/conversations/{}/agent-shots/{shot}", manifest.id),
        "",
    ))
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["dataUrl"], "data:image/jpeg;base64,anBlZw==");
    let (status, _) = send(signed_request(
        &device,
        "GET",
        &format!("/v2/conversations/{}/agent-shots/..%2F..%2Fx", manifest.id),
        "",
    ))
    .await;
    assert!(status.is_client_error());
    let (status, _) = send(signed_request(
        &device,
        "GET",
        &format!("/v2/conversations/nope/agent-shots/{shot}"),
        "",
    ))
    .await;
    assert!(status.is_client_error());
    let _ = fs::remove_dir_all(root);
}

/// A host that only lists apps, for the `@app:` route.
struct AppsComputer;

#[async_trait::async_trait]
impl crate::computer::ComputerHost for AppsComputer {
    fn status(&self) -> crate::computer::ComputerStatus {
        crate::computer::ComputerStatus {
            supported: true,
            available: true,
            reason: None,
            host: "test-host".into(),
            platform: "macos",
            permissions: crate::computer::platform::Permissions::default(),
            permission_request: None,
        }
    }

    async fn request_permissions(
        &self,
        _which: Option<crate::computer::platform::Permission>,
    ) -> crate::computer::ComputerStatus {
        self.status()
    }

    async fn confirm(
        &self,
        _title: String,
        _message: String,
        _timeout: Duration,
    ) -> Result<Option<bool>, crate::computer::ComputerError> {
        Ok(None)
    }

    async fn observe(
        &self,
        _lease: u64,
        _args: Value,
    ) -> Result<Value, crate::computer::ComputerError> {
        Err(crate::computer::ComputerError::invalid("not in this test"))
    }

    async fn act(
        &self,
        _lease: u64,
        _args: Value,
        _allowed_apps: Vec<String>,
        _confirmed: bool,
    ) -> Result<Value, crate::computer::ComputerError> {
        Err(crate::computer::ComputerError::invalid("not in this test"))
    }

    async fn frame(
        &self,
        _lease: u64,
        _max_width: u32,
        _quality: u8,
    ) -> Result<Vec<u8>, crate::computer::ComputerError> {
        Err(crate::computer::ComputerError::invalid("not in this test"))
    }

    fn session(&self, _summary: Option<&str>) {}

    async fn apps(
        &self,
    ) -> Result<Vec<crate::computer::ListedApp>, crate::computer::ComputerError> {
        Ok(vec![crate::computer::ListedApp {
            id: "com.apple.TextEdit".into(),
            name: "TextEdit".into(),
            running: true,
        }])
    }
}

#[tokio::test]
async fn computer_apps_route_lists_apps_only_while_computer_use_is_on() {
    let root = std::env::temp_dir().join(format!("todex-v2-computer-apps-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let device = enroll(&root.join("data"));
    state
        .agent_desktop
        .set_computer(crate::computer::Computer::with_host(Arc::new(AppsComputer)));
    let app = crate::server::loopback_test_router(state.clone());
    let send = |request: Request<Body>| {
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
            )
        }
    };
    let uri = "/v2/agent-desktop/computer/apps";

    let unsigned = Request::builder().uri(uri).body(Body::empty()).unwrap();
    assert_eq!(send(unsigned).await.0, StatusCode::UNAUTHORIZED);
    // Off by default; agent desktop tools alone are not enough.
    let (status, _) = send(signed_request(&device, "GET", uri, "")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    state
        .agent_desktop
        .update_settings(Some(true), None)
        .await
        .unwrap();
    let (status, _) = send(signed_request(&device, "GET", uri, "")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    state
        .agent_desktop
        .update_settings(None, Some(true))
        .await
        .unwrap();
    let (status, body) = send(signed_request(&device, "GET", uri, "")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({ "apps": [{ "id": "com.apple.TextEdit", "name": "TextEdit", "running": true }] })
    );
    let _ = fs::remove_dir_all(root);
}

async fn wait_for_ws_message<Filter>(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    filter: Filter,
) -> serde_json::Value
where
    Filter: Fn(&serde_json::Value) -> bool,
{
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("websocket message timeout")
            .expect("websocket stream open")
            .expect("websocket frame ok");
        let WsMessage::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("json frame");
        if filter(&message) {
            return message;
        }
    }
}

fn make_temp_workspace(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("todex-{name}-{nonce}"));
    fs::create_dir_all(&root).unwrap();
    // Listings compare canonical paths; macOS's temp dir is a symlink.
    fs::canonicalize(root).unwrap()
}

#[test]
fn history_encryption_declaration_is_read_from_the_query() {
    assert!(declares_history_encryption(Some(
        "enc=x&historyEncryption=1"
    )));
    assert!(declares_history_encryption(Some("historyEncryption=2")));
    assert!(!declares_history_encryption(Some("historyEncryption=0")));
    assert!(!declares_history_encryption(Some("historyEncryption=yes")));
    assert!(!declares_history_encryption(Some("xhistoryEncryption=1")));
    assert!(!declares_history_encryption(None));
    for command in super::history_keys::HISTORY_COMMANDS {
        assert!(is_v2_native_command(command), "{command}");
    }
}

#[tokio::test]
async fn v2_history_key_commands_cover_registration_grants_and_revocation() {
    Box::pin(history_key_commands_scenario()).await;
}

#[tokio::test]
async fn v2_mesh_commands_join_groups_and_follow_their_devices() {
    Box::pin(mesh_commands_scenario()).await;
}

async fn mesh_commands_scenario() {
    use crate::mesh::roster::test_support::{append, device_member, genesis, node_member};
    use crate::mesh::roster::{
        parse_signing_public_key, verify_chain, NodeInfoBody, SignedDoc, NODE_INFO_DOMAIN,
        NODE_INFO_TYPE,
    };

    let root = make_temp_workspace("v2-mesh");
    let (state, _) = Box::pin(keyless_auth_test_state(&root, 0)).await;
    let (outgoing, _events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    let mut announcements = state.events.subscribe();
    macro_rules! run {
        ($type:expr, $payload:expr $(,)?) => {{
            assert!(is_v2_native_command($type));
            history_command(
                &state,
                &outgoing,
                &mut subscriptions,
                &event_scope,
                "dev_caller",
                $type,
                $payload,
            )
            .await
        }};
    }
    let node = run!("mesh.node.get", json!({})).unwrap();
    let node_id = node["nodeId"].as_str().unwrap().to_owned();
    assert!(node["groups"].as_array().unwrap().is_empty());
    assert!(node["nodeInfo"]["body"].is_string());
    let node_key = parse_signing_public_key(node["nodePublicKey"].as_str().unwrap()).unwrap();

    let creator = ed25519_dalek::SigningKey::from_bytes(&[1; 32]);
    let chain = genesis(&creator, 1);
    let creator_member = verify_chain(&chain).unwrap().head().members[0].clone();
    // A chain that does not list this node does not join it.
    assert_eq!(
        run!("mesh.state.push", json!({ "chain": chain }))
            .unwrap_err()
            .code(),
        "NOT_FOUND"
    );
    let other_node = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let base = vec![
        creator_member.clone(),
        node_member(&node_key, &creator_member.id),
        node_member(&other_node.verifying_key(), &creator_member.id),
    ];
    let joined = append(&chain, &creator, base.clone());
    let other_info_body = NodeInfoBody {
        doc_type: NODE_INFO_TYPE.to_owned(),
        v: 1,
        node_id: base[2].id.clone(),
        public_key: base[2].public_key.clone(),
        seq: 5,
        name: "other".to_owned(),
        transport_protocol: "x25519".to_owned(),
        transport_public_key: "AAAA".to_owned(),
        urls: vec!["http://10.0.0.9:7345".to_owned()],
        signed_at: 5,
    };
    let other_info = SignedDoc::sign(
        NODE_INFO_DOMAIN,
        &serde_json::to_vec(&other_info_body).unwrap(),
        &other_node,
    );
    let pushed = run!(
        "mesh.state.push",
        json!({ "chain": joined, "nodeInfos": [other_info] })
    )
    .unwrap();
    assert_eq!(pushed["changed"], true);
    assert_eq!(pushed["version"], 2);
    let group_id = pushed["groupId"].as_str().unwrap().to_owned();
    let mut reasons = Vec::new();
    while let Ok(event) = announcements.try_recv() {
        reasons.push((event.event_type.clone(), event.payload["reason"].clone()));
    }
    assert!(reasons.contains(&(
        crate::server::mesh::UPDATED_EVENT.to_owned(),
        json!("roster.updated")
    )));
    assert!(reasons.contains(&(
        crate::server::mesh::UPDATED_EVENT.to_owned(),
        json!("node-info.updated")
    )));
    assert!(reasons.contains(&(
        super::history_keys::UPDATED_EVENT.to_owned(),
        json!("grant.requested")
    )));

    // The creator authenticates and has a history recipient and a grant.
    assert!(state.device_auth.is_registered(&creator_member.id));
    let snapshot = state.history_keys.recipients().snapshot().unwrap();
    assert!(snapshot.recipients.iter().any(|record| {
        record.device_id.as_deref() == Some(creator_member.id.as_str())
            && record.revoked_at.is_none()
    }));
    assert_eq!(
        snapshot
            .grants
            .iter()
            .filter(|grant| grant.device_id == creator_member.id)
            .count(),
        1
    );
    let listed = run!("mesh.state.get", json!({ "groupId": group_id })).unwrap();
    assert_eq!(listed["nodeId"], node_id.as_str());
    assert_eq!(listed["groups"][0]["chain"].as_array().unwrap().len(), 2);
    assert_eq!(
        listed["groups"][0]["nodeInfos"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        run!("mesh.join.list", json!({})).unwrap()["requests"],
        json!([])
    );

    // A second device joins and is removed again: it loses access and
    // its history recipient.
    let second = ed25519_dalek::SigningKey::from_bytes(&[2; 32]);
    let second_member = device_member(&second, 2, &creator_member.id);
    let with_second = append(
        &joined,
        &creator,
        [base.clone(), vec![second_member.clone()]].concat(),
    );
    run!("mesh.state.push", json!({ "chain": with_second })).unwrap();
    assert!(state.device_auth.is_registered(&second_member.id));
    let without_second = append(&with_second, &creator, base.clone());
    run!("mesh.state.push", json!({ "chain": without_second })).unwrap();
    assert!(!state.device_auth.is_registered(&second_member.id));
    let snapshot = state.history_keys.recipients().snapshot().unwrap();
    assert!(snapshot
        .revoked_devices
        .iter()
        .any(|entry| entry.device_id == second_member.id));
    // An older chain loses to the stored one.
    assert_eq!(
        run!("mesh.state.push", json!({ "chain": joined })).unwrap()["changed"],
        false
    );

    // A chain without this node takes it out of the group.
    let left = append(
        &without_second,
        &creator,
        vec![creator_member.clone(), base[2].clone()],
    );
    run!("mesh.state.push", json!({ "chain": left })).unwrap();
    assert!(!state.device_auth.is_registered(&creator_member.id));
    assert!(run!("mesh.node.get", json!({})).unwrap()["groups"]
        .as_array()
        .unwrap()
        .is_empty());
}

/// One dispatch per call frame: in debug builds every inlined
/// `dispatch_command_inner` future would get its own stack slot.
async fn history_command(
    state: &AppState,
    outgoing: &mpsc::Sender<Outbound>,
    subscriptions: &mut WsSubscriptions,
    event_scope: &Arc<tokio::sync::RwLock<websocket::LegacyEventScope>>,
    device_id: &str,
    command_type: &str,
    payload: Value,
) -> Result<Value, AppError> {
    Box::pin(dispatch_command_inner(
        state,
        outgoing,
        subscriptions,
        event_scope,
        "local",
        device_id,
        &V2Command {
            id: "history".to_owned(),
            command_type: command_type.to_owned(),
            payload,
        },
    ))
    .await
}

async fn history_key_commands_scenario() {
    use crate::history_crypto::{self, ContentStream, WrappedKey};
    use crate::history_keys::test_support::{public_key_text, recipient, seed};
    use crate::history_keys::{decode_id, encode_id};

    let root = make_temp_workspace("v2-history-keys");
    let (state, conversations) = Box::pin(keyless_auth_test_state(&root, 1)).await;
    let data_dir = root.join("data");
    let devices = crate::devices::DeviceRegistry::load(&data_dir).unwrap();
    let pair = |byte: u8| {
        let signing = ed25519_dalek::SigningKey::from_bytes(&[byte; 32]);
        devices
            .register("Device", &signing.verifying_key().to_bytes())
            .unwrap()
            .device_id
    };
    let (a, b) = (pair(1), pair(2));
    let conversation = conversations[0].clone();
    let (outgoing, _events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    macro_rules! run {
        ($device:expr, $type:expr, $payload:expr $(,)?) => {{
            assert!(is_v2_native_command($type));
            history_command(
                &state,
                &outgoing,
                &mut subscriptions,
                &event_scope,
                $device,
                $type,
                $payload,
            )
            .await
        }};
    }
    let code = |result: Result<Value, AppError>| result.unwrap_err().code();

    let initial = run!(&a, "history.encryption.get", Value::Null).unwrap();
    assert_eq!(initial["mode"], "e2e");
    assert_eq!(initial["epoch"], 0);
    assert!(initial.get("myRid").is_none());
    assert_eq!(
        code(run!("dev_ghost", "history.encryption.get", json!({}))),
        "UNAUTHENTICATED"
    );
    // The retired switches are unknown commands now.
    for retired in ["history.encryption.enable", "history.encryption.disable"] {
        assert!(!is_v2_native_command(retired));
        assert!(!super::history_keys::is_history_command(retired));
        let answer = dispatch_command(
            &state,
            &outgoing,
            &mut subscriptions,
            &event_scope,
            "local",
            &a,
            V2Command {
                id: "retired".to_owned(),
                command_type: retired.to_owned(),
                payload: json!({}),
            },
        )
        .await
        .unwrap();
        assert_eq!(answer["type"], "server.error", "{answer}");
    }
    assert_eq!(
        code(run!(&a, "history.encryption.get", json!({ "extra": 1 }))),
        "INVALID_REQUEST"
    );
    assert_eq!(
        code(run!(
            &a,
            "history.recipient.register",
            json!({ "publicKey": "AAAA" })
        )),
        "INVALID_REQUEST"
    );

    let rid_a = run!(
        &a,
        "history.recipient.register",
        json!({ "publicKey": public_key_text(1) }),
    )
    .unwrap()["rid"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        run!(
            &a,
            "history.recipient.register",
            json!({ "publicKey": public_key_text(1) }),
        )
        .unwrap()["rid"],
        rid_a
    );
    let enabled = run!(&a, "history.encryption.get", json!({})).unwrap();
    assert_eq!(enabled["mode"], "e2e");
    assert_eq!(enabled["myRid"], rid_a);
    let rid_recovery = run!(
        &a,
        "history.recovery.set",
        json!({ "publicKey": public_key_text(9) }),
    )
    .unwrap()["rid"]
        .clone();
    assert_eq!(rid_recovery, encode_id(&recipient(9).rid()));

    // The first encrypted write creates a key wrapped for A and recovery.
    let (kid, key) = state
        .history_keys
        .deks()
        .current_key(&conversation)
        .await
        .unwrap();
    let listed = run!(&a, "history.keys.list", json!({})).unwrap();
    assert_eq!(
        listed,
        json!({ "items": [{ "conversationId": conversation, "kid": kid }] })
    );
    assert_eq!(
        code(run!(&a, "history.keys.list", json!({ "limit": 501 }))),
        "INVALID_REQUEST"
    );
    let wraps = run!(
        &a,
        "history.keys.wraps",
        json!({ "conversationId": conversation, "kids": [kid] }),
    )
    .unwrap();
    let mine: WrappedKey = serde_json::from_value(wraps["wraps"][&kid].clone()).unwrap();
    let kid_bytes = decode_id(&kid, "kid").unwrap();
    let unwrapped = history_crypto::unwrap_for_tests(seed(1), &mine, kid_bytes).unwrap();
    let sealed =
        history_crypto::seal(&key, &conversation, ContentStream::EventFull, 1, b"x").unwrap();
    assert_eq!(
        history_crypto::open(
            &unwrapped,
            &conversation,
            ContentStream::EventFull,
            1,
            &sealed
        )
        .unwrap(),
        b"x"
    );

    // B joins and asks for old history; A re-wraps for B.
    let rid_b = run!(
        &b,
        "history.recipient.register",
        json!({ "publicKey": public_key_text(2) }),
    )
    .unwrap()["rid"]
        .as_str()
        .unwrap()
        .to_owned();
    let grant = run!(&b, "history.grant.request", json!({})).unwrap()["grantId"]
        .as_str()
        .unwrap()
        .to_owned();
    let grants = run!(&a, "history.grant.list", json!({})).unwrap();
    assert_eq!(grants["grants"][0]["grantId"], grant);
    assert_eq!(grants["grants"][0]["status"], "pending");
    assert_eq!(grants["grants"][0]["publicKey"], public_key_text(2));
    let for_b = history_crypto::wrap(&unwrapped, &recipient(2)).unwrap();
    let for_other = history_crypto::wrap(&unwrapped, &recipient(3)).unwrap();
    let fulfill = |grant: Option<&str>, rid: &str, wrapped: &WrappedKey, kid: &str| {
        let mut payload = json!({
            "rid": rid,
            "wraps": [{ "conversationId": conversation, "kid": kid, "wrapped": wrapped }],
        });
        if let Some(grant) = grant {
            payload["grantId"] = json!(grant);
        }
        payload
    };
    assert_eq!(
        code(run!(
            &a,
            "history.grant.fulfill",
            fulfill(Some(&grant), &rid_a, &mine, &kid),
        )),
        "UNAUTHORIZED"
    );
    assert_eq!(
        code(run!(
            &a,
            "history.grant.fulfill",
            fulfill(Some(&grant), &rid_b, &for_other, &kid),
        )),
        "INVALID_REQUEST"
    );
    let unknown_kid = encode_id(&[0; 16]);
    assert_eq!(
        code(run!(
            &a,
            "history.grant.fulfill",
            fulfill(Some(&grant), &rid_b, &for_b, &unknown_kid),
        )),
        "NOT_FOUND"
    );
    let too_many = json!({
        "grantId": grant,
        "rid": rid_b,
        "wraps": vec![json!({ "conversationId": conversation, "kid": kid, "wrapped": for_b }); 501],
    });
    assert_eq!(
        code(run!(&a, "history.grant.fulfill", too_many)),
        "INVALID_REQUEST"
    );
    let mut payload = fulfill(Some(&grant), &rid_b, &for_b, &kid);
    payload["complete"] = json!(true);
    assert_eq!(
        run!(&a, "history.grant.fulfill", payload.clone()).unwrap(),
        json!({ "added": 1 })
    );
    // The grant is settled; repeating it is refused.
    assert_eq!(code(run!(&a, "history.grant.fulfill", payload)), "CONFLICT");
    let mine_b = run!(
        &b,
        "history.keys.wraps",
        json!({ "conversationId": conversation, "kids": [kid] }),
    )
    .unwrap();
    let mine_b: WrappedKey = serde_json::from_value(mine_b["wraps"][&kid].clone()).unwrap();
    history_crypto::unwrap_for_tests(seed(2), &mine_b, kid_bytes).unwrap();

    // Without a grant, wraps may only target the caller itself.
    assert_eq!(
        code(run!(
            &b,
            "history.grant.fulfill",
            fulfill(None, &rid_a, &mine, &kid),
        )),
        "UNAUTHORIZED"
    );
    assert_eq!(
        run!(
            &b,
            "history.grant.fulfill",
            fulfill(None, &rid_b, &for_b, &kid)
        )
        .unwrap(),
        json!({ "added": 0 })
    );
    assert_eq!(
        code(run!(
            &a,
            "history.grant.dismiss",
            json!({ "grantId": "grt_missing" })
        )),
        "NOT_FOUND"
    );

    let before = run!(&a, "history.encryption.get", json!({})).unwrap()["epoch"]
        .as_u64()
        .unwrap();
    let revoked = run!(&a, "history.recipient.revoke", json!({ "rid": rid_b })).unwrap();
    assert_eq!(revoked["epoch"], before + 1);
    assert!(revoked["recipients"]
        .as_array()
        .unwrap()
        .iter()
        .any(|record| record["rid"] == rid_b && !record["revokedAt"].is_null()));

    // Revoking A's device revokes its recipient and its access.
    assert!(crate::devices::revoke_device(&data_dir, &a).unwrap());
    assert_eq!(
        code(run!(&a, "history.encryption.get", json!({}))),
        "UNAUTHENTICATED"
    );
    assert!(!state.history_keys.recipients().is_active(&rid_a).unwrap());
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_history_updates_are_pushed_and_revoked_devices_are_blocked() {
    Box::pin(history_updates_scenario()).await;
}

/// Drains the pending `history.encryption.updated` payloads and checks
/// that none carries key material.
fn history_updates(
    events: &mut tokio::sync::broadcast::Receiver<std::sync::Arc<crate::event::PublishedEvent>>,
) -> Vec<Value> {
    let allowed = [
        "epoch",
        "mode",
        "reason",
        "rid",
        "deviceId",
        "grantId",
        "conversationIds",
    ];
    let mut updates = Vec::new();
    while let Ok(event) = events.try_recv() {
        if event.event_type != super::history_keys::UPDATED_EVENT {
            continue;
        }
        let object = event.payload.as_object().unwrap();
        for key in object.keys() {
            assert!(allowed.contains(&key.as_str()), "unexpected field {key}");
        }
        let text = event.payload.to_string();
        for byte in [1, 2, 3, 4, 9] {
            let key = crate::history_keys::test_support::public_key_text(byte);
            assert!(!text.contains(&key[..64]), "public key in {text}");
        }
        updates.push(event.payload.clone());
    }
    updates
}

async fn history_updates_scenario() {
    use crate::history_crypto::{self, WrappedKey};
    use crate::history_keys::decode_id;
    use crate::history_keys::test_support::{public_key_text, recipient, seed};

    let root = make_temp_workspace("v2-history-updates");
    let (state, conversations) = Box::pin(keyless_auth_test_state(&root, 3)).await;
    let data_dir = root.join("data");
    let devices = crate::devices::DeviceRegistry::load(&data_dir).unwrap();
    let pair = |byte: u8| {
        let signing = ed25519_dalek::SigningKey::from_bytes(&[byte; 32]);
        devices
            .register("Device", &signing.verifying_key().to_bytes())
            .unwrap()
            .device_id
    };
    let (a, b, c) = (pair(1), pair(2), pair(3));
    let (outgoing, _outgoing_rx) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    let mut events = state.events.subscribe();
    macro_rules! run {
        ($device:expr, $type:expr, $payload:expr $(,)?) => {{
            assert!(is_v2_native_command($type));
            history_command(
                &state,
                &outgoing,
                &mut subscriptions,
                &event_scope,
                $device,
                $type,
                $payload,
            )
            .await
        }};
    }
    let code = |result: Result<Value, AppError>| result.unwrap_err().code();
    let register = |byte: u8| json!({ "publicKey": public_key_text(byte) });

    // Registration, mode and recovery.
    let rid_a = run!(&a, "history.recipient.register", register(1)).unwrap()["rid"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        history_updates(&mut events),
        vec![json!({
            "epoch": 1, "mode": "e2e", "reason": "recipient.registered",
            "rid": rid_a, "deviceId": a,
        })]
    );
    // Idempotent re-registration writes nothing and publishes nothing.
    run!(&a, "history.recipient.register", register(1)).unwrap();
    assert!(history_updates(&mut events).is_empty());
    let rid_recovery = run!(&a, "history.recovery.set", register(9)).unwrap()["rid"].clone();
    assert_eq!(
        history_updates(&mut events),
        vec![json!({ "epoch": 2, "mode": "e2e", "reason": "recovery.set", "rid": rid_recovery })]
    );

    // Keys that predate B; A re-wraps them for B.
    let mut keys = Vec::new();
    for conversation in &conversations {
        keys.push(
            state
                .history_keys
                .deks()
                .current_key(conversation)
                .await
                .unwrap(),
        );
    }
    let rid_b = run!(&b, "history.recipient.register", register(2)).unwrap()["rid"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        history_updates(&mut events)[0]["reason"],
        "recipient.registered"
    );
    let grant = run!(&b, "history.grant.request", json!({})).unwrap()["grantId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        history_updates(&mut events),
        vec![json!({
            "epoch": 3, "mode": "e2e", "reason": "grant.requested",
            "grantId": grant, "rid": rid_b, "deviceId": b,
        })]
    );
    // The same pending grant again changes nothing.
    run!(&b, "history.grant.request", json!({})).unwrap();
    assert!(history_updates(&mut events).is_empty());

    let rewrap = |index: usize, byte: u8| {
        let (kid, _) = &keys[index];
        let wraps = state.history_keys.keyrings().clone();
        let conversation = conversations[index].clone();
        let kid = kid.clone();
        async move {
            let rid_a = decode_id(&encode_rid(1), "rid").unwrap();
            let mine = wraps
                .wraps_for(&conversation, std::slice::from_ref(&kid), &rid_a)
                .await
                .unwrap();
            let mine: WrappedKey = serde_json::from_value(json!(mine)[&kid].clone()).unwrap();
            let key =
                history_crypto::unwrap_for_tests(seed(1), &mine, decode_id(&kid, "kid").unwrap())
                    .unwrap();
            let wrapped = history_crypto::wrap(&key, &recipient(byte)).unwrap();
            json!({ "conversationId": conversation, "kid": kid, "wrapped": wrapped })
        }
    };
    fn encode_rid(byte: u8) -> String {
        crate::history_keys::encode_id(&crate::history_keys::test_support::recipient(byte).rid())
    }
    let first = rewrap(0, 2).await;
    run!(
        &a,
        "history.grant.fulfill",
        json!({ "grantId": grant, "rid": rid_b, "wraps": [first.clone()] }),
    )
    .unwrap();
    assert_eq!(
        history_updates(&mut events),
        vec![json!({
            "epoch": 3, "mode": "e2e", "reason": "grant.progress",
            "rid": rid_b, "grantId": grant, "conversationIds": [conversations[0]],
        })]
    );
    // A retried batch adds nothing and announces nothing.
    run!(
        &a,
        "history.grant.fulfill",
        json!({ "grantId": grant, "rid": rid_b, "wraps": [first] }),
    )
    .unwrap();
    assert!(history_updates(&mut events).is_empty());
    // The last batch: progress first, then fulfilled.
    let second = rewrap(1, 2).await;
    run!(
        &a,
        "history.grant.fulfill",
        json!({ "grantId": grant, "rid": rid_b, "wraps": [second], "complete": true }),
    )
    .unwrap();
    assert_eq!(
        history_updates(&mut events),
        vec![
            json!({
                "epoch": 3, "mode": "e2e", "reason": "grant.progress",
                "rid": rid_b, "grantId": grant, "conversationIds": [conversations[1]],
            }),
            json!({
                "epoch": 3, "mode": "e2e", "reason": "grant.fulfilled",
                "grantId": grant, "rid": rid_b,
            }),
        ]
    );
    // Recovery-style self-grant: no grantId.
    let third = rewrap(2, 2).await;
    run!(
        &b,
        "history.grant.fulfill",
        json!({ "rid": rid_b, "wraps": [third] })
    )
    .unwrap();
    assert_eq!(
        history_updates(&mut events),
        vec![json!({
            "epoch": 3, "mode": "e2e", "reason": "grant.progress",
            "rid": rid_b, "conversationIds": [conversations[2]],
        })]
    );
    let dismissed = run!(&b, "history.grant.request", json!({})).unwrap()["grantId"].clone();
    history_updates(&mut events);
    run!(&a, "history.grant.dismiss", json!({ "grantId": dismissed })).unwrap();
    assert_eq!(
        history_updates(&mut events),
        vec![
            json!({ "epoch": 3, "mode": "e2e", "reason": "grant.dismissed", "grantId": dismissed })
        ]
    );
    // Dismissing a settled grant changes nothing.
    run!(&a, "history.grant.dismiss", json!({ "grantId": dismissed })).unwrap();
    assert!(history_updates(&mut events).is_empty());

    // A revokes B's recipient: B is blocked.
    let revoked = run!(&a, "history.recipient.revoke", json!({ "rid": rid_b })).unwrap();
    assert_eq!(revoked["myAccess"], "active");
    assert_eq!(revoked["revokedDevices"][0]["deviceId"], b);
    assert!(revoked["revokedDevices"][0].get("revokedBy").is_none());
    assert_eq!(
        history_updates(&mut events),
        vec![json!({
            "epoch": 4, "mode": "e2e", "reason": "recipient.revoked",
            "rid": rid_b, "deviceId": b,
        })]
    );
    let conversation = &conversations[0];
    let kid = &keys[0].0;
    let blocked = [
        ("history.recipient.register", register(4)),
        ("history.grant.request", json!({})),
        ("history.grant.list", json!({})),
        ("history.grant.dismiss", json!({ "grantId": dismissed })),
        (
            "history.grant.fulfill",
            json!({ "rid": rid_b, "wraps": [] }),
        ),
        ("history.keys.list", json!({})),
        (
            "history.keys.wraps",
            json!({ "conversationId": conversation, "kids": [kid] }),
        ),
        (
            "history.keys.wraps",
            json!({ "conversationId": conversation, "kids": [kid], "rid": rid_a }),
        ),
        ("history.recovery.set", register(4)),
        ("history.recipient.revoke", json!({ "rid": rid_a })),
        ("history.device.restore", json!({ "deviceId": b })),
    ];
    for (command, payload) in blocked {
        assert_eq!(
            code(run!(&b, command, payload)),
            "HISTORY_ACCESS_REVOKED",
            "{command}"
        );
    }
    assert!(history_updates(&mut events).is_empty());
    let view = run!(&b, "history.encryption.get", json!({})).unwrap();
    assert_eq!(view["myAccess"], "revoked");
    assert!(view.get("myRid").is_none());
    assert_eq!(view["revokedDevices"][0]["deviceId"], b);
    assert!(view["revokedDevices"][0]["revokedAt"].is_string());
    // New keys exclude B.
    let (new_kid, _) = state
        .history_keys
        .deks()
        .current_key(conversation)
        .await
        .unwrap();
    assert_ne!(&new_kid, kid);
    let for_b = run!(
        &a,
        "history.keys.wraps",
        json!({ "conversationId": conversation, "kids": [new_kid], "rid": rid_b }),
    )
    .unwrap();
    assert_eq!(for_b["wraps"], json!({}));

    // A restores B; B registers a fresh key and new keys include it.
    assert_eq!(
        code(run!(&a, "history.device.restore", json!({ "deviceId": c }))),
        "NOT_FOUND"
    );
    let restored = run!(&a, "history.device.restore", json!({ "deviceId": b })).unwrap();
    assert_eq!(restored["revokedDevices"], json!([]));
    assert_eq!(restored["myAccess"], "active");
    assert_eq!(
        history_updates(&mut events),
        vec![json!({ "epoch": 4, "mode": "e2e", "reason": "device.restored", "deviceId": b })]
    );
    assert_eq!(
        run!(&b, "history.encryption.get", json!({})).unwrap()["myAccess"],
        "unregistered"
    );
    assert_eq!(
        code(run!(&b, "history.recipient.register", register(2))),
        "CONFLICT"
    );
    let fresh = run!(&b, "history.recipient.register", register(4)).unwrap()["rid"]
        .as_str()
        .unwrap()
        .to_owned();
    let (fresh_kid, _) = state
        .history_keys
        .deks()
        .current_key(conversation)
        .await
        .unwrap();
    assert_ne!(fresh_kid, new_kid);
    let mine = run!(
        &b,
        "history.keys.wraps",
        json!({ "conversationId": conversation, "kids": [fresh_kid] }),
    )
    .unwrap();
    assert_eq!(
        mine["wraps"][&fresh_kid]["rid"].as_str(),
        Some(fresh.as_str())
    );
    history_updates(&mut events);

    // The TUI revokes C through devices.json; the daemon pushes it.
    run!(&c, "history.recipient.register", register(3)).unwrap();
    history_updates(&mut events);
    assert!(crate::devices::revoke_device(&data_dir, &c).unwrap());
    super::history_keys::publish_external_changes(&state)
        .await
        .unwrap();
    let updates = history_updates(&mut events);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["reason"], "device.revoked");
    assert_eq!(updates[0]["deviceId"], c);
    assert_eq!(updates[0]["mode"], "e2e");
    // Re-pairing the same identity does not bring access back.
    assert_eq!(pair(3), c);
    assert_eq!(
        code(run!(&c, "history.recipient.register", register(5))),
        "HISTORY_ACCESS_REVOKED"
    );
    let view = run!(&c, "history.encryption.get", json!({})).unwrap();
    assert_eq!(view["myAccess"], "revoked");

    // Blocked devices may still subscribe and replay ciphertext.
    subscriptions.history_encryption = true;
    let subscribed = Box::pin(dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        &c,
        V2Command {
            id: "sub".to_owned(),
            command_type: "conversation.subscribe".to_owned(),
            payload: json!({ "conversationId": conversation }),
        },
    ))
    .await;
    assert!(subscribed.is_none(), "the subscription task answers");
    subscriptions.abort_all();

    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_e2e_history_requires_declared_clients() {
    let root = make_temp_workspace("v2-history-gate");
    let state = Box::pin(auth_test_state(&root)).await;
    let manifest = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::ClaudeCode,
            root.join("workspaces").join("project"),
            None,
            None,
        )
        .await
        .unwrap();
    let (outgoing, _events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::new();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    let subscribe = || V2Command {
        id: "sub".to_owned(),
        command_type: "conversation.subscribe".to_owned(),
        payload: json!({ "conversationId": manifest.id }),
    };
    // Every client must declare it, whatever the conversation holds.
    let refused = dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        "local",
        subscribe(),
    )
    .await
    .unwrap();
    assert_eq!(refused["payload"]["code"], "CLIENT_UPGRADE_REQUIRED");
    assert!(subscriptions.active.lock().await.is_empty());

    subscriptions.history_encryption = true;
    let accepted = dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        "local",
        subscribe(),
    )
    .await;
    assert!(accepted.is_none(), "the subscription task answers");
    subscriptions.abort_all();
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn v2_history_writes_need_a_key_and_legacy_history_is_read_only() {
    let root = make_temp_workspace("v2-history-write-gates");
    // One legacy conversation, plaintext from an older version.
    let (state, ids) = Box::pin(keyless_auth_test_state(&root, 0)).await;
    drop(state);
    let workspace = fs::canonicalize(root.join("workspaces").join("project")).unwrap();
    let legacy_writer = ConversationStore::new(root.join("data")).await.unwrap();
    let legacy = legacy_writer
        .create(ConversationManifest::new(
            ProviderKind::ClaudeCode,
            workspace.clone(),
            Some("old".to_owned()),
            None,
        ))
        .await
        .unwrap();
    drop(legacy_writer);
    assert!(ids.is_empty());
    let state = AppState::new(auth_test_config(&root)).await.unwrap();
    let (outgoing, _events) = mpsc::channel(16);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    macro_rules! send {
        ($type:expr, $payload:expr) => {
            Box::pin(dispatch_command(
                &state,
                &outgoing,
                &mut subscriptions,
                &event_scope,
                "local",
                "local",
                V2Command {
                    id: $type.to_owned(),
                    command_type: $type.to_owned(),
                    payload: $payload,
                },
            ))
            .await
            .unwrap()
        };
    }
    // No recipient: nothing new can be created.
    let refused = send!(
        "conversation.create",
        json!({ "provider": "claude-code", "workspace": workspace })
    );
    assert_eq!(
        refused["payload"]["code"], "HISTORY_KEY_REQUIRED",
        "{refused}"
    );
    // Legacy history refuses prompts even once a key exists.
    state
        .history_keys
        .recipients()
        .set_recovery(&crate::history_keys::test_support::recipient(1))
        .unwrap();
    let refused = send!(
        "conversation.prompt",
        json!({ "conversationId": legacy.id, "text": "hi" })
    );
    assert_eq!(refused["payload"]["code"], "HISTORY_READ_ONLY", "{refused}");
    // A prewarm of legacy history is skipped with a result, not refused.
    let warm = dispatch_mcp_command_response(
        &state,
        "local",
        V2Command {
            id: "warm".to_owned(),
            command_type: "conversation.warm".to_owned(),
            payload: json!({ "conversationId": legacy.id }),
        },
    )
    .await;
    assert_eq!(warm["type"], "server.result", "{warm}");
    assert_eq!(
        warm["payload"],
        json!({ "conversationId": legacy.id, "warmed": false, "reason": "read_only" })
    );
    let listed = state.conversations.list_owned("local").await.unwrap();
    let wire = serde_json::to_value(&listed).unwrap();
    assert_eq!(wire[0]["legacyPlaintext"], true);
    let created = send!(
        "conversation.create",
        json!({ "provider": "claude-code", "workspace": workspace })
    );
    assert_eq!(created["type"], "server.result", "{created}");
    assert!(created["payload"].get("legacyPlaintext").is_none());
    assert!(created["payload"]["historyEncryptedAt"].is_string());
    let _ = fs::remove_dir_all(root);
}

/// The REST page, its summary twin and the socket backfill of an
/// encrypted conversation with sealed and active records — what
/// `tests/fixtures/history-e2e-replay.json` hands to the clients.
async fn e2e_replay_scenario() -> (Value, Vec<Value>) {
    use crate::conversation::e2e_support::{client_keys, client_view, decrypt_title};

    let root = make_temp_workspace("v2-history-e2e-replay");
    let state = Box::pin(auth_test_state(&root)).await;
    let device = enroll(&root.join("data"));
    let registry = state.history_keys.recipients();
    registry
        .register_device(
            &device.device_id,
            &crate::history_keys::test_support::recipient(1),
        )
        .unwrap();
    let app = crate::server::loopback_test_router(state.clone());
    let store = state.conversation_store();
    // Created through the store: no `conversation.created` record, whose
    // workspace path would differ between runs.
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.join("workspaces").join("project"),
            Some("Fixture title".to_owned()),
            None,
        ))
        .await
        .unwrap();
    let id = manifest.id.clone();
    let mut events = vec![
        (
            "message.created",
            json!({"turnId": "t1", "role": "user", "content": "Fixture prompt"}),
        ),
        ("turn.started", json!({"turnId": "t1", "status": "running"})),
    ];
    for index in 0..3 {
        events.push((
            "tool.updated",
            json!({"turnId": "t1", "toolCallId": format!("call_{index}"),
                   "block": {"category": "tool", "id": format!("call_{index}"), "turnId": "t1", "phase": "delta"},
                   "output": format!("fixture line {index}\n").repeat(4)}),
        ));
    }
    events.push((
        "message.completed",
        json!({"turnId": "t1", "role": "assistant",
               "block": {"category": "assistant_final", "id": "answer", "turnId": "t1"},
               "message": {"text": "Fixture answer"}}),
    ));
    events.push((
        "turn.completed",
        json!({"turnId": "t1", "status": "completed"}),
    ));
    for (event_type, payload) in &events {
        store
            .append(&id, *event_type, payload.clone())
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    assert_eq!(store.seal_all_for_tests(&id).await.unwrap(), 1);
    let active = [
        (
            "message.created",
            json!({"turnId": "t2", "role": "user", "content": "Second prompt"}),
        ),
        (
            "tool.updated",
            json!({"turnId": "t2", "toolCallId": "call_x",
            "block": {"category": "tool", "id": "call_x", "turnId": "t2", "phase": "delta"},
            "output": "short output"}),
        ),
        (
            "turn.completed",
            json!({"turnId": "t2", "status": "completed"}),
        ),
    ];
    for (event_type, payload) in &active {
        store
            .append(&id, *event_type, payload.clone())
            .await
            .unwrap();
    }
    let expected: Vec<Value> = events
        .iter()
        .chain(active.iter())
        .map(|(_, payload)| payload.clone())
        .collect();

    let get = |uri: String| {
        let app = app.clone();
        let device = &device;
        async move {
            let response = app
                .oneshot(signed_request(device, "GET", &uri, ""))
                .await
                .unwrap();
            let status = response.status();
            let body: Value = serde_json::from_slice(
                &to_bytes(response.into_body(), 64 * 1024 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap();
            (status, body)
        }
    };
    // Undeclared clients get nothing.
    let (status, body) = get(format!("/v2/conversations/{id}/events")).await;
    assert_eq!(status, StatusCode::UPGRADE_REQUIRED);
    assert_eq!(body["code"], "CLIENT_UPGRADE_REQUIRED");
    let (status, listed) = get(format!("/v2/conversations/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(listed.get("title").is_none());
    let keys = client_keys(&state.history_keys, &id, 1).await;
    assert_eq!(
        decrypt_title(&keys, &id, &listed["titleEnc"]),
        "Fixture title"
    );

    let mut pages = serde_json::Map::new();
    for detail in ["full", "summary"] {
        let (status, page) = get(format!(
            "/v2/conversations/{id}/events?historyEncryption=1&limit=1000&detail={detail}"
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        let summary = detail == "summary";
        let events: Vec<ConversationEvent> =
            serde_json::from_value(page["events"].clone()).unwrap();
        let frames = page["frames"].as_object().cloned().unwrap_or_default();
        assert!(!frames.is_empty(), "sealed records travel as frames");
        for frame in frames.values() {
            assert_eq!(frame["stream"], if summary { 3 } else { 4 });
            assert_eq!(frame["c"], id.as_str());
        }
        for event in &events {
            let encrypted = &event.payload["$enc"];
            assert_eq!(encrypted["v"], 1);
            assert!(encrypted["kid"].is_string());
            assert_eq!(encrypted["n"], event.sequence);
            // One ciphertext per detail, never both.
            assert!(!(encrypted.get("s").is_some() && encrypted.get("f").is_some()));
            if !summary {
                assert!(encrypted.get("s").is_none());
            }
        }
        let view = client_view(&keys, &events, &frames, summary);
        for (event, original) in view.iter().zip(&expected) {
            let mut original =
                ConversationEvent::new(&id, event.sequence, &event.event_type, original.clone());
            if summary {
                crate::conversation::summarize_event(&mut original);
            }
            if event.event_type != "journal.compacted" {
                assert_eq!(
                    event.payload, original.payload,
                    "{detail} {}",
                    event.sequence
                );
            }
        }
        pages.insert(detail.to_owned(), page);
    }

    // Socket backfill: every message carries the frames it refers to.
    let (outgoing, mut received) = mpsc::channel(256);
    let mut subscriptions = WsSubscriptions::declared();
    subscriptions.history_encryption = true;
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    assert!(dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        &device.device_id,
        V2Command {
            id: "sub".to_owned(),
            command_type: "conversation.subscribe".to_owned(),
            payload: json!({ "conversationId": id, "afterSequence": 0, "detail": "summary" }),
        },
    )
    .await
    .is_none());
    let mut messages = Vec::new();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap()
            .into_value();
        if message["type"] == "server.result" {
            break;
        }
        assert_eq!(message["type"], "conversation.event");
        let event: ConversationEvent = serde_json::from_value(message["payload"].clone()).unwrap();
        let frames = message["frames"].as_object().cloned().unwrap_or_default();
        if let Some(reference) = event.payload["$enc"].get("fr") {
            assert_eq!(frames.len(), 1);
            assert!(frames.contains_key(reference["s"].as_str().unwrap()));
        } else {
            assert!(frames.is_empty());
        }
        let view = client_view(&keys, std::slice::from_ref(&event), &frames, true);
        let mut original = ConversationEvent::new(
            &id,
            event.sequence,
            &event.event_type,
            expected[event.sequence as usize - 1].clone(),
        );
        crate::conversation::summarize_event(&mut original);
        assert_eq!(view[0].payload, original.payload);
        messages.push(message);
    }
    assert_eq!(messages.len(), expected.len());
    subscriptions.abort_all();

    let keyring = state
        .history_keys
        .keyrings()
        .keys(&id)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| (entry.kid, json!(entry.wraps)))
        .collect::<serde_json::Map<_, _>>();
    let fixture = json!({
        "description": "History e2e replay fixture (docs/history-encryption.md §5.3): REST pages in full and summary detail and the socket backfill of one conversation with a sealed segment (frame-level `fr`) and active records (event-level `s`/`f`). Unwrap `keyring` with the X-Wing seed for `seed`, decrypt, and compare with `expected` (summary: summarize_event of the same payloads, see `expectedSummary`).",
        "seed": crate::history_keys::test_support::seed(1)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>(),
        "rid": crate::history_keys::encode_id(&crate::history_keys::test_support::recipient(1).rid()),
        "conversationId": id,
        "manifest": { "titleEnc": listed["titleEnc"].clone(), "expectedTitle": "Fixture title" },
        "keyring": keyring,
        "pages": pages,
        "socketBackfillSummary": messages,
        "expected": expected,
        "expectedSummary": expected
            .iter()
            .enumerate()
            .map(|(index, payload)| {
                let mut event = ConversationEvent::new(&id, index as u64 + 1, "", payload.clone());
                event.event_type = events
                    .iter()
                    .chain(active.iter())
                    .nth(index)
                    .map(|(event_type, _)| (*event_type).to_owned())
                    .unwrap();
                crate::conversation::summarize_event(&mut event);
                event.payload
            })
            .collect::<Vec<_>>(),
    });
    let _ = fs::remove_dir_all(root);
    (fixture, expected)
}

#[tokio::test]
async fn v2_e2e_history_pages_backfill_and_shared_fixture() {
    use crate::conversation::e2e_support::client_view;

    let (fixture, expected) = Box::pin(e2e_replay_scenario()).await;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/history-e2e-replay.json");
    if std::env::var_os("TODEX_WRITE_FIXTURES").is_some() {
        fs::write(
            &path,
            serde_json::to_string_pretty(&fixture).unwrap() + "\n",
        )
        .unwrap();
    }
    // The committed fixture still decrypts to its expected payloads.
    let committed: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/history-e2e-replay.json"
    ))
    .unwrap();
    assert_eq!(committed["expected"], json!(expected));
    let seed: [u8; 32] = (0..32)
        .map(|index| {
            u8::from_str_radix(
                &committed["seed"].as_str().unwrap()[index * 2..index * 2 + 2],
                16,
            )
            .unwrap()
        })
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let keys: std::collections::HashMap<String, crate::history_crypto::SegmentKey> = committed
        ["keyring"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(kid, wraps)| {
            let wraps: Vec<crate::history_crypto::WrappedKey> =
                serde_json::from_value(wraps.clone()).unwrap();
            let key = crate::history_crypto::unwrap_for_tests(
                seed,
                &wraps[0],
                crate::history_keys::decode_id(kid, "kid").unwrap(),
            )
            .unwrap();
            (kid.clone(), key)
        })
        .collect();
    for (detail, wanted) in [("full", "expected"), ("summary", "expectedSummary")] {
        let page = &committed["pages"][detail];
        let events: Vec<ConversationEvent> =
            serde_json::from_value(page["events"].clone()).unwrap();
        let frames = page["frames"].as_object().cloned().unwrap();
        let view = client_view(&keys, &events, &frames, detail == "summary");
        let payloads: Vec<Value> = view.into_iter().map(|event| event.payload).collect();
        assert_eq!(json!(payloads), committed[wanted], "{detail}");
    }
}

#[test]
fn live_event_text_is_encoded_once_and_keeps_only_the_full_ciphertext() {
    let hub = crate::conversation::ConversationEventHub::default();
    let mut first = hub.subscribe("conversation-1");
    let mut second = hub.subscribe("conversation-1");
    hub.publish(ConversationEvent::new(
        "conversation-1",
        1,
        "agent.message.completed",
        json!({ "$enc": { "f": "full-ciphertext", "s": "summary-ciphertext" } }),
    ));
    let first = live_event_text(&first.try_recv().unwrap()).unwrap();
    let second = live_event_text(&second.try_recv().unwrap()).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    let message: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(message["type"], "conversation.event");
    assert_eq!(message["delivery"], "live");
    assert_eq!(message["payload"]["sequence"], 1);
    assert_eq!(
        message["payload"]["payload"]["$enc"],
        json!({ "f": "full-ciphertext" })
    );
    assert!(message.get("frames").is_none());
}

#[test]
fn encoded_frames_matches_event_frames_and_caches_per_page() {
    let mut frames = serde_json::Map::new();
    frames.insert(
        "frame-z".to_owned(),
        json!({ "kid": "k1", "stream": 4, "counter": 1, "c": "c1", "ct": "Z".repeat(64) }),
    );
    frames.insert(
        "frame-a".to_owned(),
        json!({ "kid": "k1", "stream": 3, "counter": 1, "c": "c1", "ct": "A".repeat(48) }),
    );
    frames.insert(
        "frame-unused".to_owned(),
        json!({ "kid": "k1", "stream": 4, "counter": 9, "c": "c1", "ct": "U".repeat(32) }),
    );

    let events = [
        // Single frame reference (`s` only).
        ConversationEvent::new(
            "c1",
            1,
            "message.created",
            json!({ "$enc": { "fr": { "s": "frame-a" } } }),
        ),
        // Two frames referenced in reverse lexicographic order (`s` > `f`) to verify key ordering.
        ConversationEvent::new(
            "c1",
            2,
            "message.created",
            json!({ "$enc": { "fr": { "s": "frame-z", "f": "frame-a" } } }),
        ),
        // Same frame referenced by both `s` and `f` (must deduplicate).
        ConversationEvent::new(
            "c1",
            3,
            "message.created",
            json!({ "$enc": { "fr": { "s": "frame-a", "f": "frame-a" } } }),
        ),
        // Missing frame ID and no `$enc.fr`.
        ConversationEvent::new(
            "c1",
            4,
            "message.created",
            json!({ "$enc": { "fr": { "s": "missing" } } }),
        ),
        ConversationEvent::new("c1", 5, "fixture", json!({ "text": "plain" })),
    ];

    let mut encoded = EncodedFrames::new(&frames);
    for event in &events {
        let prepared = encoded.prepare(event).unwrap();
        let expected_map = crate::conversation::event_frames(event, &frames);
        let expected_raw = if expected_map.is_empty() {
            None
        } else {
            Some(serde_json::value::to_raw_value(&expected_map).unwrap())
        };
        let expected_bytes = expected_raw.as_ref().map_or(0, |raw| raw.get().len());
        // Pre-encode budget size must match exact serialized `"frames"` object bytes.
        assert_eq!(prepared.frame_bytes(), expected_bytes);

        let actual = encoded.encode_prepared("replay", event, prepared).unwrap();
        let expected_text = serde_json::to_string(&ConversationEventMessage {
            message_type: "conversation.event",
            delivery: "replay",
            payload: event,
            frames: expected_raw.as_deref(),
        })
        .unwrap();
        let actual_value: Value = serde_json::from_str(&actual.text).unwrap();
        let expected_value: Value = serde_json::from_str(&expected_text).unwrap();
        assert_eq!(actual_value, expected_value);
        assert_eq!(actual.text.len(), expected_text.len());
        assert_eq!(actual.frame_bytes, expected_bytes);
    }

    // Only the two referenced frames were serialized; `frame-unused` was never touched.
    assert_eq!(encoded.cached_count(), 2);

    // Pre-encode budget stop: checking `prepared.frame_bytes()` lets backfill
    // break before calling `encode_prepared`, keeping the first-event guarantee.
    let mut big_frames = serde_json::Map::new();
    big_frames.insert(
        "big-frame".to_owned(),
        json!({ "ct": "B".repeat(MAX_WS_BACKFILL_FRAME_BYTES / 2 + 1024) }),
    );
    let mut encoded_big = EncodedFrames::new(&big_frames);
    let e1 = ConversationEvent::new(
        "c1",
        10,
        "message.created",
        json!({ "$enc": { "fr": { "f": "big-frame" } } }),
    );
    let e2 = ConversationEvent::new(
        "c1",
        11,
        "message.created",
        json!({ "$enc": { "fr": { "f": "big-frame" } } }),
    );
    let mut frame_bytes = 0usize;
    let p1 = encoded_big.prepare(&e1).unwrap();
    let c1 = p1.frame_bytes();
    assert!(!(c1 > 0 && frame_bytes > 0 && frame_bytes + c1 > MAX_WS_BACKFILL_FRAME_BYTES));
    frame_bytes += c1;
    let _ = encoded_big.encode_prepared("replay", &e1, p1).unwrap();
    let p2 = encoded_big.prepare(&e2).unwrap();
    let c2 = p2.frame_bytes();
    assert!(c2 > 0 && frame_bytes > 0 && frame_bytes + c2 > MAX_WS_BACKFILL_FRAME_BYTES);
    assert_eq!(encoded_big.cached_count(), 1);
}

#[tokio::test]
async fn v2_backfill_caps_repeated_sealed_frame_amplification_and_catches_up_via_http() {
    use crate::conversation::e2e_support::{client_keys, client_view};

    let root = make_temp_workspace("v2-sync01-repeated-frame-cap");
    let state = Box::pin(auth_test_state(&root)).await;
    let device = enroll(&root.join("data"));
    state
        .history_keys
        .recipients()
        .register_device(
            &device.device_id,
            &crate::history_keys::test_support::recipient(1),
        )
        .unwrap();
    let app = crate::server::loopback_test_router(state.clone());
    let store = state.conversation_store();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.join("workspaces").join("project"),
            Some("Big frame test".to_owned()),
            None,
        ))
        .await
        .unwrap();
    let id = manifest.id.clone();

    // Write 20 events with incompressible pseudo-random base64url payloads
    // (~4.2 KiB each) so they stay under the test 128 KiB rotation threshold
    // and pack into ONE large sealed frame (> 75 KiB wire size) shared across
    // all 20 events.
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut expected_payloads = Vec::new();
    let mut rng_state: u64 = 0x9e37_79b9_7f4a_7c15;
    for index in 0..20u64 {
        let mut blob = String::with_capacity(4200);
        for _ in 0..4200 {
            rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let byte = ALPHABET[((rng_state >> 58) as usize) & 63];
            blob.push(byte as char);
        }
        let payload = json!({
            "turnId": "t1",
            "role": "user",
            "content": format!("event-{index}"),
            "blob": blob,
        });
        store
            .append(&id, "message.created", payload.clone())
            .await
            .unwrap();
        expected_payloads.push(payload);
    }
    store.seal_active_for_tests(&id).await.unwrap();
    assert_eq!(store.seal_all_for_tests(&id).await.unwrap(), 1);

    // Inspect unique frame size via a single HTTP replay page.
    let full_http_resp = app
        .clone()
        .oneshot(signed_request(
            &device,
            "GET",
            &format!("/v2/conversations/{id}/events?afterSequence=0&limit=100&historyEncryption=1"),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(full_http_resp.status(), StatusCode::OK);
    let full_http_body: Value = serde_json::from_slice(
        &to_bytes(full_http_resp.into_body(), 64 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let http_frames = full_http_body["frames"].as_object().unwrap();
    assert_eq!(
        http_frames.len(),
        1,
        "all 20 events should share a single large sealed frame"
    );
    let unique_frame_bytes = serde_json::to_string(http_frames).unwrap().len();
    assert!(
        unique_frame_bytes > 75 * 1024,
        "expected large sealed frame (>75 KiB), got {unique_frame_bytes}"
    );

    // Subscribe over WS backfill from sequence 0 (full detail).
    let (outgoing, mut received) = mpsc::channel(256);
    let mut subscriptions = WsSubscriptions::declared();
    let event_scope = Arc::new(tokio::sync::RwLock::new(
        websocket::LegacyEventScope::default(),
    ));
    assert!(dispatch_command(
        &state,
        &outgoing,
        &mut subscriptions,
        &event_scope,
        "local",
        &device.device_id,
        V2Command {
            id: "sub-big".to_owned(),
            command_type: "conversation.subscribe".to_owned(),
            payload: json!({ "conversationId": id, "afterSequence": 0, "detail": "full" }),
        },
    )
    .await
    .is_none());

    let keys = client_keys(&state.history_keys, &id, 1).await;
    let mut ws_events = Vec::new();
    let mut ws_total_bytes = 0usize;
    let ack: Value = loop {
        let outbound = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap();
        let raw_len = match &outbound {
            Outbound::Text(text) => text.len(),
            Outbound::Json(value) => value.to_string().len(),
        };
        let message = outbound.into_value();
        if message["type"] == "server.result" {
            break message;
        }
        assert_eq!(message["type"], "conversation.event");
        ws_total_bytes += raw_len;
        let event: ConversationEvent = serde_json::from_value(message["payload"].clone()).unwrap();
        let frames = message["frames"].as_object().cloned().unwrap_or_default();
        // Every emitted WS event must remain strictly self-contained (no RISK-01).
        assert_eq!(frames.len(), 1);
        let decrypted = client_view(&keys, std::slice::from_ref(&event), &frames, false);
        assert_eq!(
            decrypted[0].payload,
            expected_payloads[event.sequence as usize - 1]
        );
        ws_events.push(decrypted.into_iter().next().unwrap());
    };
    subscriptions.abort_all();

    // Early cutoff: WS stopped with `hasMore: true` well before sending 20 copies
    // of the large frame.
    assert_eq!(ack["payload"]["hasMore"], true);
    let next_sequence = ack["payload"]["nextSequence"].as_u64().unwrap();
    let last_sequence = ack["payload"]["lastSequence"].as_u64().unwrap();
    assert_eq!(last_sequence, 20);
    assert!(next_sequence >= 1 && next_sequence < last_sequence);
    assert_eq!(ws_events.len() as u64, next_sequence);
    // Network amplification stays tightly bounded vs sending 20x the frame.
    let unthrottled_bytes = 20 * unique_frame_bytes;
    assert!(
        ws_total_bytes < unthrottled_bytes / 4,
        "WS backfill sent {ws_total_bytes} bytes vs unthrottled {unthrottled_bytes} (unique frame {unique_frame_bytes})"
    );

    // HTTP catchup from `nextSequence` delivers the remaining events with a
    // single frame copy and 100% decrypted parity.
    let mut combined = ws_events;
    let mut cursor = next_sequence;
    loop {
        let resp = app
            .clone()
            .oneshot(signed_request(
                &device,
                "GET",
                &format!(
                    "/v2/conversations/{id}/events?afterSequence={cursor}&limit=100&historyEncryption=1"
                ),
                "",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 64 * 1024 * 1024).await.unwrap())
                .unwrap();
        let page_events: Vec<ConversationEvent> =
            serde_json::from_value(body["events"].clone()).unwrap();
        let page_frames = body["frames"].as_object().cloned().unwrap_or_default();
        assert_eq!(page_frames.len(), 1);
        let decrypted = client_view(&keys, &page_events, &page_frames, false);
        combined.extend(decrypted);
        cursor = body["nextSequence"].as_u64().unwrap();
        if !body["hasMore"].as_bool().unwrap() {
            break;
        }
    }
    assert_eq!(combined.len(), expected_payloads.len());
    for (idx, event) in combined.iter().enumerate() {
        assert_eq!(event.sequence, (idx + 1) as u64);
        assert_eq!(event.payload, expected_payloads[idx]);
    }

    let _ = fs::remove_dir_all(root);
}

#[test]
fn conversation_event_message_counts_the_frames_it_carries() {
    let event = ConversationEvent::new(
        "conversation-1",
        3,
        "agent.message.completed",
        json!({ "$enc": { "fr": { "s": "frame-s" } } }),
    );
    let mut frames = serde_json::Map::new();
    frames.insert("frame-s".to_owned(), json!({ "ct": "x".repeat(100) }));
    frames.insert("unrelated".to_owned(), json!({ "ct": "y" }));
    let message = conversation_event_message("replay", &event, &frames).unwrap();
    let value: Value = serde_json::from_str(&message.text).unwrap();
    assert_eq!(value["delivery"], "replay");
    assert_eq!(value["payload"]["sequence"], 3);
    assert_eq!(value["frames"].as_object().unwrap().len(), 1);
    assert_eq!(message.frame_bytes, value["frames"].to_string().len());
    let plain = ConversationEvent::new("conversation-1", 4, "fixture", json!({}));
    let message = conversation_event_message("replay", &plain, &frames).unwrap();
    assert_eq!(message.frame_bytes, 0);
    assert!(!message.text.contains("\"frames\""));
}

/// Opt-in fan-out measurement: 100 subscribers × 1000 events, each turned
/// into the text a `/v2/ws` connection seals, once through the replaced
/// per-connection path (clone, `json!`, serialize) and once through the
/// shared encoding. Run with
/// `cargo test --release --bin todex-agentd -- --ignored measure_fan_out --nocapture`.
#[test]
#[ignore]
fn measure_fan_out() {
    const SUBSCRIBERS: usize = 100;
    const EVENTS: u64 = 1000;
    let text = "lorem ipsum dolor sit amet ".repeat(40);
    let report = |label: &str, elapsed: Duration, encodings: usize, bytes: usize| {
        println!(
            "{label}: {SUBSCRIBERS} subscribers x {EVENTS} events in {elapsed:?} ({:.2} us/delivery), {encodings} serializations, {bytes} wire bytes",
            elapsed.as_secs_f64() * 1e6 / (SUBSCRIBERS as f64 * EVENTS as f64)
        );
    };
    let conversation_event = |sequence: u64| {
        ConversationEvent::new(
            "conversation-1",
            sequence,
            "agent.message.delta",
            json!({
                "itemId": "item-1",
                "turnId": "turn-1",
                "delta": text,
                "metadata": { "source": "provider", "index": sequence, "tags": ["a", "b"] },
            }),
        )
    };
    for shared in [false, true] {
        let hub = crate::conversation::ConversationEventHub::default();
        let mut receivers: Vec<_> = (0..SUBSCRIBERS)
            .map(|_| hub.subscribe("conversation-1"))
            .collect();
        let started = std::time::Instant::now();
        let (mut encodings, mut bytes) = (0, 0);
        for sequence in 1..=EVENTS {
            hub.publish(conversation_event(sequence));
            let mut first: Option<Arc<str>> = None;
            for receiver in &mut receivers {
                let event = receiver.try_recv().expect("event delivered");
                let wire: Arc<str> = if shared {
                    live_event_text(&event).unwrap()
                } else {
                    let mut event = ConversationEvent::clone(&event);
                    crate::conversation::present_event(&mut event, false);
                    json!({ "type": "conversation.event", "delivery": "live", "payload": event })
                        .to_string()
                        .into()
                };
                if !first
                    .as_ref()
                    .is_some_and(|first| Arc::ptr_eq(first, &wire))
                {
                    encodings += 1;
                }
                first.get_or_insert(wire.clone());
                bytes += wire.len();
            }
        }
        let label = if shared {
            "conversation shared"
        } else {
            "conversation per-connection"
        };
        report(label, started.elapsed(), encodings, bytes);
    }
    for shared in [false, true] {
        let bus = crate::event::EventBus::new(4096);
        let mut receivers: Vec<_> = (0..SUBSCRIBERS).map(|_| bus.subscribe()).collect();
        let mut scope = websocket::LegacyEventScope::default();
        scope.insert_terminal_for_test("term_1");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let (mut encodings, mut bytes) = (0, 0);
        for _ in 1..=EVENTS {
            let record = crate::event::EventRecord::new(
                "terminal.output",
                None,
                None,
                Some("term_1".to_owned()),
                json!({ "terminalId": "term_1", "stream": "stdout", "data": text, "pty": true }),
            );
            runtime.block_on(bus.publish(record));
            let mut first: Option<Arc<str>> = None;
            for receiver in &mut receivers {
                let event = receiver.try_recv().expect("event delivered");
                let wire: Arc<str> = if shared {
                    assert!(websocket::legacy_event_is_visible(&event, &scope));
                    websocket::legacy_wire_text(&event).unwrap()
                } else {
                    // The replaced path: a record copy per connection,
                    // a recursive scope scan, `Value`, then text.
                    let copy =
                        crate::event::PublishedEvent::new(crate::event::EventRecord::clone(&event));
                    assert!(websocket::legacy_event_is_visible(&copy, &scope));
                    serde_json::to_value(super::super::protocol::ServerEvent::from(
                        crate::event::EventRecord::clone(&copy),
                    ))
                    .unwrap()
                    .to_string()
                    .into()
                };
                if !first
                    .as_ref()
                    .is_some_and(|first| Arc::ptr_eq(first, &wire))
                {
                    encodings += 1;
                }
                first.get_or_insert(wire.clone());
                bytes += wire.len();
            }
        }
        let label = if shared {
            "event bus shared"
        } else {
            "event bus per-connection"
        };
        report(label, started.elapsed(), encodings, bytes);
    }
}

#[tokio::test]
async fn api_keys_are_managed_by_signed_devices_and_revocation_applies_at_once() {
    let root = std::env::temp_dir().join(format!("todex-v2-api-keys-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let app = crate::server::loopback_test_router(state.clone());
    let device = enroll(&root.join("data"));
    let call = |request: Request<Body>| {
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };

    for (method, uri) in [
        ("GET", "/v2/api-keys"),
        ("POST", "/v2/api-keys"),
        ("GET", "/v2/api-keys/listener"),
        ("DELETE", "/v2/api-keys/0123456789abcdef"),
    ] {
        let (status, _) = call(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    let body =
        json!({"name": "CI", "approval": "reject", "scopes": {"agents": ["codex"]}}).to_string();
    let (status, created) = call(signed_request(&device, "POST", "/v2/api-keys", &body)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let key = created["key"].as_str().unwrap().to_owned();
    assert!(key.starts_with(&format!("tdx_{id}_")));
    assert_eq!(created["approval"], "reject");
    assert!(state.api_keys.authenticate(&key).is_ok());

    // Listing never repeats the key or its hashes.
    let (status, listed) = call(signed_request(&device, "GET", "/v2/api-keys", "")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["keys"][0]["id"], id);
    assert!(!listed.to_string().contains(&key[key.len() - 20..]));
    assert!(listed["keys"][0].get("secretHash").is_none());

    let uri = format!("/v2/api-keys/{id}");
    let (status, updated) = call(signed_request(
        &device,
        "PATCH",
        &uri,
        &json!({"name": "CI 2", "approval": "auto-approve"}).to_string(),
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "CI 2");
    assert_eq!(updated["approval"], "auto-approve");

    let (status, listener) =
        call(signed_request(&device, "GET", "/v2/api-keys/listener", "")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listener["enabled"], false);
    assert_eq!(listener["port"], crate::config::DEFAULT_API_PORT);

    let (status, revoked) = call(signed_request(&device, "DELETE", &uri, "")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(revoked["revoked"], true);
    assert!(state.api_keys.authenticate(&key).is_err());
    let (status, _) = call(signed_request(
        &device,
        "DELETE",
        "/v2/api-keys/0123456789abcdef",
        "",
    ))
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn agent_presets_are_read_by_devices_and_changed_by_signed_ones() {
    let root = std::env::temp_dir().join(format!("todex-v2-agent-presets-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let app = crate::server::loopback_test_router(state.clone());
    let device = enroll(&root.join("data"));
    let call = |request: Request<Body>| {
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    for (method, uri) in [
        ("GET", "/v2/agent-presets"),
        ("POST", "/v2/agent-presets"),
        ("PUT", "/v2/agent-presets/x"),
        ("DELETE", "/v2/agent-presets/x"),
    ] {
        let (status, _) = call(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    let (status, list) = call(signed_request(&device, "GET", "/v2/agent-presets", "")).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list, json!({ "presets": [] }));

    let body = json!({
        "name": "Designer",
        "description": "UI reviews",
        "systemPrompt": "You are a product designer.",
        "agent": "codex",
        "model": "gpt-6",
        "reasoningEffort": null,
    });
    let (status, created) = call(signed_request(
        &device,
        "POST",
        "/v2/agent-presets",
        &body.to_string(),
    ))
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["agent"], "codex");
    assert_eq!(created["revision"], 1);
    // Present even when unset, so clients know the daemon stores it.
    assert_eq!(created["avatar"], Value::Null);
    let id = created["id"].as_str().unwrap().to_owned();

    for bad in [
        json!({ "name": "designer", "systemPrompt": "x" }),
        json!({ "name": "A", "systemPrompt": "x", "model": "m" }),
        json!({ "name": "A", "systemPrompt": "x", "extra": true }),
    ] {
        let (status, error) = call(signed_request(
            &device,
            "POST",
            "/v2/agent-presets",
            &bad.to_string(),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {error}");
    }

    let uri = format!("/v2/agent-presets/{id}");
    let mut update = body.clone();
    update["revision"] = json!(1);
    update["model"] = Value::Null;
    update["agent"] = Value::Null;
    update["avatar"] = json!({ "hue": 215, "eyes": "happy" });
    let (status, updated) = call(signed_request(&device, "PUT", &uri, &update.to_string())).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["revision"], 2);
    assert_eq!(updated["agent"], Value::Null);
    assert_eq!(updated["avatar"]["eyes"], "happy");
    let (status, _) = call(signed_request(&device, "PUT", &uri, &update.to_string())).await;
    assert_eq!(status, StatusCode::CONFLICT, "stale revision");

    let (status, _) = call(signed_request(&device, "DELETE", &uri, "")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(signed_request(&device, "DELETE", &uri, "")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn transcription_settings_hide_keys_and_need_a_signed_device() {
    let root = std::env::temp_dir().join(format!("todex-v2-transcription-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let app = crate::server::loopback_test_router(state.clone());
    let device = enroll(&root.join("data"));
    let call = |request: Request<Body>| {
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    let settings = "/v2/transcription/settings";
    for (method, uri) in [
        ("GET", settings),
        ("PUT", settings),
        ("POST", "/v2/transcriptions"),
    ] {
        let (status, _) = call(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
    let (status, initial) = call(signed_request(&device, "GET", settings, "")).await;
    assert_eq!(status, StatusCode::OK, "{initial}");
    assert_eq!(initial["ready"], false);
    assert_eq!(initial["provider"], Value::Null);
    let (status, error) = call(signed_request(&device, "POST", "/v2/transcriptions", "x")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");

    let body = json!({ "provider": "deepseek", "deepseek": { "apiKey": "sk-private" } });
    let (status, saved) = call(signed_request(&device, "PUT", settings, &body.to_string())).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["ready"], true);
    assert_eq!(saved["maxDurationMs"], 120_000);
    assert_eq!(saved["deepseek"]["apiKey"], "__TODEX_MASKED__");
    let (status, _) = call(signed_request(
        &device,
        "PUT",
        settings,
        &json!({ "extra": 1 }).to_string(),
    ))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Not a WAV file: refused before anything is sent.
    let (status, _) = call(signed_request(&device, "POST", "/v2/transcriptions", "x")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn agent_calling_settings_are_read_by_devices_and_changed_by_signed_ones() {
    let root = std::env::temp_dir().join(format!("todex-v2-agent-calling-{}", Uuid::new_v4()));
    let state = auth_test_state(&root).await;
    let app = crate::server::loopback_test_router(state.clone());
    let device = enroll(&root.join("data"));
    let call = |request: Request<Body>| {
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };

    for (method, uri) in [
        ("GET", "/v2/agent-calling"),
        ("PUT", "/v2/agent-calling"),
        ("PUT", "/v2/agent-calling/api-listener"),
    ] {
        let (status, _) = call(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    // Without a settings file: everything allowed, MCP off.
    let (status, settings) = call(signed_request(&device, "GET", "/v2/agent-calling", "")).await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    assert_eq!(
        settings,
        json!({
            "scope": { "agents": null, "models": {} },
            "mcp": {
                "enabled": false,
                "approval": "ask",
                "childPermission": "full-access",
                "injected": false
            },
            "apiListener": {
                "enabled": false,
                "host": "127.0.0.1",
                "port": crate::config::DEFAULT_API_PORT,
                "listening": false,
                "baseUrl": null,
                "pendingRestart": false,
            },
            "limits": { "maxConcurrentCalls": 4, "maxWaitSecs": 1200, "defaultWaitSecs": 300 },
        })
    );

    for body in [
        json!({ "scope": { "models": { "codex": [] } } }),
        json!({ "scope": { "agents": ["no-such-agent"] } }),
        json!({ "mcp": { "approval": "maybe" } }),
        json!({ "other": true }),
    ] {
        let (status, error) = call(signed_request(
            &device,
            "PUT",
            "/v2/agent-calling",
            &body.to_string(),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {error}");
        assert_eq!(error["code"], "INVALID_REQUEST");
    }
    let body = json!({
        "scope": { "agents": ["claude-code"], "models": { "claude-code": ["opus"] } },
        "mcp": { "enabled": true, "approval": "auto-approve" },
    })
    .to_string();
    let (status, saved) = call(signed_request(&device, "PUT", "/v2/agent-calling", &body)).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["scope"]["agents"], json!(["claude-code"]));
    assert_eq!(saved["scope"]["models"]["claude-code"], json!(["opus"]));
    assert_eq!(
        saved["mcp"],
        json!({
            "enabled": true,
            "approval": "auto-approve",
            "childPermission": "full-access",
            "injected": true
        })
    );
    assert!(root.join("data/agent-calling.json").exists());
    let (_, partial) = call(signed_request(
        &device,
        "PUT",
        "/v2/agent-calling",
        &json!({ "mcp": { "enabled": false } }).to_string(),
    ))
    .await;
    assert_eq!(partial["mcp"]["approval"], "auto-approve");
    assert_eq!(partial["scope"], saved["scope"]);

    for body in [
        json!({ "port": 0 }),
        json!({ "port": 70000 }),
        json!({ "port": -1 }),
        json!({ "port": "7400" }),
        json!({ "host": "0.0.0.0" }),
    ] {
        let (status, error) = call(signed_request(
            &device,
            "PUT",
            "/v2/agent-calling/api-listener",
            &body.to_string(),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {error}");
        assert_eq!(error["code"], "INVALID_REQUEST");
    }
    let (status, saved) = call(signed_request(
        &device,
        "PUT",
        "/v2/agent-calling/api-listener",
        &json!({ "enabled": true, "port": 7400 }).to_string(),
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["apiListener"]["enabled"], true);
    assert_eq!(saved["apiListener"]["port"], 7400);
    assert_eq!(saved["apiListener"]["listening"], false);
    assert_eq!(saved["apiListener"]["pendingRestart"], true);
    let config = fs::read_to_string(root.join("data/config.toml")).unwrap();
    assert!(
        config.contains("enabled = true") && config.contains("port = 7400"),
        "{config}"
    );

    // Without device authentication, settings can be read but not changed.
    let mut anonymous = state.clone();
    Arc::make_mut(&mut anonymous.config).security.enable_auth = false;
    let app = crate::server::loopback_test_router(anonymous);
    let request = |method: &str, uri: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:7345")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap()
    };
    let response = app
        .clone()
        .oneshot(request("GET", "/v2/agent-calling"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    for uri in ["/v2/agent-calling", "/v2/agent-calling/api-listener"] {
        let response = app.clone().oneshot(request("PUT", uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
    }
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn skill_bundle_routes_copy_whole_directories() {
    let root = std::env::temp_dir().join(format!("todex-v2-skill-bundle-{}", Uuid::new_v4()));
    let workspace = root.join("workspaces").join("project");
    fs::create_dir_all(&workspace).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let mut config = Config {
        data_dir: root.join("data"),
        workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
        ..Config::default()
    };
    config.security.enable_auth = true;
    let state = AppState::new_for_tests(config).await.unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state);
    let query = format!(
        "provider=claude-code&workspace={}",
        workspace.to_string_lossy()
    );
    let send = |method: &'static str, uri: String, body: String| {
        let app = app.clone();
        let request = signed_request(&device, method, &uri, &body);
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 16 << 20).await.unwrap())
                    .unwrap_or(Value::Null);
            (status, body)
        }
    };
    // 3 MiB of assets: the request is over the default 2 MiB body limit.
    let asset = vec![7u8; 3 * 1024 * 1024];
    let files = json!([
        {
            "path": "SKILL.md",
            "contentBase64": BASE64_STANDARD.encode("---\nname: synced\ndescription: Synced\n---\n"),
        },
        {
            "path": "assets/blob.bin",
            "contentBase64": BASE64_STANDARD.encode(&asset),
        },
        {
            "path": "run.sh",
            "contentBase64": BASE64_STANDARD.encode("#!/bin/sh\n"),
            "executable": true,
        },
    ]);
    let (status, created) = send(
        "POST",
        format!("/v2/catalog/skills/bundle?{query}"),
        json!({ "source": "shared-project", "name": "synced", "files": files }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["name"], "synced");
    assert_eq!(created["source"], "shared-project");
    let resource_id = created["resourceId"].as_str().unwrap().to_owned();
    assert_eq!(
        fs::read(workspace.join(".agents/skills/synced/assets/blob.bin")).unwrap(),
        asset
    );

    let (status, bundle) = send(
        "GET",
        format!("/v2/catalog/skills/{resource_id}/bundle?{query}"),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert_eq!(bundle["resourceId"], resource_id.as_str());
    assert_eq!(bundle["name"], "synced");
    let paths = bundle["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["SKILL.md", "assets/blob.bin", "run.sh"]);
    assert_eq!(bundle["files"][2]["executable"], cfg!(unix));
    assert_eq!(bundle["skipped"], json!([]));

    let (status, replaced) = send(
        "PUT",
        format!("/v2/catalog/skills/{resource_id}/bundle?{query}"),
        json!({ "files": [bundle["files"][0].clone()] }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replaced}");
    assert_eq!(replaced["resourceId"], resource_id.as_str());
    assert!(!workspace.join(".agents/skills/synced/assets").exists());

    let (status, conflict) = send(
        "POST",
        format!("/v2/catalog/skills/bundle?{query}"),
        json!({ "source": "shared-project", "name": "synced", "files": [bundle["files"][0].clone()] })
            .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");

    let oversized = vec![0u8; 4 * 1024 * 1024];
    let (status, too_large) = send(
        "PUT",
        format!("/v2/catalog/skills/{resource_id}/bundle?{query}"),
        json!({ "files": [
            bundle["files"][0].clone(),
            { "path": "big", "contentBase64": BASE64_STANDARD.encode(&oversized) },
        ] })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{too_large}");
    assert_eq!(too_large["code"], "PAYLOAD_TOO_LARGE");

    let (status, invalid) = send(
        "PUT",
        format!("/v2/catalog/skills/{resource_id}/bundle?{query}"),
        json!({ "files": [{ "path": "notes.txt", "contentBase64": "" }] }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    assert_eq!(invalid["code"], "INVALID_REQUEST");

    let (status, _) = send(
        "GET",
        format!("/v2/catalog/skills/res_unknown/bundle?{query}"),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn v2_etag_304_and_version_capabilities() {
    let root = std::env::temp_dir().join(format!("todex-v2-etag-{}", Uuid::new_v4()));
    let workspace = root.join("workspaces").join("demo");
    fs::create_dir_all(&workspace).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let mut config = Config {
        data_dir: root.join("data"),
        workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
        ..Config::default()
    };
    config.security.enable_auth = true;
    config.agent.codex_bin = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let state = AppState::new_for_tests(config).await.unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());

    // Version advertises historyWrapsBatch & listEvents.
    let version_res = app
        .clone()
        .oneshot(signed_request(&device, "GET", "/v2/version", ""))
        .await
        .unwrap();
    let version_json: Value =
        serde_json::from_slice(&to_bytes(version_res.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(version_json["historyWrapsBatch"], 1);
    assert_eq!(version_json["listEvents"], 1);

    // Conditional GET on /v2/conversations, /v2/workspaces, /v2/kanban/tasks.
    for path in [
        "/v2/conversations?includeChildren=true",
        "/v2/workspaces",
        "/v2/kanban/tasks",
    ] {
        let first = app
            .clone()
            .oneshot(signed_request(&device, "GET", path, ""))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK, "{path}");
        let etag = first
            .headers()
            .get(axum::http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("ETag header present")
            .to_owned();
        let mut second_req = signed_request(&device, "GET", path, "");
        second_req.headers_mut().insert(
            axum::http::header::IF_NONE_MATCH,
            axum::http::HeaderValue::from_str(&etag).unwrap(),
        );
        let second = app.clone().oneshot(second_req).await.unwrap();
        assert_eq!(second.status(), StatusCode::NOT_MODIFIED, "{path}");
        assert!(to_bytes(second.into_body(), 1024).await.unwrap().is_empty());
    }

    // Creating a conversation changes ETag and emits conversation.list.updated.
    let mut global = state.events.subscribe();
    let created = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace.clone(),
            Some("Secret Title".to_owned()),
            None,
        )
        .await
        .unwrap();
    let mut saw_created = false;
    while let Ok(event) = global.try_recv() {
        if event.event_type == "conversation.list.updated"
            && event.payload["conversationId"] == created.id
        {
            assert_eq!(event.payload["reason"], "created");
            // Never leaks plaintext title.
            assert!(!event.payload.to_string().contains("Secret Title"));
            saw_created = true;
        }
    }
    assert!(saw_created, "expected conversation.list.updated on create");

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn history_wraps_batch_fetches_multiple_conversations_and_skips_missing() {
    let root = std::env::temp_dir().join(format!("todex-v2-wraps-batch-{}", Uuid::new_v4()));
    let workspace = root.join("workspaces").join("demo");
    fs::create_dir_all(&workspace).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let mut config = Config {
        data_dir: root.join("data"),
        workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
        ..Config::default()
    };
    config.security.enable_auth = false;
    config.agent.codex_bin = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let state = AppState::new_for_tests(config).await.unwrap();

    // Register a device history key so conversations encrypt titles.
    let reg = super::history_keys::dispatch(
        &state,
        "local",
        "local",
        "history.recipient.register",
        &json!({ "publicKey": crate::history_keys::test_support::public_key_text(1) }),
    )
    .await
    .unwrap();
    let rid = reg["rid"].as_str().unwrap().to_owned();

    let c1 = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace.clone(),
            Some("Alpha".to_owned()),
            None,
        )
        .await
        .unwrap();
    let c2 = state
        .conversations
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace.clone(),
            Some("Beta".to_owned()),
            None,
        )
        .await
        .unwrap();
    let kid1 = c1.title_enc.as_ref().unwrap().kid.clone();
    let kid2 = c2.title_enc.as_ref().unwrap().kid.clone();

    let result = super::history_keys::dispatch(
        &state,
        "local",
        "local",
        "history.keys.wrapsBatch",
        &json!({
            "rid": rid,
            "items": [
                { "conversationId": c1.id, "kids": [kid1] },
                { "conversationId": c2.id, "kids": [kid2] },
                { "conversationId": "00000000-0000-4000-8000-000000000000", "kids": [kid1] },
            ]
        }),
    )
    .await
    .unwrap();
    assert!(result["wraps"][&c1.id][&kid1]["wrapped"].is_string());
    assert!(result["wraps"][&c2.id][&kid2]["wrapped"].is_string());
    assert!(result["wraps"]
        .get("00000000-0000-4000-8000-000000000000")
        .is_none());

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn auto_title_endpoints_encryption_and_manual_rename_protection() {
    let root = std::env::temp_dir().join(format!("todex-v2-auto-title-{}", Uuid::new_v4()));
    let workspace = root.join("workspaces").join("demo");
    fs::create_dir_all(&workspace).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let mut config = Config {
        data_dir: root.join("data"),
        workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
        ..Config::default()
    };
    config.security.enable_auth = true;
    config.agent.codex_bin = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let state = AppState::new_for_tests(config).await.unwrap();
    let device = enroll(&root.join("data"));
    let app = crate::server::loopback_test_router(state.clone());

    // 1. /v2/version advertises autoTitle: 1.
    let version_resp = app
        .clone()
        .oneshot(signed_request(&device, "GET", "/v2/version", ""))
        .await
        .unwrap();
    assert_eq!(version_resp.status(), StatusCode::OK);
    let version: Value =
        serde_json::from_slice(&to_bytes(version_resp.into_body(), 16 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(version["autoTitle"], 1);

    // Register a device history key so titles are encrypted as titleEnc.
    state
        .history_keys
        .recipients()
        .register_device(
            &device.device_id,
            &crate::history_keys::test_support::recipient(1),
        )
        .unwrap();

    // 2. Create two conversations with autoTitle: true.
    let create_body = serde_json::to_string(&json!({
        "provider": "codex",
        "workspace": workspace,
        "title": "[todex-desktop] raw log line",
        "autoTitle": true,
    }))
    .unwrap();
    let resp1 = app
        .clone()
        .oneshot(signed_request(
            &device,
            "POST",
            "/v2/conversations",
            &create_body,
        ))
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let c1: Value =
        serde_json::from_slice(&to_bytes(resp1.into_body(), 16 * 1024).await.unwrap()).unwrap();
    let c1_id = c1["id"].as_str().unwrap().to_owned();
    assert_eq!(c1["titleAuto"], true);
    assert!(c1.get("title").is_none());
    assert!(c1.get("titleEnc").is_some());

    let resp2 = app
        .clone()
        .oneshot(signed_request(
            &device,
            "POST",
            "/v2/conversations",
            &create_body,
        ))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let c2: Value =
        serde_json::from_slice(&to_bytes(resp2.into_body(), 16 * 1024).await.unwrap()).unwrap();
    let c2_id = c2["id"].as_str().unwrap().to_owned();

    // 3. Automatic title update replaces placeholder, seals titleEnc, clears titleAuto.
    let mut global = state.events.subscribe();
    let applied = state
        .conversations
        .store()
        .update_auto_title(&c1_id, "「修复渲染加载失败」")
        .await
        .unwrap();
    assert!(applied);
    let updated_c1 = state.conversations.store().get(&c1_id).await.unwrap();
    assert!(!updated_c1.title_auto);
    assert!(updated_c1.title.is_none());
    let keys_c1 =
        crate::conversation::e2e_support::client_keys(&state.history_keys, &c1_id, 1).await;
    let decrypted = crate::conversation::e2e_support::decrypt_title(
        &keys_c1,
        &c1_id,
        &serde_json::to_value(updated_c1.title_enc.as_ref().unwrap()).unwrap(),
    );
    assert_eq!(decrypted, "修复渲染加载失败");

    // A second automatic update is ignored once titleAuto is cleared.
    let second = state
        .conversations
        .store()
        .update_auto_title(&c1_id, "不应覆盖的标题")
        .await
        .unwrap();
    assert!(!second);

    // Verify conversation.list.updated fired without plaintext title.
    let mut saw_updated = false;
    while let Ok(event) = global.try_recv() {
        if event.event_type == "conversation.list.updated"
            && event.payload["conversationId"] == c1_id
            && event.payload["reason"] == "updated"
        {
            assert!(!event.payload.to_string().contains("修复渲染加载失败"));
            saw_updated = true;
        }
    }
    assert!(saw_updated);

    // 4. Manual rename clears titleAuto so a late auto-title never overwrites it.
    let rename_body = serde_json::to_string(&json!({ "title": "我的自定义标题" })).unwrap();
    let rename_resp = app
        .clone()
        .oneshot(signed_request(
            &device,
            "PATCH",
            &format!("/v2/conversations/{c2_id}"),
            &rename_body,
        ))
        .await
        .unwrap();
    assert_eq!(rename_resp.status(), StatusCode::OK);
    let late = state
        .conversations
        .store()
        .update_auto_title(&c2_id, "迟到的自动标题")
        .await
        .unwrap();
    assert!(!late);
    let c2_manifest = state.conversations.store().get(&c2_id).await.unwrap();
    let keys_c2 =
        crate::conversation::e2e_support::client_keys(&state.history_keys, &c2_id, 1).await;
    let c2_title = crate::conversation::e2e_support::decrypt_title(
        &keys_c2,
        &c2_id,
        &serde_json::to_value(c2_manifest.title_enc.as_ref().unwrap()).unwrap(),
    );
    assert_eq!(c2_title, "我的自定义标题");

    // 5. Mock OpenAI-compatible server + settings PUT/GET + manual POST /auto-title.
    let mock_app = axum::Router::new().fallback(|| async {
        (
            StatusCode::OK,
            axum::Json(json!({
                "choices": [{ "message": { "content": "排查桌面端白屏问题。" } }]
            })),
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let put_body = serde_json::to_string(&json!({
        "enabled": true,
        "provider": "openai",
        "language": "zh",
        "openai": {
            "apiKey": "sk-auto-title-secret",
            "baseUrl": format!("http://{mock_addr}/v1"),
            "model": "gpt-4o-mini"
        }
    }))
    .unwrap();
    let put_resp = app
        .clone()
        .oneshot(signed_request(
            &device,
            "PUT",
            "/v2/auto-title/settings",
            &put_body,
        ))
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    let view: Value =
        serde_json::from_slice(&to_bytes(put_resp.into_body(), 16 * 1024).await.unwrap()).unwrap();
    assert_eq!(view["ready"], true);
    assert_eq!(view["enabled"], true);
    assert_eq!(
        view["openai"]["apiKey"],
        crate::agent_providers::MASKED_SECRET
    );

    let regen_body = serde_json::to_string(&json!({
        "prompt": "TodeX renderer failed to load -102 ERR_CONNECTION_REFUSED"
    }))
    .unwrap();
    let regen_resp = app
        .clone()
        .oneshot(signed_request(
            &device,
            "POST",
            &format!("/v2/conversations/{c1_id}/auto-title"),
            &regen_body,
        ))
        .await
        .unwrap();
    assert_eq!(regen_resp.status(), StatusCode::OK);
    let regen: Value =
        serde_json::from_slice(&to_bytes(regen_resp.into_body(), 16 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(regen["title"], "排查桌面端白屏问题");
    let c1_after = state.conversations.store().get(&c1_id).await.unwrap();
    let keys_c1_after =
        crate::conversation::e2e_support::client_keys(&state.history_keys, &c1_id, 1).await;
    let c1_decrypted = crate::conversation::e2e_support::decrypt_title(
        &keys_c1_after,
        &c1_id,
        &serde_json::to_value(c1_after.title_enc.as_ref().unwrap()).unwrap(),
    );
    assert_eq!(c1_decrypted, "排查桌面端白屏问题");

    let _ = fs::remove_dir_all(&root);
}

/// Opt-in HTTP conversation list (200 / 304 ETag) and workspace search
/// baseline benchmark across synthetic scales.
///
/// ```text
/// cargo test --release --locked -- --ignored measure_v2_list_and_workspace_search --nocapture
/// ```
#[tokio::test]
#[ignore = "opt-in v2 list/ETag and workspace search baseline measurement"]
async fn measure_v2_list_and_workspace_search() {
    let percentiles = |mut samples: Vec<f64>| -> (f64, f64, f64) {
        samples.sort_by(f64::total_cmp);
        let at = |fraction: f64| samples[((samples.len() - 1) as f64 * fraction) as usize];
        (at(0.5), at(0.95), at(1.0))
    };

    for count in [100usize, 1_000, 10_000] {
        let root = std::env::temp_dir().join(format!(
            "todex-v2-list-bench-{count}-{}",
            Uuid::new_v4().simple()
        ));
        let workspace = root.join("workspaces").join("demo");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        let conversations_dir = root.join("data").join("conversations");
        fs::create_dir_all(&conversations_dir).unwrap();
        for index in 0..count {
            let mut manifest = ConversationManifest::new(
                ProviderKind::Codex,
                workspace.clone(),
                Some(format!("Conv {index}")),
                None,
            );
            manifest.owner_id = "local".to_owned();
            if index % 5 == 0 {
                manifest.parent_conversation_id = Some("parent".to_owned());
            }
            manifest.updated_at =
                jiff::Timestamp::from_microsecond(1_700_000_000_000_000 + index as i64 * 1_000)
                    .ok()
                    .unwrap();
            let dir = conversations_dir.join(&manifest.id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("manifest.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
        }

        let mut config = Config {
            data_dir: root.join("data"),
            workspace_roots: vec![fs::canonicalize(root.join("workspaces")).unwrap()],
            ..Config::default()
        };
        config.security.enable_auth = true;
        config.agent.codex_bin = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let state = AppState::new_for_tests(config).await.unwrap();
        let device = enroll(&root.join("data"));
        let app = crate::server::loopback_test_router(state.clone());

        let first_start = std::time::Instant::now();
        let first = app
            .clone()
            .oneshot(signed_request(&device, "GET", "/v2/conversations", ""))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first
            .headers()
            .get(axum::http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let _ = to_bytes(first.into_body(), 64 * 1024 * 1024).await.unwrap();
        let first_ms = first_start.elapsed().as_secs_f64() * 1000.;

        let rounds = if count >= 10_000 { 15 } else { 30 };
        let mut hit_200_ms = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let start = std::time::Instant::now();
            let resp = app
                .clone()
                .oneshot(signed_request(&device, "GET", "/v2/conversations", ""))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let _ = to_bytes(resp.into_body(), 64 * 1024 * 1024).await.unwrap();
            hit_200_ms.push(start.elapsed().as_secs_f64() * 1000.);
        }
        let (p50_200, p95_200, _) = percentiles(hit_200_ms);

        let mut hit_304_ms = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let mut req = signed_request(&device, "GET", "/v2/conversations", "");
            req.headers_mut().insert(
                axum::http::header::IF_NONE_MATCH,
                axum::http::HeaderValue::from_str(&etag).unwrap(),
            );
            let start = std::time::Instant::now();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
            hit_304_ms.push(start.elapsed().as_secs_f64() * 1000.);
        }
        let (p50_304, p95_304, _) = percentiles(hit_304_ms);
        eprintln!(
            "v2_list count={count} first_ms={first_ms:.2} warm_200_p50_ms={p50_200:.2} \
             warm_200_p95_ms={p95_200:.2} warm_304_p50_ms={p50_304:.2} warm_304_p95_ms={p95_304:.2}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    // Synthetic workspace search benchmark (high match rate, limit 40).
    for file_count in [2_000usize, 10_000] {
        let root = std::env::temp_dir().join(format!(
            "todex-ws-search-bench-{file_count}-{}",
            Uuid::new_v4().simple()
        ));
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let dirs = 40usize;
        let per_dir = file_count / dirs;
        for d in 0..dirs {
            let sub = workspace.join(format!("dir_{d:02}"));
            fs::create_dir_all(&sub).unwrap();
            for f in 0..per_dir {
                fs::write(sub.join(format!("match_item_{f:04}.rs")), b"").unwrap();
            }
        }
        let canonical_ws = fs::canonicalize(&workspace).unwrap();
        let roots = vec![canonical_ws.clone()];
        let mut samples = Vec::with_capacity(15);
        for _ in 0..15 {
            let start = std::time::Instant::now();
            let entries =
                list_workspace_entries(&roots, &canonical_ws, Path::new("match_item"), false, 40)
                    .await
                    .unwrap();
            samples.push(start.elapsed().as_secs_f64() * 1000.);
            assert_eq!(entries.len(), 40);
        }
        let (p50, p95, max) = percentiles(samples);
        eprintln!(
            "workspace_search files={file_count} limit=40 p50_ms={p50:.2} \
             p95_ms={p95:.2} max_ms={max:.2}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}

type ConfigHook = Box<dyn FnOnce(&mut Config, &Path)>;

/// Configurable test environment builder for V2 HTTP/WS tests, consolidating
/// repeated `Config` + `AppState::new_for_tests` + `TestDevice` setup.
struct V2TestEnvBuilder {
    prefix: &'static str,
    enable_auth: bool,
    workspace_name: &'static str,
    configure: Option<ConfigHook>,
}

struct V2TestEnv {
    root: PathBuf,
    workspace: PathBuf,
    state: AppState,
    device: Option<TestDevice>,
}

impl V2TestEnv {
    fn builder(prefix: &'static str) -> V2TestEnvBuilder {
        V2TestEnvBuilder {
            prefix,
            enable_auth: false,
            workspace_name: "demo",
            configure: None,
        }
    }

    fn app(&self) -> Router {
        crate::server::loopback_test_router(self.state.clone())
    }
}

impl Drop for V2TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl V2TestEnvBuilder {
    fn with_auth(mut self) -> Self {
        self.enable_auth = true;
        self
    }

    fn configure(mut self, f: impl FnOnce(&mut Config, &Path) + 'static) -> Self {
        self.configure = Some(Box::new(f));
        self
    }

    async fn build(self) -> V2TestEnv {
        let root = std::env::temp_dir().join(format!("{}-{}", self.prefix, Uuid::new_v4()));
        let workspace_raw = root.join("workspaces").join(self.workspace_name);
        fs::create_dir_all(&workspace_raw).unwrap();
        let workspace = fs::canonicalize(&workspace_raw).unwrap();
        let workspaces_root = fs::canonicalize(root.join("workspaces")).unwrap();
        let mut config = Config {
            data_dir: root.join("data"),
            workspace_roots: vec![workspaces_root],
            ..Config::default()
        };
        config.security.enable_auth = self.enable_auth;
        config.agent.codex_bin = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if let Some(configure) = self.configure {
            configure(&mut config, &root);
        }
        let state = AppState::new_for_tests(config).await.unwrap();
        let device = self.enable_auth.then(|| enroll(&root.join("data")));
        V2TestEnv {
            root,
            workspace,
            state,
            device,
        }
    }
}

#[tokio::test]
async fn prompt_options_unify_rest_ws_and_queue_conversion() {
    let payload = json!({
        "conversationId": "conv-1",
        "clientRequestId": "rest-req-1",
        "itemId": "queue-item-1",
        "text": "hello world",
        "model": "gpt-5.4",
        "reasoningEffort": "high",
        "permissionMode": "default",
        "workMode": "plan",
        "permissionProfile": "workspace",
        "sandboxMode": "workspace-write",
        "approvalPolicy": "on-request",
        "skills": [{ "resourceId": "skill-1", "name": "demo" }],
        "content": []
    });

    let rest: PromptRequest = serde_json::from_value(payload.clone()).unwrap();
    let rest_prompt = rest.options.into_prompt(rest.client_request_id, rest.text);

    let ws: WsConversationRequest = serde_json::from_value(payload.clone()).unwrap();
    let ws_prompt = ws
        .options
        .into_prompt(Some("ws-cmd-1".to_owned()), ws.text.unwrap_or_default());

    let queue: WsConversationRequest = serde_json::from_value(payload).unwrap();
    let item_id = queue.item_id.unwrap();
    let queue_prompt = queue
        .options
        .into_prompt(Some(item_id), queue.text.unwrap_or_default());

    assert_eq!(rest_prompt.client_request_id.as_deref(), Some("rest-req-1"));
    assert_eq!(ws_prompt.client_request_id.as_deref(), Some("ws-cmd-1"));
    assert_eq!(
        queue_prompt.client_request_id.as_deref(),
        Some("queue-item-1")
    );
    assert_eq!(rest_prompt.text, ws_prompt.text);
    assert_eq!(rest_prompt.text, queue_prompt.text);
    assert_eq!(rest_prompt.model, ws_prompt.model);
    assert_eq!(rest_prompt.model, queue_prompt.model);
    assert_eq!(rest_prompt.reasoning_effort, ws_prompt.reasoning_effort);
    assert_eq!(rest_prompt.permission_mode, queue_prompt.permission_mode);
    assert_eq!(rest_prompt.work_mode, ws_prompt.work_mode);
    assert_eq!(rest_prompt.skills.len(), 1);
    assert_eq!(ws_prompt.skills.len(), 1);
    assert_eq!(queue_prompt.skills.len(), 1);

    // Smoke-test the configurable test harness builder.
    let env = V2TestEnv::builder("todex-v2-harness")
        .with_auth()
        .configure(|cfg, _| cfg.history_retention_days = Some(7))
        .build()
        .await;
    assert!(env.workspace.is_dir());
    let resp = env
        .app()
        .oneshot(signed_request(
            env.device.as_ref().unwrap(),
            "GET",
            "/v2/version",
            "",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn conversation_list_index_invalidates_on_schedule_read_append_and_external_dir_changes() {
    let env = V2TestEnv::builder("todex-v2-list-index")
        .with_auth()
        .build()
        .await;
    let store = env.state.conversations.store();

    let mut parent = ConversationManifest::new(
        ProviderKind::Codex,
        env.workspace.clone(),
        Some("Parent".to_owned()),
        None,
    );
    parent.owner_id = "local".to_owned();
    let parent = store.create(parent).await.unwrap();

    let mut child = ConversationManifest::new(
        ProviderKind::Codex,
        env.workspace.clone(),
        Some("Child".to_owned()),
        None,
    );
    child.owner_id = "local".to_owned();
    child.parent_conversation_id = Some(parent.id.clone());
    let _child = store.create(child).await.unwrap();

    let mut other = ConversationManifest::new(
        ProviderKind::Codex,
        env.workspace.clone(),
        Some("Other Tenant".to_owned()),
        None,
    );
    other.owner_id = "other-tenant".to_owned();
    let other = store.create(other).await.unwrap();

    // Separate cache slots for includeChildren=false vs true.
    let snap_no_children = store.list_owned_snapshot("local", false).await.unwrap();
    let snap_with_children = store.list_owned_snapshot("local", true).await.unwrap();
    let v_no: Value = serde_json::from_slice(&snap_no_children.body).unwrap();
    let v_with: Value = serde_json::from_slice(&snap_with_children.body).unwrap();
    assert_eq!(v_no["conversations"].as_array().unwrap().len(), 1);
    assert_eq!(v_with["conversations"].as_array().unwrap().len(), 2);
    assert_ne!(snap_no_children.etag, snap_with_children.etag);

    // Tenant isolation: mutating other-tenant does not change local's cached ETag.
    let etag_before_other = snap_no_children.etag.clone();
    store
        .update_metadata(&other.id, Some(Some("Renamed".to_owned())), None)
        .await
        .unwrap();
    let snap_after_other = store.list_owned_snapshot("local", false).await.unwrap();
    assert_eq!(snap_after_other.etag, etag_before_other);

    // set_schedule does NOT update updated_at, yet must invalidate the cached ETag.
    store
        .set_schedule(
            &parent.id,
            Some(crate::conversation::ConversationSchedule {
                at: jiff::Timestamp::now(),
                interrupted: false,
            }),
        )
        .await
        .unwrap();
    let snap_scheduled = store.list_owned_snapshot("local", false).await.unwrap();
    assert_ne!(snap_scheduled.etag, etag_before_other);

    // Non-status append (debounced dirty cache) must invalidate ETag immediately.
    store
        .append(&parent.id, "message.created", json!({"text": "hello"}))
        .await
        .unwrap();
    let snap_appended = store.list_owned_snapshot("local", false).await.unwrap();
    assert_ne!(snap_appended.etag, snap_scheduled.etag);

    // advance_read does NOT update updated_at, yet must invalidate ETag.
    let (_, moved) = store.advance_read(&parent.id, 1).await.unwrap();
    assert!(moved);
    let snap_read = store.list_owned_snapshot("local", false).await.unwrap();
    assert_ne!(snap_read.etag, snap_appended.etag);

    // HTTP 304 fast path returns empty body with matching ETag.
    let app = env.app();
    let device = env.device.as_ref().unwrap();
    let mut req = signed_request(device, "GET", "/v2/conversations", "");
    req.headers_mut().insert(
        axum::http::header::IF_NONE_MATCH,
        axum::http::HeaderValue::from_str(&snap_read.etag).unwrap(),
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    assert!(to_bytes(resp.into_body(), 1024).await.unwrap().is_empty());
}

#[tokio::test]
async fn workspace_search_top_k_matches_full_sort_order_with_dirs_first_and_case_folding() {
    let root = std::env::temp_dir().join(format!("todex-topk-search-{}", Uuid::new_v4()));
    let workspace = root.join("workspace");
    fs::create_dir_all(workspace.join("BetaDir")).unwrap();
    fs::create_dir_all(workspace.join("alpha-dir")).unwrap();
    fs::create_dir_all(workspace.join("alpha")).unwrap();
    for name in [
        "Z_item.rs",
        "a_item.rs",
        "B_item.rs",
        "alpha/item_nested.rs",
        "alpha-dir/item_dash.rs",
        "BetaDir/item_beta.rs",
    ] {
        fs::write(workspace.join(name), b"").unwrap();
    }
    let canonical = fs::canonicalize(&workspace).unwrap();
    let roots = vec![canonical.clone()];

    // Full result vs truncated top-3 must be an exact prefix.
    let all = list_workspace_entries(&roots, &canonical, Path::new("a"), false, 100)
        .await
        .unwrap();
    let top3 = list_workspace_entries(&roots, &canonical, Path::new("a"), false, 3)
        .await
        .unwrap();
    assert_eq!(top3.len(), 3);
    assert_eq!(
        top3.iter().map(|e| &e.path).collect::<Vec<_>>(),
        all.iter().take(3).map(|e| &e.path).collect::<Vec<_>>()
    );
    // Directories always come before files, and '-' (45) < '/' (47) so "alpha-dir/" precedes "alpha/".
    assert_eq!(all[0].path, "alpha-dir/");
    assert_eq!(all[1].path, "alpha/");
    assert_eq!(all[2].path, "BetaDir/");
    assert!(matches!(all[0].kind, WorkspaceEntryKind::Directory));
    assert!(matches!(all[3].kind, WorkspaceEntryKind::File));

    let _ = fs::remove_dir_all(&root);
}
