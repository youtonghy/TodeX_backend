mod follow_up_queue;
mod history_cleanup;
mod private_conversation;
mod profile_golden;

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use super::*;
use crate::config::{AcpProfileConfig, AgentConfig, PairingEncryption, SecurityConfig};
use crate::conversation::{ConversationEvent, ConversationEventHub, ConversationStore};

async fn control_fixture(
    label: &str,
) -> (PathBuf, ConversationStore, ConversationSupervisor, PathBuf) {
    control_fixture_with(label, false, false).await
}

/// `fixture_acp_profile` registers a `"fixture"` ACP profile that runs the
/// shared provider script in `acp` mode; `fixture_devin` points the Devin
/// CLI at the same script (`devin acp` also reaches the `acp` branch).
async fn control_fixture_with(
    label: &str,
    fixture_acp_profile: bool,
    fixture_devin: bool,
) -> (PathBuf, ConversationStore, ConversationSupervisor, PathBuf) {
    control_fixture_keyed(label, fixture_acp_profile, fixture_devin, None).await
}

/// [`control_fixture`] with end-to-end encrypted history for one
/// recipient (seed 1); also returns the history keys.
async fn encrypted_control_fixture(
    label: &str,
) -> (
    PathBuf,
    ConversationStore,
    ConversationSupervisor,
    PathBuf,
    crate::history_keys::HistoryKeys,
) {
    let root = temp_dir(label);
    let data_dir = root.join("data");
    let keys = crate::history_keys::HistoryKeys::load(&data_dir, None).unwrap();
    keys.recipients()
        .register_device("dev_a", &crate::history_keys::test_support::recipient(1))
        .unwrap();
    let (root, store, supervisor, workspace) =
        control_fixture_keyed_at(root, false, false, Some(keys.clone())).await;
    (root, store, supervisor, workspace, keys)
}

async fn control_fixture_keyed(
    label: &str,
    fixture_acp_profile: bool,
    fixture_devin: bool,
    keys: Option<crate::history_keys::HistoryKeys>,
) -> (PathBuf, ConversationStore, ConversationSupervisor, PathBuf) {
    control_fixture_keyed_at(temp_dir(label), fixture_acp_profile, fixture_devin, keys).await
}

async fn control_fixture_keyed_at(
    root: PathBuf,
    fixture_acp_profile: bool,
    fixture_devin: bool,
    keys: Option<crate::history_keys::HistoryKeys>,
) -> (PathBuf, ConversationStore, ConversationSupervisor, PathBuf) {
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let workspace_root = fs::canonicalize(workspace_root).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let executable = write_provider_fixture(&root).to_string_lossy().to_string();
    let mut acp_profiles = BTreeMap::new();
    if fixture_acp_profile {
        acp_profiles.insert(
            "fixture".to_owned(),
            AcpProfileConfig {
                command: executable.clone(),
                args: vec!["acp".to_owned()],
                env: BTreeMap::new(),
                auth_method: None,
                api_key_env: None,
                resident: true,
            },
        );
    }
    let config = Arc::new(Config {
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
            grok_bin: executable.clone(),
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: if fixture_devin {
                executable.clone()
            } else {
                "devin".to_owned()
            },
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
            acp_profiles,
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
    });
    let mut store = ConversationStore::new(config.data_dir.clone())
        .await
        .unwrap();
    if let Some(keys) = keys {
        store = store.with_history_keys(keys);
    }
    let supervisor =
        ConversationSupervisor::new(config, store.clone(), ConversationEventHub::default());
    (root, store, supervisor, workspace)
}

#[tokio::test]
async fn legacy_conversations_refuse_every_write_entry_point() {
    let (root, store, supervisor, workspace, _keys) =
        encrypted_control_fixture("todex-legacy-read-only").await;
    // Written in plaintext, as versions before mandatory encryption did.
    let legacy_writer = ConversationStore::new(root.join("data")).await.unwrap();
    let legacy = legacy_writer
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace.clone(),
            Some("old title".to_owned()),
            None,
        ))
        .await
        .unwrap();
    legacy_writer
        .append(
            &legacy.id,
            "message.created",
            json!({"role": "user", "content": "old prompt", "turnId": "old"}),
        )
        .await
        .unwrap();
    drop(legacy_writer);
    let id = legacy.id.clone();
    let prompt = || ConversationPrompt {
        client_request_id: Some("new".to_owned()),
        text: "new prompt".to_owned(),
        model: None,
        reasoning_effort: None,
        skills: Vec::new(),
        content: Vec::new(),
        permission_mode: None,
        work_mode: None,
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: None,
        replan: None,
    };
    let read_only = |label: &str, error: AppError| {
        assert_eq!(error.code(), "HISTORY_READ_ONLY", "{label}: {error}");
    };
    read_only(
        "prompt",
        supervisor
            .prompt_owned("local", &id, prompt())
            .await
            .unwrap_err(),
    );
    read_only(
        "retry",
        supervisor
            .retry_owned("local", &id, None, Some("old prompt".to_owned()), None)
            .await
            .unwrap_err(),
    );
    read_only(
        "queue.add",
        supervisor
            .queue_add_owned("local", &id, "queued-1", prompt(), false, false)
            .await
            .err()
            .unwrap(),
    );
    assert!(!supervisor.has_pending_follow_ups());
    // A prewarm is skipped, not refused.
    assert_eq!(
        supervisor.warm_owned("local", &id).await.unwrap(),
        Some("read_only")
    );
    assert!(!root
        .join("data")
        .join("conversations")
        .join(&id)
        .join("queue.json")
        .exists());
    read_only(
        "queue.resume",
        supervisor
            .queue_resume_owned("local", &id)
            .await
            .unwrap_err(),
    );
    read_only(
        "compact",
        supervisor
            .compact_owned("local", &id, "compact-1", None)
            .await
            .unwrap_err(),
    );
    read_only(
        "fork",
        supervisor
            .fork_owned("local", &id, None, None)
            .await
            .unwrap_err(),
    );
    read_only(
        "rename",
        supervisor
            .update_metadata_owned("local", &id, Some(Some("new".to_owned())), None)
            .await
            .unwrap_err(),
    );
    read_only(
        "permission",
        supervisor
            .resolve_permission_owned(
                "local",
                "local",
                &id,
                "perm_1",
                PermissionDecision {
                    outcome: PermissionOutcome::AllowOnce,
                    option_id: Some("allow_once".to_owned()),
                    data: None,
                },
            )
            .await
            .unwrap_err(),
    );
    read_only(
        "control",
        supervisor
            .control_owned(
                "local",
                &id,
                "old",
                "control-1",
                ProviderControl::Steer {
                    text: "steer".to_owned(),
                },
            )
            .await
            .unwrap_err(),
    );
    let manifest = store.get(&id).await.unwrap();
    assert!(manifest.legacy_plaintext);
    assert_eq!(manifest.title.as_deref(), Some("old title"));
    // Nothing was written; reading, archiving and deleting stay allowed.
    let history = supervisor.history_for_tests(&id).await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].payload["content"], "old prompt");
    let archived = supervisor
        .update_metadata_owned("local", &id, None, Some(true))
        .await
        .unwrap();
    assert!(archived.archived_at.is_some());
    supervisor
        .update_metadata_owned("local", &id, None, Some(false))
        .await
        .unwrap();
    supervisor.delete_owned("local", &id).await.unwrap();
    supervisor.shutdown_all().await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_finished_turn_seals_its_journal_once_it_reaches_the_seal_threshold() {
    let (root, store, supervisor, workspace, _keys) =
        encrypted_control_fixture("todex-turn-end-seal").await;
    let manifest = supervisor
        .create_owned("local", ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    let directory = root.join("data/conversations").join(&manifest.id);
    let prompt = |text: &str| ConversationPrompt {
        client_request_id: Some(text.to_owned()),
        text: text.to_owned(),
        model: Some("fixture-model".to_owned()),
        reasoning_effort: None,
        skills: Vec::new(),
        content: Vec::new(),
        permission_mode: None,
        work_mode: None,
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: None,
        replan: None,
    };
    // Below the default threshold a turn leaves the active file alone.
    supervisor
        .prompt_owned("local", &manifest.id, prompt("first"))
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    assert!(!directory.join("events.000001.jsonl").exists());
    let before = store.complete_history(&manifest.id).await.unwrap();
    assert_eq!(before.last().unwrap().event_type, "turn.completed");

    // At the threshold the turn's end seals it for conversion.
    let store = store.with_seal_min_bytes(1);
    supervisor
        .prompt_owned("local", &manifest.id, prompt("second"))
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    assert!(directory.join("events.000001.jsonl").exists());
    assert_eq!(
        fs::metadata(directory.join("events.jsonl")).unwrap().len(),
        0
    );
    assert_eq!(store.seal_all_for_tests(&manifest.id).await.unwrap(), 1);
    assert!(directory.join("events.000001.seg").exists());
    let after = store.complete_history(&manifest.id).await.unwrap();
    assert_eq!(after.last().unwrap().event_type, "turn.completed");
    assert_eq!(
        after.last().unwrap().sequence,
        store.get(&manifest.id).await.unwrap().last_sequence
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn direct_turn_initializes_read_sequence_without_overwriting_unread() {
    let (root, store, supervisor, workspace, _keys) =
        encrypted_control_fixture("todex-turn-read-init").await;
    let manifest = supervisor
        .create_owned("local", ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    assert_eq!(manifest.read_sequence, None);
    let pre_turn = manifest.last_sequence;
    let prompt = |text: &str| ConversationPrompt {
        client_request_id: Some(text.to_owned()),
        text: text.to_owned(),
        model: Some("fixture-model".to_owned()),
        reasoning_effort: None,
        skills: Vec::new(),
        content: Vec::new(),
        permission_mode: None,
        work_mode: None,
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: None,
        replan: None,
    };

    // Starting a turn directly on the supervisor (as kanban, external API, or
    // agent-call wake does, without going through WS conversation.prompt) must
    // initialize read_sequence to the pre-turn sequence so the completed reply
    // has last_sequence > read_sequence.
    supervisor
        .prompt_owned("local", &manifest.id, prompt("first"))
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let after_first = store.get(&manifest.id).await.unwrap();
    assert_eq!(after_first.read_sequence, Some(pre_turn));
    assert!(after_first.last_sequence > pre_turn);

    // A second unattended turn must preserve the earlier read_sequence rather
    // than marking the first unread reply as read.
    supervisor
        .prompt_owned("local", &manifest.id, prompt("second"))
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let after_second = store.get(&manifest.id).await.unwrap();
    assert_eq!(after_second.read_sequence, Some(pre_turn));
    assert!(after_second.last_sequence > after_first.last_sequence);

    supervisor.shutdown_all().await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn e2e_fork_from_a_reply_keeps_history_and_native_turns_through_it() {
    let (root, store, supervisor, workspace, _keys) =
        encrypted_control_fixture("todex-fork-at").await;
    let manifest = supervisor
        .create_owned("local", ProviderKind::Codex, workspace.clone(), None, None)
        .await
        .unwrap();
    let prompt = |text: &str| ConversationPrompt {
        client_request_id: Some(text.to_owned()),
        text: text.to_owned(),
        model: Some("fixture-model".to_owned()),
        reasoning_effort: None,
        skills: Vec::new(),
        content: Vec::new(),
        permission_mode: None,
        work_mode: None,
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: None,
        replan: None,
    };
    let mut turns = Vec::new();
    for text in ["first", "second"] {
        turns.push(
            supervisor
                .prompt_owned("local", &manifest.id, prompt(text))
                .await
                .unwrap(),
        );
        wait_until_idle(&supervisor).await;
    }
    let source = store.complete_history(&manifest.id).await.unwrap();
    let first_end = source
        .iter()
        .find(|event| event.event_type == "turn.completed" && event.payload["turnId"] == turns[0])
        .unwrap()
        .sequence;
    // The envelope carries the native turn id the fork needs.
    let native_first = source
        .iter()
        .find_map(|event| {
            (event.payload["turnId"] == turns[0])
                .then(|| {
                    event.payload["nativeTurnId"]
                        .as_str()
                        .map(ToOwned::to_owned)
                })
                .flatten()
        })
        .expect("no plaintext nativeTurnId");
    assert!(matches!(
        supervisor
            .fork_owned("local", &manifest.id, None, Some("missing-turn".to_owned()))
            .await,
        Err(AppError::InvalidRequest(_))
    ));
    let fork = supervisor
        .fork_owned("local", &manifest.id, None, Some(turns[0].clone()))
        .await
        .unwrap();
    let forked = store.complete_history(&fork.id).await.unwrap();
    assert_eq!(forked.len() as u64, first_end + 1);
    assert_eq!(forked.last().unwrap().event_type, "conversation.forked");
    assert!(!forked
        .iter()
        .any(|event| event.payload["turnId"] == turns[1]));
    let requests = fs::read_to_string(workspace.join("fork-requests.log")).unwrap();
    let request: Value = serde_json::from_str(requests.lines().last().unwrap()).unwrap();
    assert_eq!(request["params"]["lastTurnId"], json!(native_first));
    // A partial fork has no request of its own to retry yet.
    assert!(store.last_request(&fork.id).await.unwrap().is_none());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn checkpoints_roll_files_back_in_place_with_undo_and_through_a_fork() {
    let (root, store, mut supervisor, workspace) = control_fixture("todex-checkpoints").await;
    supervisor.checkpoints = crate::checkpoints::Checkpoints::with_settings(
        root.join("data/checkpoints"),
        crate::config::CheckpointConfig {
            enabled: true,
            ..Default::default()
        },
    );
    let manifest = supervisor
        .create_owned("local", ProviderKind::Codex, workspace.clone(), None, None)
        .await
        .unwrap();
    let prompt = |text: &str| ConversationPrompt {
        client_request_id: Some(text.to_owned()),
        text: text.to_owned(),
        model: Some("fixture-model".to_owned()),
        reasoning_effort: None,
        skills: Vec::new(),
        content: Vec::new(),
        permission_mode: None,
        work_mode: None,
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: None,
        replan: None,
    };
    let last_turn_request = || {
        fs::read_to_string(workspace.join("turn-requests.log"))
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_owned()
    };
    fs::write(workspace.join("a.txt"), "1").unwrap();
    let first = supervisor
        .prompt_owned("local", &manifest.id, prompt("first"))
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    fs::write(workspace.join("a.txt"), "2").unwrap();
    fs::write(workspace.join("b.txt"), "b").unwrap();
    let second = supervisor
        .prompt_owned("local", &manifest.id, prompt("second"))
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    let created = history
        .iter()
        .filter(|event| event.event_type == "checkpoint.created")
        .map(|event| event.payload["turnId"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(created, [first.clone(), second.clone()]);
    let listed = supervisor
        .list_checkpoints_owned("local", &manifest.id)
        .await
        .unwrap()
        .into_iter()
        .map(|info| info.checkpoint_id)
        .collect::<Vec<_>>();
    assert_eq!(listed, ["base".to_owned(), first.clone(), second.clone()]);

    let preview = supervisor
        .preview_checkpoint_owned("local", &manifest.id, &first)
        .await
        .unwrap();
    let mut paths = preview
        .changes
        .changes
        .iter()
        .map(|change| (change.path.as_str(), change.change))
        .filter(|(path, _)| !path.ends_with(".log"))
        .collect::<Vec<_>>();
    paths.sort();
    assert_eq!(paths, [("a.txt", "modify"), ("b.txt", "delete")]);
    assert_eq!(preview.blocked, None);

    // In place: the files go back, the next prompt warns the agent once.
    let rolled = supervisor
        .rollback_owned("local", &manifest.id, &first, RollbackMode::FilesOnly)
        .await
        .unwrap();
    assert_eq!(rolled.conversation_id, manifest.id);
    assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "1");
    assert!(!workspace.join("b.txt").exists());
    let history = store.complete_history(&manifest.id).await.unwrap();
    let restored = history.last().unwrap();
    assert_eq!(restored.event_type, "checkpoint.restored");
    assert_eq!(
        restored.payload["undoCheckpointId"],
        json!(rolled.undo_checkpoint_id)
    );
    supervisor
        .prompt_owned("local", &manifest.id, prompt("third"))
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    assert!(last_turn_request().contains("rolled the workspace files back"));
    supervisor
        .prompt_owned("local", &manifest.id, prompt("fourth"))
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    assert!(!last_turn_request().contains("rolled the workspace files back"));

    // Undo brings back the files the rollback replaced.
    fs::write(workspace.join("a.txt"), "after").unwrap();
    let undo = supervisor
        .rollback_owned(
            "local",
            &manifest.id,
            &rolled.undo_checkpoint_id,
            RollbackMode::FilesOnly,
        )
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "2");
    assert_eq!(fs::read_to_string(workspace.join("b.txt")).unwrap(), "b");
    assert_ne!(undo.undo_checkpoint_id, rolled.undo_checkpoint_id);

    // Through a fork: the files and the history both stop at the turn,
    // and the fork keeps the checkpoints it has the turns of.
    let forked = supervisor
        .rollback_owned("local", &manifest.id, &first, RollbackMode::Fork)
        .await
        .unwrap();
    assert_eq!(forked.forked_from.as_deref(), Some(manifest.id.as_str()));
    assert_ne!(forked.conversation_id, manifest.id);
    assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "1");
    let fork_checkpoints = supervisor
        .list_checkpoints_owned("local", &forked.conversation_id)
        .await
        .unwrap()
        .into_iter()
        .map(|info| info.checkpoint_id)
        .collect::<Vec<_>>();
    assert_eq!(fork_checkpoints, ["base".to_owned(), first.clone()]);
    let fork_history = store
        .complete_history(&forked.conversation_id)
        .await
        .unwrap();
    assert_eq!(
        fork_history.last().unwrap().event_type,
        "checkpoint.restored"
    );
    assert!(!fork_history
        .iter()
        .any(|event| event.payload["turnId"] == json!(second)));
    assert!(matches!(
        supervisor
            .rollback_owned("local", &manifest.id, "base", RollbackMode::Fork)
            .await,
        Err(AppError::InvalidRequest(_))
    ));

    supervisor
        .delete_owned("local", &manifest.id)
        .await
        .unwrap();
    let repo_listed = supervisor
        .checkpoints
        .list(&workspace, &manifest.id)
        .await
        .unwrap();
    assert!(repo_listed.is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn private_conversations_get_no_checkpoints() {
    let (root, _store, mut supervisor, workspace) =
        control_fixture("todex-checkpoints-private").await;
    supervisor.checkpoints = crate::checkpoints::Checkpoints::with_settings(
        root.join("data/checkpoints"),
        crate::config::CheckpointConfig {
            enabled: true,
            ..Default::default()
        },
    );
    let mut manifest =
        ConversationManifest::new(ProviderKind::Codex, workspace.clone(), None, None);
    manifest.ephemeral = true;
    supervisor.checkpoint_baseline(&manifest).await;
    supervisor
        .checkpoint_turn(&manifest.id, &workspace, true, "turn_x", "turn.completed")
        .await;
    assert!(!root.join("data/checkpoints").exists());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn e2e_requests_titles_retries_and_forks_keep_prompts_encrypted() {
    let (root, store, supervisor, workspace, keys) =
        encrypted_control_fixture("todex-e2e-supervisor").await;
    let manifest = supervisor
        .create_owned(
            "local",
            ProviderKind::Codex,
            workspace.clone(),
            Some("TITLE-SECRET".to_owned()),
            None,
        )
        .await
        .unwrap();
    assert!(manifest.title.is_none() && manifest.title_enc.is_some());
    let renamed = supervisor
        .update_metadata_owned(
            "local",
            &manifest.id,
            Some(Some("RENAMED".to_owned())),
            None,
        )
        .await
        .unwrap();
    assert!(renamed.title.is_none());
    assert_ne!(renamed.title_enc, manifest.title_enc);
    let request = ConversationPrompt {
        client_request_id: Some("submit-1".to_owned()),
        // Prompts run trimmed and `message.created` shows them so: that
        // trimmed text is what a client can send back with a retry.
        text: "  PROMPT-SECRET\n".to_owned(),
        model: Some("fixture-model".to_owned()),
        reasoning_effort: None,
        skills: Vec::new(),
        content: vec![PromptContentRef::Text {
            text: "INLINE-SECRET".to_owned(),
        }],
        permission_mode: None,
        work_mode: None,
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: None,
        replan: None,
    };
    let turn = supervisor
        .prompt_owned("local", &manifest.id, request.clone())
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    // The same request again resolves to its turn (by MAC).
    assert_eq!(
        supervisor
            .prompt_owned("local", &manifest.id, request.clone())
            .await
            .unwrap(),
        turn
    );
    let saved = store.last_request(&manifest.id).await.unwrap().unwrap();
    assert_eq!(saved["request"]["text"], "");
    assert_eq!(saved["request"]["content"], json!([]));
    assert!(saved["request"]["textMac"].is_string());
    assert!(saved["request"]["contentMac"].is_string());
    let directory = root.join("data/conversations").join(&manifest.id);
    fn bytes_under(directory: &Path) -> Vec<u8> {
        let mut bytes = Vec::new();
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                bytes.extend(bytes_under(&path));
            } else {
                bytes.extend(fs::read(&path).unwrap());
            }
        }
        bytes
    }
    let disk = bytes_under(&directory);
    for secret in ["TITLE-SECRET", "RENAMED", "PROMPT-SECRET", "INLINE-SECRET"] {
        assert!(
            !disk
                .windows(secret.len())
                .any(|window| window == secret.as_bytes()),
            "{secret} is on disk"
        );
    }
    // Retry needs the decrypted prompt, and only the original one.
    assert!(matches!(
        supervisor
            .retry_owned("local", &manifest.id, None, None, None)
            .await,
        Err(AppError::InvalidRequest(_))
    ));
    assert!(matches!(
        supervisor
            .retry_owned("local", &manifest.id, None, Some("other".to_owned()), None)
            .await,
        Err(AppError::Conflict(_))
    ));
    // The request had inline content: the text alone no longer passes,
    // the client returns the `retryRequest` it decrypts from the
    // user message (the summary leaves it out).
    assert!(matches!(
        supervisor
            .retry_owned(
                "local",
                &manifest.id,
                None,
                Some("PROMPT-SECRET".to_owned()),
                None
            )
            .await,
        Err(AppError::Conflict(_))
    ));
    let device_keys = crate::conversation::e2e_support::client_keys(&keys, &manifest.id, 1).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    let user_message = history
        .iter()
        .find(|event| event.event_type == "message.created")
        .unwrap();
    let view = |summary| {
        crate::conversation::e2e_support::client_view(
            &device_keys,
            std::slice::from_ref(user_message),
            &serde_json::Map::new(),
            summary,
        )
        .remove(0)
        .payload
    };
    assert!(view(true).get("retryRequest").is_none());
    let retry_request = view(false)["retryRequest"].clone();
    assert_eq!(retry_request["text"], "PROMPT-SECRET");
    let original: Vec<PromptContentRef> =
        serde_json::from_value(retry_request["content"].clone()).unwrap();
    assert!(matches!(
        supervisor
            .retry_owned(
                "local",
                &manifest.id,
                None,
                Some("PROMPT-SECRET".to_owned()),
                Some(vec![PromptContentRef::Text {
                    text: "OTHER".to_owned()
                }])
            )
            .await,
        Err(AppError::Conflict(_))
    ));
    let retried = supervisor
        .retry_owned(
            "local",
            &manifest.id,
            Some("retry-2".to_owned()),
            retry_request["text"].as_str().map(str::to_owned),
            Some(original),
        )
        .await
        .unwrap();
    assert_ne!(retried, turn);
    wait_until_idle(&supervisor).await;
    // A fork copies the ciphertext and the keys that read it.
    let fork = supervisor
        .fork_owned("local", &manifest.id, None, None)
        .await
        .unwrap();
    assert!(fork.title.is_none());
    let source = store.complete_history(&manifest.id).await.unwrap();
    let forked = store.complete_history(&fork.id).await.unwrap();
    assert_eq!(forked.len(), source.len() + 1);
    for (copy, original) in forked.iter().zip(&source) {
        assert_eq!(copy.payload["$enc"], original.payload["$enc"]);
    }
    // The keys the copies use (not the source's title key or keys no
    // copied record uses), plus the fork's own key, which encrypted its
    // `conversation.forked`.
    let used = source
        .iter()
        .filter_map(|event| event.payload["$enc"]["kid"].as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let fork_kids = keys
        .keyrings()
        .keys(&fork.id)
        .await
        .unwrap()
        .into_iter()
        .map(|key| key.kid)
        .collect::<Vec<_>>();
    assert_eq!(fork_kids.len(), used.len() + 1);
    assert!(used
        .iter()
        .all(|kid| fork_kids.iter().any(|fork_kid| fork_kid == kid)));
    assert!(encrypted_content(&forked.last().unwrap().payload).is_some());
    supervisor.delete_owned("local", &fork.id).await.unwrap();
    fs::remove_dir_all(root).unwrap();
}

async fn wait_until_idle(supervisor: &ConversationSupervisor) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while supervisor.has_active_turns() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture operation should complete");
}

/// Polls the journal until an event matches `predicate`; unlike
/// `wait_until_idle` this observes progress while a turn is still open.
async fn wait_for_journal_event(
    store: &ConversationStore,
    conversation_id: &str,
    predicate: impl Fn(&ConversationEvent) -> bool,
) -> ConversationEvent {
    // Generous: a loaded test run reads the journal slowly too.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(event) = store
                .complete_history(conversation_id)
                .await
                .unwrap()
                .into_iter()
                .find(|event| predicate(event))
            {
                break event;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected journal event within the timeout")
}

#[tokio::test]
async fn retry_preserves_complete_request_after_first_page_and_rejects_changed_files() {
    let (root, store, supervisor, workspace) = control_fixture("todex-retry-snapshot").await;
    let manifest = ConversationManifest::new(ProviderKind::Codex, workspace.clone(), None, None);
    let history = (1..=1201)
        .map(|seq| {
            crate::conversation::ConversationEvent::new(
                &manifest.id,
                seq,
                "message.created",
                json!({ "role": "user", "content": "old", "turnId": format!("old-{seq}") }),
            )
        })
        .collect();
    store
        .create_with_history(manifest.clone(), history, None, None)
        .await
        .unwrap();
    assert!(matches!(
        supervisor
            .retry_owned("local", &manifest.id, None, None, None)
            .await,
        Err(AppError::Unsupported(_))
    ));
    let file = workspace.join("attachment.txt");
    fs::write(&file, "original attachment").unwrap();
    let request = ConversationPrompt {
        client_request_id: Some("submit-1".to_owned()),
        text: "latest question".to_owned(),
        model: Some("fixture-model".to_owned()),
        reasoning_effort: Some("high".to_owned()),
        skills: Vec::new(),
        content: vec![
            PromptContentRef::File {
                path: file.clone(),
                name: Some("attachment.txt".to_owned()),
            },
            PromptContentRef::Image {
                data: "eA==".to_owned(),
                mime_type: "image/png".to_owned(),
            },
        ],
        permission_mode: None,
        work_mode: None,
        permission_profile: None,
        sandbox_mode: Some("read-only".to_owned()),
        approval_policy: Some("on-request".to_owned()),
        after_plan: None,
        replan: None,
    };
    supervisor
        .prompt_owned("local", &manifest.id, request.clone())
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let first_snapshot = store.last_request(&manifest.id).await.unwrap().unwrap();
    assert_eq!(
        first_snapshot["request"],
        serde_json::to_value(&request).unwrap()
    );
    supervisor
        .retry_owned(
            "local",
            &manifest.id,
            Some("retry-2".to_owned()),
            None,
            None,
        )
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let mut retried = store.last_request(&manifest.id).await.unwrap().unwrap()["request"].clone();
    assert_eq!(retried["clientRequestId"], "retry-2");
    retried["clientRequestId"] = json!("submit-1");
    assert_eq!(retried, first_snapshot["request"]);
    let last = store
        .last_user_message(&manifest.id)
        .await
        .unwrap()
        .unwrap();
    assert!(last.sequence > 1201);
    assert_eq!(
        last.payload["content"],
        "latest question\n\nAttached file: @attachment.txt"
    );
    let events = store.complete_history(&manifest.id).await.unwrap();
    assert!(events
        .iter()
        .any(|event| event.event_type == "turn.started"
            && event.payload["clientRequestId"] == "retry-2"));
    let before = store.get(&manifest.id).await.unwrap().last_sequence;
    fs::write(file, "changed attachment").unwrap();
    assert!(matches!(
        supervisor
            .retry_owned("local", &manifest.id, None, None, None)
            .await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(store.get(&manifest.id).await.unwrap().last_sequence, before);
    assert!(!supervisor.has_active_turns());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn native_fork_keeps_full_history_and_uses_distinct_provider_session() {
    let (root, store, supervisor, workspace) = control_fixture("todex-native-fork").await;
    let manifest = ConversationManifest::new(
        ProviderKind::Codex,
        workspace,
        Some("source".to_owned()),
        None,
    );
    let history = (1..=1201)
        .map(|seq| {
            crate::conversation::ConversationEvent::new(
                &manifest.id,
                seq,
                "message.created",
                json!({ "role": "user", "content": format!("message-{seq}") }),
            )
        })
        .collect();
    let mut native = crate::conversation::ProviderState::new(ProviderKind::Codex);
    native.native_session_id = Some("codex-native".to_owned());
    store
        .create_with_history(manifest.clone(), history, Some(native), None)
        .await
        .unwrap();
    let fork = supervisor
        .fork_owned("local", &manifest.id, None, None)
        .await
        .unwrap();
    assert_eq!(fork.last_sequence, 1202);
    assert_eq!(fork.status, ConversationStatus::Idle);
    let forked = store.complete_history(&fork.id).await.unwrap();
    assert_eq!(forked[1200].payload["content"], "message-1201");
    assert_eq!(forked[1201].event_type, "conversation.forked");
    assert!(forked.iter().all(|event| event.conversation_id == fork.id));
    assert_eq!(
        store
            .provider_state(&fork.id)
            .await
            .unwrap()
            .native_session_id
            .as_deref(),
        Some("codex-fork-native")
    );
    assert_eq!(
        store
            .provider_state(&manifest.id)
            .await
            .unwrap()
            .native_session_id
            .as_deref(),
        Some("codex-native")
    );
    // Codex compaction takes no instructions; blank ones are none.
    assert!(matches!(
        supervisor
            .compact_owned(
                "local",
                &manifest.id,
                "compact-0",
                Some("keep the API notes".to_owned())
            )
            .await,
        Err(AppError::Unsupported(_))
    ));
    supervisor
        .compact_owned("local", &manifest.id, "compact-1", Some("  ".to_owned()))
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    assert_eq!(history.last().unwrap().event_type, "compaction.completed");
    assert_eq!(
        history.last().unwrap().payload["clientRequestId"],
        "compact-1"
    );
    assert_eq!(
        store.get(&manifest.id).await.unwrap().status,
        ConversationStatus::Idle
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn codex_goal_journals_the_turns_codex_starts_for_it() {
    let (root, store, supervisor, workspace) = control_fixture("todex-codex-goal").await;
    let manifest = supervisor
        .create(ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    // Without a native session there is no goal to read, and none starts.
    assert_eq!(
        supervisor
            .goal_owned("local", &manifest.id, GoalRequest::Get)
            .await
            .unwrap(),
        Value::Null
    );
    assert!(matches!(
        supervisor
            .goal_owned(
                "local",
                &manifest.id,
                GoalRequest::Set {
                    objective: "  ".to_owned()
                }
            )
            .await,
        Err(AppError::InvalidRequest(_))
    ));
    let goal = supervisor
        .goal_owned(
            "local",
            &manifest.id,
            GoalRequest::Set {
                objective: "ship it".to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(goal["status"], "active");
    // The new thread was saved before Codex started working on the goal.
    assert_eq!(
        store
            .provider_state(&manifest.id)
            .await
            .unwrap()
            .native_session_id
            .as_deref(),
        Some("codex-native")
    );
    let history = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let history = store.complete_history(&manifest.id).await.unwrap();
            if history
                .iter()
                .any(|event| event.event_type == "turn.completed")
            {
                return history;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Codex's own turn was not journalled");
    let started = history
        .iter()
        .find(|event| event.event_type == "turn.started")
        .unwrap();
    assert_eq!(started.payload["trigger"], "provider");
    assert_eq!(started.payload["triggerDetail"]["kind"], "goal");
    let turn = started.payload["turnId"].clone();
    assert!(history
        .iter()
        .any(|event| event.event_type == "message.delta"
            && event.payload["turnId"] == turn
            && event.payload.to_string().contains("working on the goal")));
    assert!(history
        .iter()
        .any(|event| event.event_type == "goal.updated"
            && event.payload["goal"]["objective"] == "ship it"));
    wait_until_idle(&supervisor).await;
    assert_eq!(
        supervisor
            .goal_owned("local", &manifest.id, GoalRequest::Clear)
            .await
            .unwrap(),
        Value::Null
    );
    let last_goal = store
        .complete_history(&manifest.id)
        .await
        .unwrap()
        .into_iter()
        .rfind(|event| event.event_type == "goal.updated")
        .unwrap();
    assert!(last_goal.payload["goal"].is_null());
    supervisor.shutdown_all().await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn native_fork_acp_profile_uses_declared_session_capability() {
    let (root, store, supervisor, workspace) =
        control_fixture_with("todex-native-fork-acp", true, false).await;
    let manifest = supervisor
        .create(
            ProviderKind::Acp,
            workspace,
            None,
            Some("fixture".to_owned()),
        )
        .await
        .unwrap();
    let mut native = crate::conversation::ProviderState::new(ProviderKind::Acp);
    native.native_session_id = Some("acp-native".to_owned());
    store
        .save_provider_state(&manifest.id, native)
        .await
        .unwrap();

    let fork = supervisor
        .fork_owned("local", &manifest.id, None, None)
        .await
        .unwrap();
    assert_eq!(fork.provider_profile.as_deref(), Some("fixture"));
    assert_eq!(
        store
            .provider_state(&fork.id)
            .await
            .unwrap()
            .native_session_id
            .as_deref(),
        Some("acp-fork-native")
    );
    let history = store.complete_history(&fork.id).await.unwrap();
    assert_eq!(history.last().unwrap().event_type, "conversation.forked");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn native_fork_devin_follows_declared_acp_capability() {
    let (root, store, supervisor, workspace) =
        control_fixture_with("todex-native-fork-devin", false, true).await;
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Devin,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    let mut native = crate::conversation::ProviderState::new(ProviderKind::Devin);
    native.native_session_id = Some("devin-native".to_owned());
    store
        .save_provider_state(&manifest.id, native)
        .await
        .unwrap();

    let fork = supervisor
        .fork_owned("local", &manifest.id, None, None)
        .await
        .unwrap();
    assert_eq!(
        store
            .provider_state(&fork.id)
            .await
            .unwrap()
            .native_session_id
            .as_deref(),
        Some("acp-fork-native")
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn native_fork_devin_stays_unsupported_without_declared_capability() {
    let (root, store, supervisor, workspace) = control_fixture("todex-native-fork-devin-off").await;
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Devin,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    assert!(matches!(
        supervisor
            .fork_owned("local", &manifest.id, None, None)
            .await,
        Err(AppError::Unsupported(_))
    ));
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn reserved_operations_are_protected_from_delete_and_retention() {
    let (root, store, supervisor, workspace) = control_fixture("todex-retention-reservation").await;
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    let (cancel, _) = watch::channel(false);
    supervisor.active.insert(
        manifest.id.clone(),
        ActiveTurn {
            turn_id: "preparing".to_owned(),
            cancel,
            provider: ProviderKind::Codex,
            provider_profile: None,
        },
    );
    assert!(matches!(
        supervisor.delete_owned("local", &manifest.id).await,
        Err(AppError::Conflict(_))
    ));
    let cutoff = Timestamp::now() + jiff::SignedDuration::from_hours(1);
    assert!(supervisor.cleanup_expired(cutoff).await.unwrap().is_empty());
    assert!(store.get(&manifest.id).await.is_ok());
    supervisor.active.remove(&manifest.id);
    assert_eq!(supervisor.cleanup_expired(cutoff).await.unwrap().len(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn retention_only_waits_for_starting_turns_when_it_removes_something() {
    let (root, store, supervisor, workspace) = control_fixture("todex-retention-gate").await;
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    // A prompt that is starting holds the gate for reading.
    let starting = supervisor.cli_execution_gate.clone().read_owned().await;
    let past = Timestamp::now() - jiff::SignedDuration::from_hours(1);
    let nothing = tokio::time::timeout(Duration::from_secs(5), supervisor.cleanup_expired(past))
        .await
        .expect("a pass that removes nothing does not wait for the gate");
    assert!(nothing.unwrap().is_empty());

    let future = Timestamp::now() + jiff::SignedDuration::from_hours(1);
    let cleanup = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.cleanup_expired(future).await }
    });
    sleep(Duration::from_millis(100)).await;
    assert!(
        !cleanup.is_finished(),
        "removal waits for the starting turn"
    );
    assert!(store.get(&manifest.id).await.is_ok());
    drop(starting);
    assert_eq!(cleanup.await.unwrap().unwrap().len(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn cancel_naming_a_turn_only_stops_that_turn() {
    let (root, store, supervisor, workspace) = control_fixture("todex-cancel-turn-id").await;
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    // Idle: a named turn is reported as not active, an unnamed cancel is
    // the old no-op.
    assert_eq!(
        supervisor
            .cancel_owned("local", &manifest.id, Some("turn_old"))
            .await
            .unwrap(),
        CancelOutcome::NotActive {
            active_turn_id: None
        }
    );
    assert_eq!(
        supervisor
            .cancel_owned("local", &manifest.id, None)
            .await
            .unwrap(),
        CancelOutcome::Signalled
    );

    let (cancel, cancelled) = watch::channel(false);
    supervisor.active.insert(
        manifest.id.clone(),
        ActiveTurn {
            turn_id: "turn_new".to_owned(),
            cancel,
            provider: ProviderKind::Codex,
            provider_profile: None,
        },
    );
    // A late cancel for the previous turn leaves the new one running.
    assert_eq!(
        supervisor
            .cancel_owned("local", &manifest.id, Some("turn_old"))
            .await
            .unwrap(),
        CancelOutcome::NotActive {
            active_turn_id: Some("turn_new".to_owned())
        }
    );
    assert!(!*cancelled.borrow());
    assert!(matches!(
        supervisor
            .cancel_owned("other", &manifest.id, Some("turn_new"))
            .await,
        Err(AppError::NotFound(_))
    ));
    assert!(!*cancelled.borrow());
    assert_eq!(
        supervisor
            .cancel_owned("local", &manifest.id, Some("turn_new"))
            .await
            .unwrap(),
        CancelOutcome::Signalled
    );
    assert!(*cancelled.borrow());
    supervisor.active.remove(&manifest.id);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn cli_upgrade_blocking_scopes_to_the_running_agent() {
    let root = temp_dir("todex-cli-upgrade-scope");
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let workspace_root = fs::canonicalize(workspace_root).unwrap();
    let managed_binary = write_provider_fixture(&root).to_string_lossy().to_string();
    let mut profiles = BTreeMap::new();
    for (name, command) in [
        ("managed", managed_binary.clone()),
        ("external", "/bin/cat".to_owned()),
    ] {
        profiles.insert(
            name.to_owned(),
            AcpProfileConfig {
                command,
                args: Vec::new(),
                env: BTreeMap::new(),
                auth_method: None,
                api_key_env: None,
                resident: true,
            },
        );
    }
    let config = Arc::new(Config {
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
            codex_bin: managed_binary,
            claude_bin: "claude".to_owned(),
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
            acp_profiles: profiles,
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
    });
    let store = ConversationStore::new(config.data_dir.clone())
        .await
        .unwrap();
    let locks = CliLocks::default();
    let supervisor = ConversationSupervisor::new(config, store, ConversationEventHub::default())
        .with_cli_locks(locks.clone());
    assert_eq!(
        supervisor.clis_for(ProviderKind::Codex, None),
        [ManagedCli::Codex]
    );
    assert_eq!(
        supervisor.clis_for(ProviderKind::Acp, Some("managed")),
        [ManagedCli::Codex]
    );
    assert!(supervisor
        .clis_for(ProviderKind::Acp, Some("external"))
        .is_empty());
    // While Codex upgrades, other Agents start; Codex and the ACP profile
    // running its binary wait.
    let upgrade = locks.try_write(ManagedCli::Codex).unwrap();
    drop(
        supervisor
            .start_permits(ProviderKind::ClaudeCode, None)
            .await,
    );
    drop(
        supervisor
            .start_permits(ProviderKind::Acp, Some("external"))
            .await,
    );
    for (provider, profile) in [
        (ProviderKind::Codex, None),
        (ProviderKind::Acp, Some("managed")),
    ] {
        assert!(tokio::time::timeout(
            Duration::from_millis(50),
            supervisor.start_permits(provider, profile)
        )
        .await
        .is_err());
    }
    assert!(supervisor
        .try_discovery_permits(ProviderKind::Codex, None)
        .is_err());
    assert!(supervisor
        .try_discovery_permits(ProviderKind::Pi, None)
        .is_ok());
    drop(upgrade);
    drop(supervisor.start_permits(ProviderKind::Codex, None).await);
    for (id, provider, profile) in [
        ("conv-codex", ProviderKind::Codex, None),
        (
            "conv-acp-managed",
            ProviderKind::Acp,
            Some("managed".to_owned()),
        ),
        (
            "conv-acp-external",
            ProviderKind::Acp,
            Some("external".to_owned()),
        ),
    ] {
        let (cancel, _) = watch::channel(false);
        supervisor.active.insert(
            id.to_owned(),
            ActiveTurn {
                turn_id: format!("turn-{id}"),
                cancel,
                provider,
                provider_profile: profile,
            },
        );
    }
    assert!(supervisor.has_active_turns_for_cli(ManagedCli::Codex));
    assert_eq!(
        supervisor
            .restart_idle_for_provider("local", ProviderKind::Codex)
            .await
            .unwrap(),
        json!({ "restarted": false, "stoppedCount": 0, "skippedBusy": true })
    );
    assert_eq!(
        supervisor
            .restart_idle_for_provider("local", ProviderKind::Pi)
            .await
            .unwrap(),
        json!({ "restarted": false, "stoppedCount": 0, "skippedBusy": false })
    );
    for cli in [
        ManagedCli::Pi,
        ManagedCli::ClaudeCode,
        ManagedCli::GrokBuild,
        ManagedCli::Devin,
        ManagedCli::Opencode,
        ManagedCli::Antigravity,
        ManagedCli::DeepseekHarness,
        ManagedCli::Omp,
    ] {
        assert!(!supervisor.has_active_turns_for_cli(cli));
    }
    // The "managed" ACP profile still runs the Codex binary.
    supervisor.active.remove("conv-codex");
    assert!(supervisor.has_active_turns_for_cli(ManagedCli::Codex));
    assert_eq!(
        supervisor
            .restart_idle_for_provider("local", ProviderKind::Codex)
            .await
            .unwrap(),
        json!({ "restarted": false, "stoppedCount": 0, "skippedBusy": true })
    );
    assert_eq!(
        supervisor
            .restart_idle_for_provider("local", ProviderKind::Pi)
            .await
            .unwrap(),
        json!({ "restarted": false, "stoppedCount": 0, "skippedBusy": false })
    );
    // The remaining ACP turn runs an unmanaged executable.
    supervisor.active.remove("conv-acp-managed");
    assert!(!supervisor.has_active_turns_for_cli(ManagedCli::Codex));
    supervisor.active.remove("conv-acp-external");
    assert!(!supervisor.has_active_turns());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn restart_resolves_stale_permissions_and_keeps_interrupted_status() {
    let (root, store, supervisor, workspace) = control_fixture("todex-recover-approval").await;
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    store
        .append(&manifest.id, "turn.started", json!({ "turnId": "t" }))
        .await
        .unwrap();
    store
        .append(
            &manifest.id,
            "permission.requested",
            json!({ "permissionId": "p", "turnId": "t" }),
        )
        .await
        .unwrap();
    let idle = store
        .create(ConversationManifest::new(
            ProviderKind::Pi,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    store
        .append(
            &idle.id,
            "provider.runtime",
            json!({"provider":"pi","scope":"session","runtimeId":"runtime-idle","status":"ready"}),
        )
        .await
        .unwrap();
    store
        .append(
            &idle.id,
            "permission.requested",
            json!({"permissionId":"idle-dialog","scope":"session","runtimeId":"runtime-idle"}),
        )
        .await
        .unwrap();
    assert_eq!(
        store.get(&idle.id).await.unwrap().status,
        ConversationStatus::Idle
    );
    supervisor.recover_all().await.unwrap();
    assert_eq!(
        store.get(&idle.id).await.unwrap().status,
        ConversationStatus::Idle
    );
    let idle_history = store.complete_history(&idle.id).await.unwrap();
    assert!(idle_history
        .iter()
        .any(|event| event.event_type == "permission.resolved"
            && event.payload["scope"] == "session"
            && event.payload["runtimeId"] == "runtime-idle"));
    assert!(idle_history
        .iter()
        .any(|event| event.event_type == "provider.runtime"
            && event.payload["status"] == "stopped"
            && event.payload["reason"] == "daemon_restarted"));
    assert_eq!(
        store.get(&manifest.id).await.unwrap().status,
        ConversationStatus::Interrupted
    );
    let history = store.complete_history(&manifest.id).await.unwrap();
    let terminal = history
        .iter()
        .find(|event| event.event_type == "permission.resolved")
        .unwrap();
    assert_eq!(terminal.payload["outcome"], "cancelled");
    assert_eq!(terminal.payload["reason"], "daemon_restarted");
    let count = history.len();
    supervisor.recover_all().await.unwrap();
    assert_eq!(
        store.complete_history(&idle.id).await.unwrap().len(),
        idle_history.len()
    );
    assert_eq!(
        store.complete_history(&manifest.id).await.unwrap().len(),
        count
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn restart_reports_background_work_a_finished_turn_left_running() {
    let (root, store, supervisor, workspace) = control_fixture("todex-recover-background").await;
    let mut waiting = Vec::new();
    for (provider, left_waiting) in [
        (ProviderKind::ClaudeCode, true),
        (ProviderKind::ClaudeCode, false),
        // Pi holds background subagents the same way.
        (ProviderKind::Pi, true),
    ] {
        let manifest = store
            .create(ConversationManifest::new(
                provider,
                workspace.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        store
            .append(&manifest.id, "turn.started", json!({ "turnId": "t" }))
            .await
            .unwrap();
        store
            .append(
                &manifest.id,
                "provider.event",
                json!({ "provider": provider,
            "providerMethod": "background_tasks_pending", "turnId": "t",
            "metadata": { "taskIds": ["b1"] } }),
            )
            .await
            .unwrap();
        store
            .append(&manifest.id, "turn.completed", json!({ "turnId": "t" }))
            .await
            .unwrap();
        if !left_waiting {
            // Claude took the finished task up in a turn of its own.
            store
                .append(
                    &manifest.id,
                    "turn.started",
                    json!({ "turnId": "u", "trigger": "provider" }),
                )
                .await
                .unwrap();
            store
                .append(&manifest.id, "turn.completed", json!({ "turnId": "u" }))
                .await
                .unwrap();
        }
        waiting.push((manifest.id, left_waiting));
    }
    let ended = |history: &[ConversationEvent]| {
        history
            .iter()
            .filter(|event| event.payload["providerMethod"] == "background_tasks_ended")
            .map(|event| event.payload["metadata"]["reason"].clone())
            .collect::<Vec<_>>()
    };
    supervisor.recover_all().await.unwrap();
    for (id, left_waiting) in &waiting {
        let history = store.complete_history(id).await.unwrap();
        let expected = if *left_waiting {
            vec![json!("daemon_restarted")]
        } else {
            vec![]
        };
        assert_eq!(ended(&history), expected);
        assert_eq!(
            store.get(id).await.unwrap().status,
            ConversationStatus::Idle
        );
    }
    // Reported once.
    supervisor.recover_all().await.unwrap();
    let history = store.complete_history(&waiting[0].0).await.unwrap();
    assert_eq!(ended(&history).len(), 1);
    fs::remove_dir_all(root).unwrap();
}

/// Replaces the driver for `provider` so a test can script its behavior
/// while prompt validation still sees the real descriptor.
fn replace_driver(
    supervisor: &mut ConversationSupervisor,
    provider: ProviderKind,
    driver: impl FnOnce(Arc<dyn ProviderDriver>) -> Arc<dyn ProviderDriver>,
) {
    let mut drivers = (*supervisor.registry.drivers).clone();
    let real = drivers.remove(&provider).unwrap();
    drivers.insert(provider, driver(real));
    supervisor.registry = DriverRegistry {
        drivers: Arc::new(drivers),
    };
}

/// A driver reported available, so a prewarm reaches it.
struct AvailableDriver(Arc<dyn ProviderDriver>);

#[async_trait::async_trait]
impl ProviderDriver for AvailableDriver {
    fn descriptor(&self) -> ProviderDescriptor {
        let mut descriptor = self.0.descriptor();
        descriptor.available = true;
        descriptor.unavailable_reason = None;
        descriptor
    }

    async fn prewarm(
        &self,
        context: DriverContext,
        settings: DriverPrompt,
        sink: DriverEventSink,
    ) -> Result<super::super::types::ProviderPrewarm, AppError> {
        self.0.prewarm(context, settings, sink).await
    }

    async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        self.0.run_turn(context, prompt, sink, cancel).await
    }
}

/// An available driver that starts a process per turn: no prewarm.
struct PerTurnDriver(Arc<dyn ProviderDriver>);

#[async_trait::async_trait]
impl ProviderDriver for PerTurnDriver {
    fn descriptor(&self) -> ProviderDescriptor {
        AvailableDriver(self.0.clone()).descriptor()
    }

    async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        self.0.run_turn(context, prompt, sink, cancel).await
    }
}

#[cfg(unix)]
#[tokio::test]
async fn warm_starts_a_resident_agent_without_recording_anything() {
    let (root, store, mut supervisor, workspace) =
        control_fixture_with("todex-warm", true, false).await;
    let manifest = supervisor
        .create_owned(
            "local",
            ProviderKind::Acp,
            workspace.clone(),
            None,
            Some("fixture".to_owned()),
        )
        .await
        .unwrap();
    let before = store.complete_history(&manifest.id).await.unwrap().len();
    assert_eq!(
        supervisor.warm_owned("local", &manifest.id).await.unwrap(),
        None
    );
    assert_eq!(
        supervisor.warm_owned("local", &manifest.id).await.unwrap(),
        Some("already_warm")
    );
    assert_eq!(
        store.complete_history(&manifest.id).await.unwrap().len(),
        before
    );
    let state = store.provider_state(&manifest.id).await.unwrap();
    assert!(state.native_session_id.is_none());
    assert_eq!(
        store.get(&manifest.id).await.unwrap().status,
        manifest.status
    );

    // Another owner's conversation is not found, as for any other command.
    assert!(matches!(
        supervisor.warm_owned("other", &manifest.id).await,
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        supervisor.warm_owned("local", "missing").await,
        Err(AppError::NotFound(_) | AppError::InvalidRequest(_))
    ));

    // The prepared session serves the first turn.
    supervisor
        .prompt_owned(
            "local",
            &manifest.id,
            ConversationPrompt {
                client_request_id: None,
                text: "hello".to_owned(),
                model: None,
                reasoning_effort: None,
                skills: Vec::new(),
                content: Vec::new(),
                permission_mode: None,
                work_mode: None,
                permission_profile: None,
                sandbox_mode: None,
                approval_policy: None,
                after_plan: None,
                replan: None,
            },
        )
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed"));
    assert!(store
        .provider_state(&manifest.id)
        .await
        .unwrap()
        .native_session_id
        .is_some());

    // A running conversation is left alone.
    let (cancel, _) = watch::channel(false);
    supervisor.active.insert(
        manifest.id.clone(),
        ActiveTurn {
            turn_id: "turn-running".to_owned(),
            cancel,
            provider: ProviderKind::Acp,
            provider_profile: Some("fixture".to_owned()),
        },
    );
    assert_eq!(
        supervisor.warm_owned("local", &manifest.id).await.unwrap(),
        Some("running")
    );
    supervisor.active.remove(&manifest.id);

    // A provider that starts a process per turn has nothing to warm.
    replace_driver(&mut supervisor, ProviderKind::Antigravity, |real| {
        Arc::new(PerTurnDriver(real))
    });
    let antigravity = supervisor
        .create_owned(
            "local",
            ProviderKind::Antigravity,
            workspace.clone(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        supervisor
            .warm_owned("local", &antigravity.id)
            .await
            .unwrap(),
        Some("unsupported_provider")
    );

    // A workspace that no longer exists never starts a process.
    let gone = workspace.join("gone");
    fs::create_dir_all(&gone).unwrap();
    let other = supervisor
        .create_owned(
            "local",
            ProviderKind::Acp,
            gone.clone(),
            None,
            Some("fixture".to_owned()),
        )
        .await
        .unwrap();
    fs::remove_dir(&gone).unwrap();
    assert_eq!(
        supervisor.warm_owned("local", &other.id).await.unwrap(),
        Some("workspace_unavailable")
    );

    // Disabled by configuration.
    let mut config = (*supervisor.config).clone();
    config.agent.provider_prewarm = false;
    let disabled = ConversationSupervisor::new(
        Arc::new(config),
        store.clone(),
        ConversationEventHub::default(),
    );
    assert_eq!(
        disabled.warm_owned("local", &other.id).await.unwrap(),
        Some("disabled")
    );
    supervisor.shutdown_all().await;
    let _ = fs::remove_dir_all(root);
}

/// Announces its command catalog while warming, as an ACP agent does
/// once after `session/new`.
struct AnnouncingDriver(Arc<dyn ProviderDriver>);

#[async_trait::async_trait]
impl ProviderDriver for AnnouncingDriver {
    fn descriptor(&self) -> ProviderDescriptor {
        self.0.descriptor()
    }

    async fn prewarm(
        &self,
        context: DriverContext,
        settings: DriverPrompt,
        sink: DriverEventSink,
    ) -> Result<super::super::types::ProviderPrewarm, AppError> {
        sink.emit(
            "provider.commands.updated",
            json!({ "provider": "acp", "commands": [{ "name": "review" }] }),
        )
        .await?;
        self.0.prewarm(context, settings, sink).await
    }

    async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        self.0.run_turn(context, prompt, sink, cancel).await
    }
}

#[cfg(unix)]
#[tokio::test]
async fn events_a_prewarm_held_back_are_journalled_by_the_next_turn() {
    let (root, store, mut supervisor, workspace) =
        control_fixture_with("todex-warm-deferred", true, false).await;
    replace_driver(&mut supervisor, ProviderKind::Acp, |real| {
        Arc::new(AnnouncingDriver(real))
    });
    let manifest = supervisor
        .create_owned(
            "local",
            ProviderKind::Acp,
            workspace,
            None,
            Some("fixture".to_owned()),
        )
        .await
        .unwrap();
    assert_eq!(
        supervisor.warm_owned("local", &manifest.id).await.unwrap(),
        None
    );
    let commands = |history: &[ConversationEvent]| {
        history
            .iter()
            .filter(|event| event.event_type == "provider.commands.updated")
            .count()
    };
    assert_eq!(
        commands(&store.complete_history(&manifest.id).await.unwrap()),
        0
    );

    supervisor
        .prompt_owned(
            "local",
            &manifest.id,
            ConversationPrompt {
                client_request_id: None,
                text: "hello".to_owned(),
                model: None,
                reasoning_effort: None,
                skills: Vec::new(),
                content: Vec::new(),
                permission_mode: None,
                work_mode: None,
                permission_profile: None,
                sandbox_mode: None,
                approval_policy: None,
                after_plan: None,
                replan: None,
            },
        )
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    assert_eq!(commands(&history), 1);
    let position = |event_type: &str| {
        history
            .iter()
            .position(|event| event.event_type == event_type)
            .unwrap()
    };
    assert!(position("turn.started") < position("provider.commands.updated"));
    supervisor.shutdown_all().await;
    let _ = fs::remove_dir_all(root);
}

/// Announces its command catalog while warming, then holds the warm
/// until `release`, and reports something more once released.
struct SlowWarmDriver {
    real: Arc<dyn ProviderDriver>,
    announced: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl ProviderDriver for SlowWarmDriver {
    fn descriptor(&self) -> ProviderDescriptor {
        self.real.descriptor()
    }

    async fn prewarm(
        &self,
        _context: DriverContext,
        _settings: DriverPrompt,
        sink: DriverEventSink,
    ) -> Result<super::super::types::ProviderPrewarm, AppError> {
        sink.emit(
            "provider.commands.updated",
            json!({ "provider": "acp", "commands": [{ "name": "review" }] }),
        )
        .await?;
        self.announced.notify_one();
        self.release.notified().await;
        // As a resident actor reports between turns through its last sink.
        sink.emit("provider.event", json!({ "kind": "late" }))
            .await?;
        Ok(super::super::types::ProviderPrewarm::Warmed)
    }

    async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        self.real.run_turn(context, prompt, sink, cancel).await
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_turn_during_a_warm_takes_its_events_over_and_later_ones_follow_it() {
    let (root, store, mut supervisor, workspace) =
        control_fixture_with("todex-warm-handover", true, false).await;
    let announced = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    replace_driver(&mut supervisor, ProviderKind::Acp, |real| {
        Arc::new(SlowWarmDriver {
            real,
            announced: announced.clone(),
            release: release.clone(),
        })
    });
    let manifest = supervisor
        .create_owned(
            "local",
            ProviderKind::Acp,
            workspace,
            None,
            Some("fixture".to_owned()),
        )
        .await
        .unwrap();
    let warm = tokio::spawn({
        let supervisor = supervisor.clone();
        let id = manifest.id.clone();
        async move { supervisor.warm_owned("local", &id).await }
    });
    announced.notified().await;
    // The warm is still running when the turn starts.
    let turn_id = supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let count = |history: &[ConversationEvent], event_type: &str| {
        history
            .iter()
            .filter(|event| event.event_type == event_type)
            .count()
    };
    let history = store.complete_history(&manifest.id).await.unwrap();
    assert_eq!(count(&history, "provider.commands.updated"), 1);
    let position = |event_type: &str| {
        history
            .iter()
            .position(|event| event.event_type == event_type)
            .unwrap()
    };
    assert!(position("turn.started") < position("provider.commands.updated"));

    // What the warm reports after the turn took it over is journalled
    // right away, with that turn, not held for a later one.
    release.notify_one();
    assert_eq!(warm.await.unwrap().unwrap(), None);
    let late = |history: &[ConversationEvent]| {
        history
            .iter()
            .filter(|event| event.payload["kind"] == "late")
            .cloned()
            .collect::<Vec<_>>()
    };
    let history = store.complete_history(&manifest.id).await.unwrap();
    let reported = late(&history);
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].payload["turnId"], json!(turn_id));
    assert!(!supervisor.prewarm_sinks.contains_key(&manifest.id));

    supervisor
        .prompt(&manifest.id, "again".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    assert_eq!(late(&history).len(), 1);
    assert_eq!(count(&history, "provider.commands.updated"), 1);
    supervisor.shutdown_all().await;
    let _ = fs::remove_dir_all(root);
}

/// Holds the warm until `release`, then prepares the real session;
/// records the warm and every session shutdown in order.
struct GatedWarmDriver {
    real: Arc<dyn ProviderDriver>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl ProviderDriver for GatedWarmDriver {
    fn descriptor(&self) -> ProviderDescriptor {
        self.real.descriptor()
    }

    async fn prewarm(
        &self,
        context: DriverContext,
        settings: DriverPrompt,
        sink: DriverEventSink,
    ) -> Result<super::super::types::ProviderPrewarm, AppError> {
        self.started.notify_one();
        self.release.notified().await;
        let outcome = self.real.prewarm(context, settings, sink).await;
        self.log.lock().unwrap().push("prewarmed".to_owned());
        outcome
    }

    async fn shutdown_session_with_reason(&self, conversation_id: &str, reason: &str) {
        self.log.lock().unwrap().push(format!("shutdown:{reason}"));
        self.real
            .shutdown_session_with_reason(conversation_id, reason)
            .await;
    }

    async fn run_turn(
        &self,
        context: DriverContext,
        prompt: DriverPrompt,
        sink: DriverEventSink,
        cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        self.real.run_turn(context, prompt, sink, cancel).await
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_warm_never_revives_a_conversation_deleted_meanwhile() {
    let (root, _store, mut supervisor, workspace) =
        control_fixture_with("todex-warm-deleted", true, false).await;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    replace_driver(&mut supervisor, ProviderKind::Acp, |real| {
        Arc::new(GatedWarmDriver {
            real,
            started: started.clone(),
            release: release.clone(),
            log: log.clone(),
        })
    });
    let manifest = supervisor
        .create_owned(
            "local",
            ProviderKind::Acp,
            workspace,
            None,
            Some("fixture".to_owned()),
        )
        .await
        .unwrap();
    let warm = tokio::spawn({
        let supervisor = supervisor.clone();
        let id = manifest.id.clone();
        async move { supervisor.warm_owned("local", &id).await }
    });
    started.notified().await;
    supervisor
        .delete_owned("local", &manifest.id)
        .await
        .unwrap();
    release.notify_one();
    assert!(matches!(warm.await.unwrap(), Err(AppError::NotFound(_))));
    // The session the warm started after the deletion is stopped again.
    assert_eq!(
        *log.lock().unwrap(),
        [
            "shutdown:conversation_deleted",
            "prewarmed",
            "shutdown:conversation_deleted"
        ]
    );
    assert!(!supervisor.prewarm_sinks.contains_key(&manifest.id));
    supervisor.shutdown_all().await;
    let _ = fs::remove_dir_all(root);
}

struct PanickingDriver(Arc<dyn ProviderDriver>);

#[async_trait::async_trait]
impl ProviderDriver for PanickingDriver {
    fn descriptor(&self) -> ProviderDescriptor {
        self.0.descriptor()
    }

    async fn run_turn(
        &self,
        _context: DriverContext,
        _prompt: DriverPrompt,
        _sink: DriverEventSink,
        _cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        panic!("fixture driver panic")
    }
}

#[tokio::test]
async fn panicking_driver_still_fails_the_turn_and_frees_the_slot() {
    let (root, store, mut supervisor, workspace) = control_fixture("todex-driver-panic").await;
    replace_driver(&mut supervisor, ProviderKind::ClaudeCode, |real| {
        Arc::new(PanickingDriver(real))
    });
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    let failed = history
        .iter()
        .filter(|event| event.event_type == "turn.failed")
        .collect::<Vec<_>>();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].payload["turnId"], turn_id);
    assert_eq!(failed[0].payload["code"], "PROVIDER_PANIC");
    assert!(failed[0].payload["message"]
        .as_str()
        .unwrap()
        .contains("fixture driver panic"));
    assert_eq!(
        store.get(&manifest.id).await.unwrap().status,
        ConversationStatus::Failed
    );
    assert!(store
        .provider_state(&manifest.id)
        .await
        .unwrap()
        .last_error
        .unwrap()
        .contains("fixture driver panic"));
    fs::remove_dir_all(root).unwrap();
}

fn turn_events(history: &[ConversationEvent], turn_id: &str) -> Vec<(String, Value)> {
    history
        .iter()
        .filter(|event| event.event_type.starts_with("turn.") && event.payload["turnId"] == turn_id)
        .map(|event| (event.event_type.clone(), event.payload.clone()))
        .collect()
}

#[tokio::test]
async fn silent_provider_is_stopped_by_the_idle_watchdog() {
    let (root, store, mut supervisor, workspace) = control_fixture("todex-idle-watchdog").await;
    supervisor.provider_idle_timeout = Some(Duration::from_millis(300));
    fs::write(root.join("silent-turn"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let events = turn_events(
        &store.complete_history(&manifest.id).await.unwrap(),
        &turn_id,
    );
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1].0, "turn.failed");
    assert_eq!(events[1].1["code"], "PROVIDER_IDLE_TIMEOUT");
    assert_eq!(
        store.get(&manifest.id).await.unwrap().status,
        ConversationStatus::Failed
    );
    fs::remove_dir_all(root).unwrap();
}

/// Emits a provider event every 50 ms for half a second, then completes.
struct ChattyDriver(Arc<dyn ProviderDriver>);

#[async_trait::async_trait]
impl ProviderDriver for ChattyDriver {
    fn descriptor(&self) -> ProviderDescriptor {
        self.0.descriptor()
    }

    async fn run_turn(
        &self,
        _context: DriverContext,
        _prompt: DriverPrompt,
        sink: DriverEventSink,
        _cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        for index in 0..10 {
            sleep(Duration::from_millis(50)).await;
            sink.emit("provider.event", json!({ "index": index }))
                .await?;
        }
        Ok(DriverTurnResult {
            native_session_id: None,
            stop_reason: "end_turn".to_owned(),
            cancelled: false,
        })
    }
}

/// Waits on a permission dialog until the turn is cancelled.
struct PermissionWaitingDriver(Arc<dyn ProviderDriver>);

#[async_trait::async_trait]
impl ProviderDriver for PermissionWaitingDriver {
    fn descriptor(&self) -> ProviderDescriptor {
        self.0.descriptor()
    }

    async fn run_turn(
        &self,
        _context: DriverContext,
        _prompt: DriverPrompt,
        sink: DriverEventSink,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<DriverTurnResult, AppError> {
        sink.request_permission(
            "fixture-request".to_owned(),
            "tool",
            "Run fixture tool",
            json!({}),
            Value::Null,
            &mut cancel,
        )
        .await?;
        Err(AppError::Conflict(
            "permission should not resolve".to_owned(),
        ))
    }
}

#[tokio::test]
async fn idle_watchdog_spares_active_providers_and_pending_permissions() {
    let (root, store, mut supervisor, workspace) =
        control_fixture("todex-idle-watchdog-spared").await;
    supervisor.provider_idle_timeout = Some(Duration::from_millis(400));
    replace_driver(&mut supervisor, ProviderKind::ClaudeCode, |real| {
        Arc::new(ChattyDriver(real))
    });
    replace_driver(&mut supervisor, ProviderKind::Pi, |real| {
        Arc::new(PermissionWaitingDriver(real))
    });
    let chatty = supervisor
        .create(ProviderKind::ClaudeCode, workspace.clone(), None, None)
        .await
        .unwrap();
    let waiting = supervisor
        .create(ProviderKind::Pi, workspace, None, None)
        .await
        .unwrap();
    let chatty_turn = supervisor
        .prompt(&chatty.id, "hello".to_owned(), None)
        .await
        .unwrap();
    let waiting_turn = supervisor
        .prompt(&waiting.id, "hello".to_owned(), None)
        .await
        .unwrap();

    let started = Instant::now();
    let events = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let events = turn_events(
                &store.complete_history(&chatty.id).await.unwrap(),
                &chatty_turn,
            );
            if events.len() > 1 {
                return events;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(events[1].0, "turn.completed", "{events:?}");
    // The dialog has now been open for several idle windows.
    sleep(Duration::from_millis(1200).saturating_sub(started.elapsed())).await;
    let events = turn_events(
        &store.complete_history(&waiting.id).await.unwrap(),
        &waiting_turn,
    );
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        store.get(&waiting.id).await.unwrap().status,
        ConversationStatus::WaitingPermission
    );

    supervisor.cancel(&waiting.id).await.unwrap();
    wait_until_idle(&supervisor).await;
    let events = turn_events(
        &store.complete_history(&waiting.id).await.unwrap(),
        &waiting_turn,
    );
    assert_eq!(events.last().unwrap().0, "turn.cancelled", "{events:?}");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn terminal_event_retries_follow_the_backoff_and_report_the_last_error() {
    let delays = [Duration::from_millis(1), Duration::from_millis(2)];
    let mut attempts = Vec::new();
    let recovered = retry_with_backoff(&delays, |attempt| {
        attempts.push(attempt);
        async move {
            if attempt < 2 {
                Err(AppError::Conflict(format!("attempt {attempt}")))
            } else {
                Ok(())
            }
        }
    })
    .await;
    assert!(recovered.is_ok());
    assert_eq!(attempts, [0, 1, 2]);

    let mut calls = 0;
    let exhausted = retry_with_backoff(&delays, |attempt| {
        calls += 1;
        async move { Err(AppError::Conflict(format!("attempt {attempt}"))) }
    })
    .await;
    assert_eq!(calls, delays.len() + 1);
    assert!(matches!(exhausted, Err(AppError::Conflict(message)) if message == "attempt 2"));
    assert_eq!(TERMINAL_EVENT_RETRY_DELAYS.len(), 3);
}

#[tokio::test]
async fn unparseable_provider_lines_are_reported_without_failing_the_turn() {
    let (root, store, supervisor, workspace) = control_fixture("todex-noisy-stdout").await;
    fs::write(root.join("noisy-stdout"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed" && event.payload["turnId"] == turn_id));
    let reports = history
        .iter()
        .filter(|event| event.event_type == "provider.event" && event.payload.get("kind").is_some())
        .map(|event| &event.payload)
        .collect::<Vec<_>>();
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert_eq!(reports[0]["kind"], "invalid_line");
    assert_eq!(reports[0]["preview"], "provider banner: not json");
    assert_eq!(reports[0]["turnId"], turn_id);
    assert_eq!(reports[1]["kind"], "oversized_line");
    assert_eq!(reports[1]["bytes"], 4_194_400);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn an_oversized_tool_result_is_truncated_and_the_turn_completes() {
    let (root, store, supervisor, workspace) = control_fixture("todex-big-tool-result").await;
    fs::write(root.join("big-tool-result"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed" && event.payload["turnId"] == turn_id));
    let tool = history
        .iter()
        .find(|event| event.event_type == "tool.completed")
        .expect("the tool result is stored");
    let stored = serde_json::to_vec(&tool.payload).unwrap().len();
    assert!(
        stored <= crate::conversation::MAX_EVENT_PAYLOAD_BYTES,
        "{stored}"
    );
    // The output keeps its head and tail (docs/API.md, `tool.completed`).
    let original = tool.payload["truncated"]["originalBytes"]
        .as_u64()
        .expect("the original output size is recorded");
    assert!(original > 256 * 1024, "{original}");
    assert!(stored < 300 * 1024, "{stored}");
    assert!(serde_json::to_string(&tool.payload)
        .unwrap()
        .contains("bytes of tool output truncated]"));
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_pending_permission_keeps_the_claude_stream_draining() {
    let (root, store, supervisor, workspace) =
        control_fixture("todex-claude-permission-drain").await;
    fs::write(root.join("permission-drain"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();

    // The fixture writes the marker frame after requesting the tool
    // permission and only reads the control_response afterwards, so the
    // marker reaching the journal while the prompt is still open proves
    // the read loop kept draining stdout instead of blocking on it.
    let request = wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "permission.requested"
    })
    .await;
    wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "provider.event" && event.payload["providerMethod"] == "fixture_marker"
    })
    .await;
    assert!(supervisor.permissions.has_pending(&manifest.id));

    supervisor
        .resolve_permission(
            &manifest.id,
            request.payload["permissionId"].as_str().unwrap(),
            PermissionDecision {
                outcome: PermissionOutcome::AllowOnce,
                option_id: Some("allow_once".to_owned()),
                data: None,
            },
        )
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed" && event.payload["turnId"] == turn_id));
    let position = |predicate: &dyn Fn(&ConversationEvent) -> bool| {
        history.iter().position(predicate).unwrap()
    };
    let drained = position(&|event| {
        event.event_type == "provider.event" && event.payload["providerMethod"] == "fixture_marker"
    });
    let resolved = position(&|event| event.event_type == "permission.resolved");
    // The prompt task may emit `permission.requested` after the marker —
    // what matters is the marker was drained before the decision.
    assert!(drained < resolved, "{history:?}");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn claude_without_auto_mode_continues_as_ask_and_reports_it() {
    let (root, store, supervisor, workspace) =
        control_fixture("todex-claude-auto-unavailable").await;
    fs::write(root.join("auto-unavailable"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    // Claude's default permission mode is `auto`.
    let turn_id = supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    let request = wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "permission.requested"
    })
    .await;
    supervisor
        .resolve_permission(
            &manifest.id,
            request.payload["permissionId"].as_str().unwrap(),
            PermissionDecision {
                outcome: PermissionOutcome::AllowOnce,
                option_id: Some("allow_once".to_owned()),
                data: None,
            },
        )
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    let event = history
        .iter()
        .find(|event| {
            event.event_type == "provider.event"
                && event.payload["providerMethod"] == "auto_mode_unavailable"
        })
        .unwrap_or_else(|| panic!("{history:?}"));
    assert_eq!(
        event.payload,
        json!({
            "provider": "claude-code",
            "providerMethod": "auto_mode_unavailable",
            "metadata": {
                "requestedMode": "auto",
                "activeMode": "ask",
                "model": "claude-haiku-fixture",
                "reason": "Claude Code did not enable auto mode for this model or account",
                "cause": "unavailable",
                "settingsSource": null,
            },
            "turnId": turn_id,
        })
    );
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.completed"
                && event.payload["turnId"] == turn_id),
        "{history:?}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn claude_reporting_another_permission_mode_fails_the_turn() {
    let (root, store, supervisor, workspace) = control_fixture("todex-claude-mode-mismatch").await;
    fs::write(root.join("mode-mismatch"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(
        history.iter().any(|event| event.event_type == "turn.failed"
            && event
                .payload
                .to_string()
                .contains("did not activate requested permission mode")),
        "{history:?}"
    );
    assert!(!history
        .iter()
        .any(|event| event.payload["providerMethod"] == "auto_mode_unavailable"));
    fs::remove_dir_all(root).unwrap();
}

/// Runs one Claude turn in `mode` against the `mode-settings` fixture
/// (see `write_provider_fixture`) and returns the history and stdin.
async fn claude_mode_settings_turn(
    label: &str,
    marker: &str,
    mode: &str,
) -> (Vec<ConversationEvent>, String) {
    let (root, store, supervisor, workspace) = control_fixture(label).await;
    fs::write(root.join("mode-settings"), marker).unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    supervisor
        .prompt_owned(
            "local",
            &manifest.id,
            ConversationPrompt {
                client_request_id: None,
                text: "hello".to_owned(),
                model: None,
                reasoning_effort: None,
                skills: Vec::new(),
                content: Vec::new(),
                permission_mode: Some(mode.to_owned()),
                work_mode: None,
                permission_profile: None,
                sandbox_mode: None,
                approval_policy: None,
                after_plan: None,
                replan: None,
            },
        )
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    let stdin = fs::read_to_string(root.join("stdin.log")).unwrap_or_default();
    fs::remove_dir_all(root).unwrap();
    (history, stdin)
}

fn plan_prompt(work_mode: Option<&str>) -> ConversationPrompt {
    ConversationPrompt {
        client_request_id: None,
        text: "make a plan".to_owned(),
        model: Some("claude-fable-5-2".to_owned()),
        reasoning_effort: Some("high".to_owned()),
        skills: Vec::new(),
        content: Vec::new(),
        permission_mode: Some("ask".to_owned()),
        work_mode: work_mode.map(str::to_owned),
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: Some(super::super::types::AfterPlan {
            model: "claude-opus-5-5".to_owned(),
            reasoning_effort: Some("medium".to_owned()),
            permission_mode: "auto".to_owned(),
        }),
        replan: None,
    }
}

/// Runs a Plan-mode Claude turn with `afterPlan` against the
/// `plan-handoff` fixture (`behavior` is its marker), answers the
/// ExitPlanMode approval with `outcome`, and returns the history and the
/// lines Claude read.
async fn plan_handoff_turn(
    label: &str,
    behavior: &str,
    outcome: PermissionOutcome,
) -> (Vec<ConversationEvent>, Vec<String>) {
    let (root, store, supervisor, workspace) = control_fixture(label).await;
    fs::write(root.join("plan-handoff"), behavior).unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    supervisor
        .prompt_owned("local", &manifest.id, plan_prompt(Some("plan")))
        .await
        .unwrap();
    let request = wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "permission.requested"
    })
    .await;
    // Claude's plan is asked as a plan review carrying the plan text.
    assert_eq!(request.payload["kind"], "plan");
    assert_eq!(request.payload["details"]["plan"], "do it");
    let (option, data) = match outcome {
        PermissionOutcome::AllowOnce => ("approve", None),
        _ => (
            "request_changes",
            Some(json!({ "feedback": "split step two" })),
        ),
    };
    supervisor
        .resolve_permission(
            &manifest.id,
            request.payload["permissionId"].as_str().unwrap(),
            PermissionDecision {
                outcome,
                option_id: Some(option.to_owned()),
                data,
            },
        )
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    let stdin = fs::read_to_string(root.join("stdin.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    fs::remove_dir_all(root).unwrap();
    (history, stdin)
}

fn line_with(lines: &[String], needle: &str) -> usize {
    lines
        .iter()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{needle} not in {lines:#?}"))
}

#[tokio::test]
async fn an_approved_plan_switches_claude_to_the_execute_settings_before_the_approval() {
    let (history, stdin) = plan_handoff_turn(
        "todex-claude-plan-handoff",
        "ok",
        PermissionOutcome::AllowOnce,
    )
    .await;
    let model = line_with(&stdin, r#""subtype":"set_model","#);
    let mode = line_with(&stdin, r#""subtype":"set_permission_mode","#);
    let effort = line_with(&stdin, r#""subtype":"apply_flag_settings","#);
    let allow = line_with(&stdin, r#""behavior":"allow""#);
    assert!(
        model < mode && mode < effort && effort < allow,
        "{stdin:#?}"
    );
    assert!(stdin[model].contains(r#""model":"claude-opus-5-5""#));
    assert!(stdin[mode].contains(r#""mode":"auto""#));
    assert!(stdin[effort].contains(r#""settings":{"effortLevel":"medium"}"#));
    let events = provider_events(&history, "plan_handoff");
    assert_eq!(events.len(), 1, "{history:?}");
    assert_eq!(
        events[0].payload["metadata"],
        json!({
            "workMode": "implement",
            "model": "claude-opus-5-5",
            "reasoningEffort": "medium",
            "permissionMode": "auto",
            "applied": "now",
            "reason": "Plan approved; Claude Code continues this turn with the execute model and permission mode.",
        })
    );
    assert!(events[0].payload["turnId"].is_string());
    // Claude reporting `auto` after the switch is what was asked for.
    assert!(provider_events(&history, "auto_mode_unavailable").is_empty());
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.completed"),
        "{history:?}"
    );
}

/// An implement Claude prompt carrying `replan` (unless `with_replan` is
/// false), as the execute phase of a smart conversation sends it.
fn execute_prompt(with_replan: bool) -> ConversationPrompt {
    ConversationPrompt {
        client_request_id: None,
        text: "next task".to_owned(),
        model: Some("claude-opus-5-5".to_owned()),
        reasoning_effort: Some("medium".to_owned()),
        skills: Vec::new(),
        content: Vec::new(),
        permission_mode: Some("auto".to_owned()),
        work_mode: Some("implement".to_owned()),
        permission_profile: None,
        sandbox_mode: None,
        approval_policy: None,
        after_plan: None,
        replan: with_replan.then(|| super::super::types::Replan {
            model: "claude-fable-5-2".to_owned(),
            reasoning_effort: Some("high".to_owned()),
        }),
    }
}

/// Runs an implement Claude turn against the `replan` fixture
/// (`behavior` is its marker), approving the plan review it may raise,
/// and returns the history and the lines Claude read.
async fn replan_turn(
    label: &str,
    behavior: &str,
    with_replan: bool,
) -> (Vec<ConversationEvent>, Vec<String>) {
    let (root, store, supervisor, workspace) = control_fixture(label).await;
    fs::write(root.join("replan"), behavior).unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    supervisor
        .prompt_owned("local", &manifest.id, execute_prompt(with_replan))
        .await
        .unwrap();
    if behavior == "exit" {
        let request = wait_for_journal_event(&store, &manifest.id, |event| {
            event.event_type == "permission.requested"
        })
        .await;
        assert_eq!(request.payload["kind"], "plan");
        supervisor
            .resolve_permission(
                &manifest.id,
                request.payload["permissionId"].as_str().unwrap(),
                PermissionDecision {
                    outcome: PermissionOutcome::AllowOnce,
                    option_id: Some("approve".to_owned()),
                    data: None,
                },
            )
            .await
            .unwrap();
    }
    wait_until_idle(&supervisor).await;
    let history = store.complete_history(&manifest.id).await.unwrap();
    let stdin = fs::read_to_string(root.join("stdin.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    fs::remove_dir_all(root).unwrap();
    (history, stdin)
}

#[tokio::test]
async fn claude_entering_plan_mode_switches_to_the_plan_model() {
    let (history, stdin) = replan_turn("todex-claude-replan", "stay", true).await;
    let model = line_with(&stdin, r#""subtype":"set_model","#);
    let effort = line_with(&stdin, r#""subtype":"apply_flag_settings","#);
    assert!(model < effort, "{stdin:#?}");
    assert!(stdin[model].contains(r#""model":"claude-fable-5-2""#));
    assert!(stdin[effort].contains(r#""settings":{"effortLevel":"high"}"#));
    // Claude already runs in Plan mode: its permission mode stays.
    assert!(
        !stdin
            .iter()
            .any(|line| line.contains("set_permission_mode")),
        "{stdin:#?}"
    );
    let events = provider_events(&history, "plan_reentered");
    assert_eq!(events.len(), 1, "{history:?}");
    assert_eq!(
        events[0].payload["metadata"],
        json!({
            "workMode": "plan",
            "model": "claude-fable-5-2",
            "reasoningEffort": "high",
        })
    );
    assert!(provider_events(&history, "plan_handoff").is_empty());
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed"));
}

#[tokio::test]
async fn approving_a_plan_claude_reentered_hands_back_to_the_execute_settings() {
    let (history, stdin) = replan_turn("todex-claude-replan-exit", "exit", true).await;
    let plan_model = line_with(&stdin, r#""model":"claude-fable-5-2""#);
    let execute_model = line_with(&stdin, r#""model":"claude-opus-5-5""#);
    let mode = line_with(&stdin, r#""subtype":"set_permission_mode","#);
    let allow = line_with(&stdin, r#""behavior":"allow""#);
    assert!(
        plan_model < execute_model && execute_model < mode && mode < allow,
        "{stdin:#?}"
    );
    assert!(stdin[mode].contains(r#""mode":"auto""#));
    assert_eq!(provider_events(&history, "plan_reentered").len(), 1);
    let handoff = provider_events(&history, "plan_handoff");
    assert_eq!(handoff.len(), 1, "{history:?}");
    assert_eq!(handoff[0].payload["metadata"]["model"], "claude-opus-5-5");
    assert_eq!(handoff[0].payload["metadata"]["reasoningEffort"], "medium");
    assert_eq!(handoff[0].payload["metadata"]["permissionMode"], "auto");
    assert_eq!(handoff[0].payload["metadata"]["applied"], "now");
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed"));
}

#[tokio::test]
async fn plan_mode_without_replan_switches_nothing() {
    let (history, stdin) = replan_turn("todex-claude-replan-none", "none", false).await;
    assert!(
        !stdin.iter().any(|line| line.contains("todex-handoff")),
        "{stdin:#?}"
    );
    assert!(provider_events(&history, "plan_reentered").is_empty());
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed"));
}

#[tokio::test]
async fn replan_needs_a_claude_prompt_in_implement_mode() {
    let (root, _store, supervisor, workspace) = control_fixture("todex-replan-validation").await;
    let claude = supervisor
        .create(ProviderKind::ClaudeCode, workspace.clone(), None, None)
        .await
        .unwrap();
    let reject = |result: Result<String, AppError>, needle: &str| match result {
        Err(AppError::InvalidRequest(message)) => {
            assert!(message.contains(needle), "{message}")
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    };
    let mut in_plan = execute_prompt(true);
    in_plan.work_mode = Some("plan".to_owned());
    reject(
        supervisor.prompt_owned("local", &claude.id, in_plan).await,
        "workMode implement",
    );
    let mut empty_model = execute_prompt(true);
    empty_model.replan.as_mut().unwrap().model = " ".to_owned();
    reject(
        supervisor
            .prompt_owned("local", &claude.id, empty_model)
            .await,
        "replan.model",
    );
    let codex = supervisor
        .create(ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    let mut codex_prompt = execute_prompt(true);
    codex_prompt.permission_mode = None;
    codex_prompt.model = None;
    codex_prompt.reasoning_effort = None;
    reject(
        supervisor
            .prompt_owned("local", &codex.id, codex_prompt)
            .await,
        "only supported for claude-code",
    );
    assert!(!supervisor.has_active_turns());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_rejected_plan_switches_nothing() {
    let (history, stdin) = plan_handoff_turn(
        "todex-claude-plan-rejected",
        "ok",
        PermissionOutcome::RejectOnce,
    )
    .await;
    assert!(
        !stdin.iter().any(|line| line.contains("todex-handoff")),
        "{stdin:#?}"
    );
    let deny = &stdin[line_with(&stdin, r#""behavior":"deny""#)];
    // The requested changes reach Claude with the denial.
    assert!(deny.contains("split step two"), "{deny}");
    assert!(provider_events(&history, "plan_handoff").is_empty());
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed"));
}

#[tokio::test]
async fn a_refused_switch_still_approves_the_plan_and_applies_next_turn() {
    let (history, stdin) = plan_handoff_turn(
        "todex-claude-plan-refused",
        "fail-model",
        PermissionOutcome::AllowOnce,
    )
    .await;
    let model = line_with(&stdin, r#""subtype":"set_model","#);
    let allow = line_with(&stdin, r#""behavior":"allow""#);
    assert!(model < allow, "{stdin:#?}");
    let events = provider_events(&history, "plan_handoff");
    assert_eq!(events.len(), 1, "{history:?}");
    let metadata = &events[0].payload["metadata"];
    assert_eq!(metadata["applied"], "next_turn");
    assert_eq!(metadata["permissionMode"], "auto");
    assert!(
        metadata["reason"]
            .as_str()
            .unwrap()
            .contains("model not available"),
        "{metadata}"
    );
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed"));
}

#[tokio::test]
async fn after_plan_needs_a_supported_provider_in_plan_mode() {
    let (root, _store, supervisor, workspace) =
        control_fixture("todex-after-plan-validation").await;
    let claude = supervisor
        .create(ProviderKind::ClaudeCode, workspace.clone(), None, None)
        .await
        .unwrap();
    let reject = |result: Result<String, AppError>, needle: &str| match result {
        Err(AppError::InvalidRequest(message)) => {
            assert!(message.contains(needle), "{message}")
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    };
    reject(
        supervisor
            .prompt_owned("local", &claude.id, plan_prompt(None))
            .await,
        "workMode plan",
    );
    let mut empty_model = plan_prompt(Some("plan"));
    empty_model.after_plan.as_mut().unwrap().model = " ".to_owned();
    reject(
        supervisor
            .prompt_owned("local", &claude.id, empty_model)
            .await,
        "afterPlan.model",
    );
    let mut bad_mode = plan_prompt(Some("plan"));
    bad_mode.after_plan.as_mut().unwrap().permission_mode = "bypassPermissions".to_owned();
    reject(
        supervisor.prompt_owned("local", &claude.id, bad_mode).await,
        "afterPlan.permissionMode",
    );
    let codex = supervisor
        .create(ProviderKind::Codex, workspace.clone(), None, None)
        .await
        .unwrap();
    let mut codex_prompt = plan_prompt(Some("plan"));
    codex_prompt.model = None;
    codex_prompt.reasoning_effort = None;
    reject(
        supervisor
            .prompt_owned("local", &codex.id, codex_prompt)
            .await,
        "claude-code",
    );
    // Pi hands off as well, into the only permission mode it has.
    let pi = supervisor
        .create(ProviderKind::Pi, workspace, None, None)
        .await
        .unwrap();
    let mut pi_prompt = plan_prompt(Some("plan"));
    pi_prompt.permission_mode = Some("full-access".to_owned());
    reject(
        supervisor.prompt_owned("local", &pi.id, pi_prompt).await,
        "afterPlan.permissionMode must be one of full-access",
    );
    assert!(!supervisor.has_active_turns());
    fs::remove_dir_all(root).unwrap();
}

fn provider_events<'a>(
    history: &'a [ConversationEvent],
    method: &str,
) -> Vec<&'a ConversationEvent> {
    history
        .iter()
        .filter(|event| {
            event.event_type == "provider.event" && event.payload["providerMethod"] == method
        })
        .collect()
}

#[tokio::test]
async fn claude_refusing_full_access_names_the_settings_layer_and_fails() {
    let (history, stdin) = claude_mode_settings_turn(
        "todex-claude-bypass-refused",
        "auto auto - projectSettings",
        "full-access",
    )
    .await;
    let reason = "Claude Code settings (projectSettings) disable full access (permissions.disableBypassPermissionsMode). Turn that setting off in CLI settings to use full access.";
    let events = provider_events(&history, "bypass_mode_disabled");
    assert_eq!(events.len(), 1, "{history:?}");
    assert_eq!(
        events[0].payload["metadata"],
        json!({
            "requestedMode": "full-access",
            "reportedMode": "auto",
            "settingsSource": "projectSettings",
            "reason": reason,
        })
    );
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.failed"
                && event.payload.to_string().contains(reason)),
        "{history:?}"
    );
    // Never downgraded: the prompt does not reach the model at all.
    assert!(stdin.contains(r#""subtype":"get_settings""#), "{stdin}");
    assert!(!stdin.contains(r#""type":"user""#), "{stdin}");
    assert!(provider_events(&history, "auto_mode_unavailable").is_empty());
}

#[tokio::test]
async fn claude_auto_disabled_by_settings_continues_in_the_mode_it_fell_back_to() {
    let (history, _) = claude_mode_settings_turn(
        "todex-claude-auto-settings",
        "acceptEdits acceptEdits - localSettings",
        "auto",
    )
    .await;
    let events = provider_events(&history, "auto_mode_unavailable");
    assert_eq!(events.len(), 1, "{history:?}");
    assert_eq!(
        events[0].payload["metadata"],
        json!({
            "requestedMode": "auto",
            "activeMode": "accept-edits",
            "model": "claude-fixture",
            "reason": "Claude Code settings (localSettings) disable auto mode (permissions.disableAutoMode)",
            "cause": "settings",
            "settingsSource": "localSettings",
        })
    );
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.completed"),
        "{history:?}"
    );
}

#[tokio::test]
async fn claude_dropping_auto_mid_turn_reports_it_once_with_its_settings_layer() {
    let (history, stdin) = claude_mode_settings_turn(
        "todex-claude-auto-status",
        "auto auto default policySettings",
        "auto",
    )
    .await;
    let events = provider_events(&history, "auto_mode_unavailable");
    assert_eq!(events.len(), 1, "{history:?}");
    assert_eq!(events[0].payload["metadata"]["activeMode"], "ask");
    assert_eq!(events[0].payload["metadata"]["cause"], "settings");
    assert_eq!(
        events[0].payload["metadata"]["settingsSource"],
        "policySettings"
    );
    assert_eq!(stdin.matches(r#""subtype":"get_settings""#).count(), 1);
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.completed"),
        "{history:?}"
    );
}

#[tokio::test]
async fn claude_auto_disabled_into_plan_fails_the_turn_naming_the_layer() {
    let (history, _) =
        claude_mode_settings_turn("todex-claude-auto-plan", "plan plan - userSettings", "auto")
            .await;
    assert!(
        history.iter().any(|event| event.event_type == "turn.failed"
            && event.payload.to_string().contains(
                "Claude Code settings (userSettings) disable auto mode (permissions.disableAutoMode) and it fell back to 'plan'"
            )),
        "{history:?}"
    );
    assert!(provider_events(&history, "auto_mode_unavailable").is_empty());
}

#[tokio::test]
async fn a_late_idle_ends_the_turn_on_the_result_it_found() {
    let (root, store, supervisor, workspace) = control_fixture("todex-claude-late-idle").await;
    fs::write(root.join("late-idle"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "answer it".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.completed"
                && event.payload["turnId"] == turn_id),
        "{history:?}"
    );
    assert!(
        history
            .iter()
            .any(|event| event.payload.to_string().contains("answered before idle")),
        "{history:?}"
    );
    // `idle` ended the turn: the `result` it followed was still there to
    // end on, even though a background task was outstanding when it came.
    assert!(
        !history
            .iter()
            .any(|event| event.payload.to_string().contains("idle_timeout")),
        "{history:?}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn an_idle_without_a_result_fails_the_turn_instead_of_hanging() {
    let (root, store, supervisor, workspace) =
        control_fixture("todex-claude-idle-without-result").await;
    fs::write(root.join("idle-without-result"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "answer it".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    let failed = history
        .iter()
        .find(|event| event.event_type == "turn.failed")
        .unwrap_or_else(|| panic!("{history:?}"));
    assert_eq!(failed.payload["turnId"], turn_id);
    assert_eq!(failed.payload["code"], "PROVIDER_UNAVAILABLE");
    let message = failed.payload["message"].as_str().unwrap();
    assert!(message.contains("idle without a result"), "{message}");
    assert!(message.contains("1 output line(s) over 4 MiB"), "{message}");
    let anomaly = history
        .iter()
        .find(|event| event.payload["providerMethod"] == "stream_anomaly")
        .unwrap_or_else(|| panic!("{history:?}"));
    assert_eq!(anomaly.payload["metadata"]["oversizedLines"], 1);
    assert_eq!(anomaly.payload["metadata"]["invalidLines"], 0);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn an_idle_after_a_zero_turn_resend_does_not_fail_the_turn() {
    let (root, store, supervisor, workspace) = control_fixture("todex-claude-zero-turn-idle").await;
    fs::write(root.join("zero-turn-idle"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "answer it".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.completed"
                && event.payload["turnId"] == turn_id),
        "{history:?}"
    );
    let stdin = fs::read_to_string(root.join("stdin.log")).unwrap();
    assert_eq!(stdin.matches("answer it").count(), 2, "{stdin}");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_main_thread_tool_whose_result_was_dropped_ends_failed() {
    let (root, store, supervisor, workspace) =
        control_fixture("todex-claude-dropped-tool-result").await;
    fs::write(root.join("dropped-tool-result"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "run it".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.completed"
                && event.payload["turnId"] == turn_id),
        "{history:?}"
    );
    let closed = history
        .iter()
        .filter(|event| event.event_type == "tool.completed")
        .collect::<Vec<_>>();
    assert_eq!(closed.len(), 1, "{closed:?}");
    let tool = &closed[0].payload;
    assert_eq!(tool["toolCallId"], "toolu_lost");
    assert_eq!(tool["toolName"], "Bash");
    assert_eq!(tool["isError"], true);
    assert!(
        tool["result"]
            .as_str()
            .unwrap()
            .contains("1 output line(s) over 4 MiB"),
        "{tool}"
    );
    // The anomaly summary comes once, after the closed tool.
    let anomalies = history
        .iter()
        .filter(|event| event.payload["providerMethod"] == "stream_anomaly")
        .collect::<Vec<_>>();
    assert_eq!(anomalies.len(), 1, "{anomalies:?}");
    assert_eq!(anomalies[0].payload["metadata"]["oversizedLines"], 1);
    assert!(anomalies[0].sequence > closed[0].sequence);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_stalled_follow_up_is_not_ended_on_the_earlier_result() {
    let (root, store, supervisor, workspace) = control_fixture("todex-claude-followup-stall").await;
    fs::write(root.join("followup-stall"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "answer it".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    let completed = history
        .iter()
        .position(|event| {
            event.event_type == "turn.completed" && event.payload["turnId"] == turn_id
        })
        .unwrap_or_else(|| panic!("{history:?}"));
    // The follow-up's output after the stall belongs to the same turn.
    let resumed = history
        .iter()
        .position(|event| event.payload.to_string().contains("follow-up resumed"))
        .unwrap_or_else(|| panic!("{history:?}"));
    assert!(resumed < completed, "{history:?}");
    // `idle` ended the turn, not the silence after the first `result`.
    assert!(
        !history
            .iter()
            .any(|event| event.payload.to_string().contains("idle_timeout")),
        "{history:?}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_result_whose_idle_never_comes_still_ends_the_turn() {
    let (root, store, supervisor, workspace) = control_fixture("todex-claude-withheld-idle").await;
    fs::write(root.join("withheld-idle"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "answer it".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.completed"
                && event.payload["turnId"] == turn_id),
        "{history:?}"
    );
    assert!(
        history
            .iter()
            .any(|event| event.payload.to_string().contains("answered without idle")),
        "{history:?}"
    );
    // Ending on the answer it gave is not a failure of the turn.
    assert!(
        !history
            .iter()
            .any(|event| event.event_type == "turn.failed"),
        "{history:?}"
    );
    // The cause is journalled while the task is still counted live.
    assert!(
        history
            .iter()
            .any(|event| event.payload.to_string().contains("idle_timeout")),
        "{history:?}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_late_task_notification_keeps_the_claude_turn_open() {
    let (root, store, supervisor, workspace) =
        control_fixture("todex-claude-late-notification").await;
    fs::write(root.join("late-notification"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "plan it".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed" && event.payload["turnId"] == turn_id));
    // The last task finished before the `result` that emptied the set;
    // its hand-back is answered only by the follow-up invocation.
    assert!(
        history
            .iter()
            .any(|event| event.payload.to_string().contains("fixture hand-back")),
        "{history:?}"
    );
    // The zero-turn invocation came after the prompt was answered, so the
    // prompt is not resent.
    let stdin = fs::read_to_string(root.join("stdin.log")).unwrap();
    assert_eq!(stdin.matches("plan it").count(), 1, "{stdin}");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn work_claude_starts_after_its_turn_is_journalled_as_a_provider_turn() {
    let (root, store, supervisor, workspace) = control_fixture("todex-claude-own-work").await;
    fs::write(root.join("own-work-after-idle"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let user_turn = supervisor
        .prompt(&manifest.id, "start it".to_owned(), None)
        .await
        .unwrap();
    let started = wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "turn.started" && event.payload["trigger"] == "provider"
    })
    .await;
    let provider_turn = started.payload["turnId"].as_str().unwrap().to_owned();
    assert_ne!(provider_turn, user_turn);
    assert_eq!(started.payload["triggerDetail"]["kind"], "background_task");
    assert_eq!(started.payload["triggerDetail"]["taskIds"], json!(["b74"]));
    assert_eq!(
        started.payload["triggerDetail"]["summary"],
        "Background command done (exit code 0)"
    );
    assert_eq!(
        started.payload["effectivePermissions"],
        supervisor_effective_permissions(&store, &manifest.id, &user_turn).await
    );
    wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "turn.completed" && event.payload["turnId"] == provider_turn
    })
    .await;
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    let of_turn = |turn: &str| {
        history
            .iter()
            .filter(|event| event.payload["turnId"] == turn)
            .map(|event| (event.event_type.clone(), event.payload.to_string()))
            .collect::<Vec<_>>()
    };
    let provider_events = of_turn(&provider_turn);
    assert!(
        provider_events
            .iter()
            .any(|(_, payload)| payload.contains("background done")),
        "{provider_events:?}"
    );
    // No user message opens it.
    assert!(!provider_events
        .iter()
        .any(|(event_type, _)| event_type == "message.created"));
    assert!(!of_turn(&user_turn)
        .iter()
        .any(|(_, payload)| payload.contains("background done")));

    // The same process answers the next prompt.
    let next = supervisor
        .prompt(&manifest.id, "and now".to_owned(), None)
        .await
        .unwrap();
    wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "turn.completed" && event.payload["turnId"] == next
    })
    .await;
    let stdin = fs::read_to_string(root.join("stdin.log")).unwrap();
    assert_eq!(
        stdin.matches(r#""subtype":"initialize""#).count(),
        1,
        "{stdin}"
    );
    fs::remove_dir_all(root).unwrap();
}

async fn supervisor_effective_permissions(
    store: &ConversationStore,
    conversation_id: &str,
    turn_id: &str,
) -> Value {
    store
        .complete_history(conversation_id)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_type == "turn.started" && event.payload["turnId"] == turn_id)
        .unwrap()
        .payload["effectivePermissions"]
        .clone()
}

#[tokio::test]
async fn a_queued_peer_hand_back_keeps_the_claude_turn_open_until_idle() {
    let (root, store, supervisor, workspace) = control_fixture("todex-claude-peer-handback").await;
    fs::write(root.join("peer-handback"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "plan it".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.completed" && event.payload["turnId"] == turn_id));
    // Nothing was pending at the "waiting on the second" `result`; the
    // queued hand-back is answered only because the turn waits for idle.
    assert!(
        history
            .iter()
            .any(|event| event.payload.to_string().contains("fixture hand-back")),
        "{history:?}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn cancelling_a_turn_resolves_an_open_permission_prompt() {
    let (root, store, supervisor, workspace) =
        control_fixture("todex-claude-permission-cancel").await;
    fs::write(root.join("permission-drain"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    let request = wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "permission.requested"
    })
    .await;

    supervisor.cancel(&manifest.id).await.unwrap();
    wait_until_idle(&supervisor).await;
    // The detached prompt task is released by the closed cancel channel:
    // it withdraws the dialog and drops its now-undeliverable response.
    let resolved = wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "permission.resolved"
            && event.payload["permissionId"] == request.payload["permissionId"]
    })
    .await;
    assert_eq!(resolved.payload["outcome"], "cancelled");
    tokio::time::timeout(Duration::from_secs(5), async {
        while supervisor.permissions.has_pending(&manifest.id) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the pending permission is released when the turn ends");

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(history
        .iter()
        .any(|event| event.event_type == "turn.cancelled"));
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_permission_claude_withdraws_is_closed_and_never_answered() {
    let (root, store, supervisor, workspace) =
        control_fixture("todex-claude-permission-withdrawn").await;
    fs::write(root.join("permission-withdrawn"), "").unwrap();
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace, None, None)
        .await
        .unwrap();
    let turn_id = supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    let request = wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "permission.requested"
    })
    .await;
    fs::write(root.join("withdraw"), "").unwrap();
    let resolved = wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "permission.resolved"
            && event.payload["permissionId"] == request.payload["permissionId"]
    })
    .await;
    assert_eq!(resolved.payload["outcome"], "cancelled");
    wait_until_idle(&supervisor).await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(
        history
            .iter()
            .any(|event| event.event_type == "turn.completed"
                && event.payload["turnId"] == turn_id),
        "{history:?}"
    );
    assert!(!supervisor.permissions.has_pending(&manifest.id));
    let stdin = fs::read_to_string(root.join("stdin.log")).unwrap();
    assert!(!stdin.contains("perm-w"), "{stdin}");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_tool_mode_lasts_only_while_a_turn_runs() {
    let (root, store, supervisor, workspace) = control_fixture("todex-agent-tool-mode").await;
    let ssh = crate::ssh::tests::fixture("Host web\n").await;
    let agent_mcp = crate::agent_mcp::tests::registry(ssh.service.clone(), &root).await;
    let supervisor = supervisor.with_agent_mcp(agent_mcp.clone());
    let mode = |id: &str| agent_mcp.authorizer_state().mode(id);
    let manifest = supervisor
        .create(ProviderKind::ClaudeCode, workspace.clone(), None, None)
        .await
        .unwrap();

    // A turn that cannot start records nothing.
    let moved = root.join("moved-workspace");
    fs::rename(&workspace, &moved).unwrap();
    assert!(supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .is_err());
    assert_eq!(mode(&manifest.id), None);
    fs::rename(&moved, &workspace).unwrap();

    // Recorded while the turn runs (it waits on a permission here),
    // gone once it ends.
    fs::write(root.join("permission-drain"), "").unwrap();
    supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .unwrap();
    wait_for_journal_event(&store, &manifest.id, |event| {
        event.event_type == "permission.requested"
    })
    .await;
    assert!(mode(&manifest.id).is_some());
    supervisor.cancel(&manifest.id).await.unwrap();
    wait_until_idle(&supervisor).await;
    // No mode: side-effect tools ask (see `AuthorizerState::tool_mode`).
    assert_eq!(mode(&manifest.id), None);
    fs::remove_dir_all(root).unwrap();
}

/// Rewrites a manifest's status on disk, as a crash between the journal
/// append and the manifest write would leave it.
fn set_manifest_status(root: &Path, conversation_id: &str, status: &str) {
    let path = root
        .join("data/conversations")
        .join(conversation_id)
        .join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["status"] = json!(status);
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
}

#[tokio::test]
async fn restart_recovery_follows_the_journal_not_the_manifest_status() {
    let (root, store, supervisor, workspace) = control_fixture("todex-recover-journal").await;
    let open = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    store
        .append(&open.id, "turn.started", json!({ "turnId": "turn-open" }))
        .await
        .unwrap();
    set_manifest_status(&root, &open.id, "idle");
    let closed = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    for event_type in ["turn.started", "turn.completed"] {
        store
            .append(&closed.id, event_type, json!({ "turnId": "turn-closed" }))
            .await
            .unwrap();
    }
    set_manifest_status(&root, &closed.id, "running");
    let closed_events = store.complete_history(&closed.id).await.unwrap().len();

    supervisor.recover_all().await.unwrap();

    let history = store.complete_history(&open.id).await.unwrap();
    let interrupted = history
        .iter()
        .filter(|event| event.event_type == "conversation.interrupted")
        .collect::<Vec<_>>();
    assert_eq!(interrupted.len(), 1);
    assert_eq!(interrupted[0].payload["turnId"], "turn-open");
    assert_eq!(interrupted[0].payload["reason"], "daemon_restarted");
    assert_eq!(
        store.get(&open.id).await.unwrap().status,
        ConversationStatus::Interrupted
    );
    // The stale "running" manifest is rebuilt from the journal as idle and
    // no interruption is invented for a turn that already completed.
    assert_eq!(
        store.complete_history(&closed.id).await.unwrap().len(),
        closed_events
    );
    assert_eq!(
        store.get(&closed.id).await.unwrap().status,
        ConversationStatus::Idle
    );

    supervisor.recover_all().await.unwrap();
    assert_eq!(
        store.complete_history(&open.id).await.unwrap().len(),
        history.len()
    );
    fs::remove_dir_all(root).unwrap();
}

fn journal_path(root: &Path, conversation_id: &str) -> PathBuf {
    root.join("data/conversations")
        .join(conversation_id)
        .join("events.jsonl")
}

fn corrupt_copies(root: &Path, conversation_id: &str) -> usize {
    fs::read_dir(root.join("data/conversations").join(conversation_id))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("events.corrupt.")
        })
        .count()
}

/// Replace journal line `index` with bytes that do not parse.
fn corrupt_journal_line(root: &Path, conversation_id: &str, index: usize) -> Vec<u8> {
    let path = journal_path(root, conversation_id);
    let raw = fs::read_to_string(&path).unwrap();
    let mut lines = raw.lines().map(str::to_owned).collect::<Vec<_>>();
    lines[index] = "{\"torn".to_owned();
    let corrupt = format!("{}\n", lines.join("\n")).into_bytes();
    fs::write(&path, &corrupt).unwrap();
    corrupt
}

#[tokio::test]
async fn recover_all_leaves_settled_journals_to_their_first_read() {
    let (root, store, supervisor, workspace) = control_fixture("todex-recover-lazy").await;
    let mut ids = Vec::new();
    for (end, last) in [
        ("turn.completed", "turn.completed"),
        // Informational events after a finished turn (a provider's command
        // catalog, imported history) leave the conversation Idle.
        ("turn.completed", "provider.commands.updated"),
        ("turn.failed", "message.created"),
    ] {
        let manifest = store
            .create(ConversationManifest::new(
                ProviderKind::Codex,
                workspace.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        for event_type in ["message.created", "turn.started", end, last] {
            store
                .append(&manifest.id, event_type, json!({ "turnId": "t" }))
                .await
                .unwrap();
        }
        ids.push(manifest.id);
    }
    let (settled, settled_idle, unsettled) = (&ids[0], &ids[1], &ids[2]);
    let settled_bytes = corrupt_journal_line(&root, settled, 1);
    let settled_idle_bytes = corrupt_journal_line(&root, settled_idle, 1);
    corrupt_journal_line(&root, unsettled, 1);

    supervisor.recover_all().await.unwrap();

    // Idle with the manifest in step: startup never read the journal
    // body, whether the tail is terminal or merely informational, so the
    // damage is still there untouched.
    for (id, bytes) in [(settled, settled_bytes), (settled_idle, settled_idle_bytes)] {
        assert_eq!(fs::read(journal_path(&root, id)).unwrap(), bytes);
        assert_eq!(corrupt_copies(&root, id), 0);
        assert_eq!(
            store.get(id).await.unwrap().status,
            ConversationStatus::Idle
        );
    }
    // A failed conversation needs a terminal tail; without one the full
    // scan runs and salvages at startup.
    assert_eq!(corrupt_copies(&root, unsettled), 1);

    // The first read of the settled conversation validates and salvages.
    let replay = supervisor.replay(settled, 0, 100).await.unwrap();
    assert_eq!(
        replay
            .events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    assert_eq!(replay.events[1].event_type, "journal.recordLost");
    assert_eq!(corrupt_copies(&root, settled), 1);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn recover_all_fully_recovers_a_journal_ahead_of_its_manifest() {
    let (root, store, supervisor, workspace) = control_fixture("todex-recover-ahead").await;
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    for event_type in ["turn.started", "turn.completed"] {
        store
            .append(&manifest.id, event_type, json!({ "turnId": "a" }))
            .await
            .unwrap();
    }
    // Journal lines a crash kept while the manifest never saw them: turn b
    // opens, then a late terminal for turn a leaves it open while the
    // tail still looks terminal.
    let mut raw = fs::read(journal_path(&root, &manifest.id)).unwrap();
    for (sequence, event_type, turn_id) in [(3, "turn.started", "b"), (4, "turn.completed", "a")] {
        let event = ConversationEvent::new(
            &manifest.id,
            sequence,
            event_type,
            json!({ "turnId": turn_id }),
        );
        raw.extend(serde_json::to_vec(&event).unwrap());
        raw.push(b'\n');
    }
    fs::write(journal_path(&root, &manifest.id), raw).unwrap();
    assert_eq!(store.get(&manifest.id).await.unwrap().last_sequence, 2);

    supervisor.recover_all().await.unwrap();

    let history = store.complete_history(&manifest.id).await.unwrap();
    let interrupted = history
        .iter()
        .filter(|event| event.event_type == "conversation.interrupted")
        .collect::<Vec<_>>();
    assert_eq!(interrupted.len(), 1);
    assert_eq!(interrupted[0].sequence, 5);
    assert_eq!(interrupted[0].payload["turnId"], "b");
    let recovered = store.get(&manifest.id).await.unwrap();
    assert_eq!(recovered.last_sequence, 5);
    assert_eq!(recovered.status, ConversationStatus::Interrupted);

    // Now settled: a second startup appends nothing.
    supervisor.recover_all().await.unwrap();
    assert_eq!(
        store.complete_history(&manifest.id).await.unwrap().len(),
        history.len()
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn recover_all_recovers_a_journal_past_the_prompt_limit() {
    let (root, store, supervisor, workspace) = control_fixture("todex-recover-big-journal").await;
    let healthy = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    store
        .append(&healthy.id, "turn.started", json!({ "turnId": "t" }))
        .await
        .unwrap();

    // A journal packed with small strings has nothing compaction can
    // shrink. Over the prompt limit it refuses new turns, but recovery
    // bookkeeping still appends and startup recovers every journal.
    let wedged = ConversationManifest::new(ProviderKind::Codex, workspace, None, None);
    let wedged_id = wedged.id.clone();
    let chunk = "x".repeat(3900);
    let mut events = vec![ConversationEvent::new(
        &wedged_id,
        1,
        "permission.requested",
        json!({ "permissionId": "stuck" }),
    )];
    let mut bytes = serde_json::to_vec(&events[0]).unwrap().len() as u64 + 1;
    while bytes <= 60 * 1024 * 1024 {
        let event = ConversationEvent::new(
            &wedged_id,
            events.len() as u64 + 1,
            "provider.event",
            json!({ "items": vec![chunk.clone(); 16] }),
        );
        bytes += serde_json::to_vec(&event).unwrap().len() as u64 + 1;
        events.push(event);
    }
    store
        .create_with_history(wedged, events, None, None)
        .await
        .unwrap();

    supervisor.recover_all().await.unwrap();
    assert_eq!(
        store.get(&healthy.id).await.unwrap().status,
        ConversationStatus::Interrupted
    );
    assert!(store
        .complete_history(&healthy.id)
        .await
        .unwrap()
        .iter()
        .any(|event| event.event_type == "conversation.interrupted"));
    assert_eq!(
        store.get(&wedged_id).await.unwrap().status,
        ConversationStatus::Interrupted
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_first_release_drivers_complete_native_fixture_turns() {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_dir("todex-provider-contract");
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let workspace_root = fs::canonicalize(workspace_root).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let fixture = write_provider_fixture(&root);
    let fixture_text = fixture.to_string_lossy().to_string();
    let agy_fixture = root.join("agy-fixture");
    fs::write(
        &agy_fixture,
        include_str!("../../../tests/fixtures/agy_acp_fixture.py"),
    )
    .unwrap();
    fs::set_permissions(&agy_fixture, fs::Permissions::from_mode(0o755)).unwrap();
    let mut profiles = BTreeMap::new();
    profiles.insert(
        "fixture".to_owned(),
        AcpProfileConfig {
            command: fixture_text.clone(),
            args: vec!["acp".to_owned()],
            env: BTreeMap::new(),
            auth_method: None,
            api_key_env: None,
            resident: true,
        },
    );
    let config = Arc::new(Config {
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
            codex_bin: fixture_text.clone(),
            claude_bin: fixture_text.clone(),
            pi_bin: fixture_text.clone(),
            grok_bin: fixture_text.clone(),
            grok_auth_method: None,
            grok_env_allowlist: Vec::new(),
            devin_bin: fixture_text.clone(),
            devin_auth_method: None,
            devin_api_key_env: None,
            devin_env_allowlist: Vec::new(),
            opencode_bin: fixture_text.clone(),
            opencode_env_allowlist: Vec::new(),
            dsh_bin: fixture_text.clone(),
            dsh_env_allowlist: Vec::new(),
            omp_bin: fixture_text.clone(),
            omp_env_allowlist: Vec::new(),
            antigravity_bin: agy_fixture.to_string_lossy().into_owned(),
            antigravity_env_allowlist: Vec::new(),
            acp_profiles: profiles,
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
    });
    let store = ConversationStore::new(config.data_dir.clone())
        .await
        .unwrap();
    let supervisor =
        ConversationSupervisor::new(config, store.clone(), ConversationEventHub::default());
    assert!(supervisor
        .providers()
        .iter()
        .all(|descriptor| descriptor.available));

    for provider in ProviderKind::ALL {
        let profile = (provider == ProviderKind::Acp).then(|| "fixture".to_owned());
        let manifest = supervisor
            .create(
                provider,
                workspace.clone(),
                Some(format!("{} fixture", provider.as_str())),
                profile,
            )
            .await
            .unwrap();
        supervisor
            .prompt(
                &manifest.id,
                format!("hello from {}", provider.as_str()),
                None,
            )
            .await
            .unwrap();
        let replay = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let replay = supervisor.replay(&manifest.id, 0, 100).await.unwrap();
                if replay.events.iter().any(|event| {
                    matches!(event.event_type.as_str(), "turn.completed" | "turn.failed")
                }) {
                    return replay;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture provider turn should finish");
        assert!(
            replay
                .events
                .iter()
                .any(|event| event.event_type == "turn.completed"),
            "{} fixture failed: {:?}",
            provider.as_str(),
            replay
                .events
                .iter()
                .filter(|event| event.event_type == "turn.failed")
                .map(|event| &event.payload)
                .collect::<Vec<_>>()
        );
        let state = store.provider_state(&manifest.id).await.unwrap();
        assert!(state.recoverable);
        assert!(state.native_session_id.is_some());
    }

    supervisor.shutdown_all().await;
    let _ = fs::remove_dir_all(root);
}

/// Runs one fixture turn per provider through a wrapper that logs argv
/// and stdin, and returns both logs.
#[cfg(unix)]
async fn logged_fixture_turns(
    supervisor: &ConversationSupervisor,
    workspace: &Path,
    root: &Path,
) -> (String, String) {
    let _ = fs::remove_file(root.join("argv.log"));
    let _ = fs::remove_file(root.join("stdin.log"));
    for provider in [
        ProviderKind::Codex,
        ProviderKind::ClaudeCode,
        ProviderKind::Acp,
    ] {
        let profile = (provider == ProviderKind::Acp).then(|| "fixture".to_owned());
        let manifest = supervisor
            .create(provider, workspace.to_path_buf(), None, profile)
            .await
            .unwrap();
        supervisor
            .prompt(&manifest.id, "hello".to_owned(), None)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let replay = supervisor.replay(&manifest.id, 0, 100).await.unwrap();
                if let Some(event) = replay.events.iter().find(|event| {
                    matches!(event.event_type.as_str(), "turn.completed" | "turn.failed")
                }) {
                    assert_eq!(
                        event.event_type,
                        "turn.completed",
                        "{}: {:?}",
                        provider.as_str(),
                        event.payload
                    );
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture provider turn should finish");
    }
    supervisor.shutdown_all().await;
    (
        fs::read_to_string(root.join("argv.log")).unwrap(),
        fs::read_to_string(root.join("stdin.log")).unwrap(),
    )
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_ssh_tools_are_injected_only_while_a_host_is_enabled() {
    use std::os::unix::fs::PermissionsExt;

    let (root, _store, supervisor, workspace) =
        control_fixture_with("todex-agent-mcp-injection", true, false).await;
    let fixture = root.join("provider-fixture.sh");
    let wrapper = root.join("logging-provider.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{root}/argv.log'\ntee -a '{root}/stdin.log' | '{fixture}' \"$@\"\n",
            root = root.display(),
            fixture = fixture.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = (*supervisor.config).clone();
    let wrapper_text = wrapper.display().to_string();
    config.agent.codex_bin = wrapper_text.clone();
    config.agent.claude_bin = wrapper_text.clone();
    config
        .agent
        .acp_profiles
        .get_mut("fixture")
        .unwrap()
        .command = wrapper_text;
    let ssh = crate::ssh::tests::fixture("Host web\n").await;
    let agent_mcp = crate::agent_mcp::tests::registry(ssh.service.clone(), &root).await;
    let supervisor = ConversationSupervisor::new(
        Arc::new(config),
        supervisor.store.clone(),
        ConversationEventHub::default(),
    )
    .with_agent_mcp(agent_mcp);

    // Without an agent-enabled host the launches are exactly as before.
    let (argv, stdin) = logged_fixture_turns(&supervisor, &workspace, &root).await;
    assert!(!argv.contains("--mcp-config"), "{argv}");
    assert!(!stdin.contains("todex_ssh"), "{stdin}");
    assert!(stdin.contains(r#""mcpServers":[]"#), "{stdin}");

    ssh.service.set_agent_access("web", true).await.unwrap();
    let (argv, stdin) = logged_fixture_turns(&supervisor, &workspace, &root).await;
    let lines: Vec<Value> = stdin
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let request = |method: &str| {
        lines
            .iter()
            .find(|line| line["method"] == method)
            .unwrap_or_else(|| panic!("no {method} in {stdin}"))
    };

    let codex = &request("thread/start")["params"]["config"]["mcp_servers.todex_ssh"];
    assert_eq!(codex["command"], "/opt/todex/todex-agentd");
    assert_eq!(codex["args"], json!(["agent-mcp-bridge"]));
    assert_eq!(
        codex["env"]["TODEX_AGENT_MCP_URL"],
        "http://127.0.0.1:7345/internal/agent-mcp/ssh"
    );
    assert_eq!(
        codex["env"]["TODEX_AGENT_MCP_TOKEN"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(codex["default_tools_approval_mode"], "approve");

    let claude = argv
        .lines()
        .find(|line| line.starts_with("-p "))
        .unwrap_or_else(|| panic!("no claude launch in {argv}"));
    assert!(claude.contains("--allowedTools=mcp__todex_ssh"), "{claude}");
    let config_path = claude
        .split("--mcp-config=")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .unwrap();
    let config: Value = serde_json::from_str(&fs::read_to_string(config_path).unwrap()).unwrap();
    let entry = &config["mcpServers"]["todex_ssh"];
    assert_eq!(entry["type"], "stdio");
    assert_eq!(entry["args"], json!(["agent-mcp-bridge"]));
    assert!(entry["env"]["TODEX_AGENT_MCP_TOKEN"].is_string());
    assert_eq!(
        fs::metadata(config_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let acp = &request("session/new")["params"]["mcpServers"];
    assert_eq!(acp[0]["name"], "todex_ssh");
    assert_eq!(acp[0]["command"], "/opt/todex/todex-agentd");
    assert_eq!(acp[0]["env"][1]["name"], "TODEX_AGENT_MCP_TOKEN");

    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_keeps_full_auto_argv_and_reopens_after_workspace_cancel() {
    let root = temp_dir("todex-pi-launch-contract");
    let data_dir = root.join("data");
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let workspace_root = fs::canonicalize(workspace_root).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let marker = root.join("pi-launches.log");
    let fixture = write_pi_launch_fixture(&root, &marker);
    let fixture_text = fixture.to_string_lossy().to_string();
    let config = Arc::new(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir,
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "pi".to_owned(),
            codex_bin: fixture_text.clone(),
            claude_bin: fixture_text.clone(),
            pi_bin: fixture_text.clone(),
            grok_bin: fixture_text,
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
    });
    let store = ConversationStore::new(config.data_dir.clone())
        .await
        .unwrap();
    let supervisor =
        ConversationSupervisor::new(config, store.clone(), ConversationEventHub::default());
    let manifest = supervisor
        .create(ProviderKind::Pi, workspace.clone(), None, None)
        .await
        .unwrap();

    supervisor
        .models_live(ProviderKind::Pi, &workspace)
        .await
        .unwrap();
    supervisor
        .commands_live(ProviderKind::Pi, &workspace)
        .await
        .unwrap();
    supervisor
        .prompt(&manifest.id, "start".to_owned(), None)
        .await
        .unwrap();
    let replay = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let replay = supervisor.replay(&manifest.id, 0, 100).await.unwrap();
            if replay
                .events
                .iter()
                .any(|event| event.event_type == "turn.completed")
            {
                break replay;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!replay
        .events
        .iter()
        .any(|event| event.event_type == "permission.requested"));
    assert!(
        !supervisor
            .providers()
            .into_iter()
            .find(|descriptor| descriptor.id == ProviderKind::Pi)
            .unwrap()
            .capabilities
            .permissions
    );

    let launches = fs::read_to_string(&marker).unwrap();
    let launches = launches.lines().collect::<Vec<_>>();
    assert_eq!(launches.len(), 3, "unexpected Pi launches: {launches:?}");
    assert!(launches.iter().all(|args| {
        args.split_whitespace()
            .filter(|arg| *arg == "--approve")
            .count()
            == 1
    }));
    wait_until_idle(&supervisor).await;
    let catalog = supervisor
        .conversation_commands_owned("local", &manifest.id)
        .await
        .unwrap();
    assert_eq!(catalog["catalogSource"], "session");
    assert_eq!(fs::read_to_string(&marker).unwrap().lines().count(), 3);
    assert!(matches!(
        supervisor
            .conversation_commands_owned("other", &manifest.id)
            .await,
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        supervisor.stop_runtime_owned("other", &manifest.id).await,
        Err(AppError::NotFound(_))
    ));
    supervisor
        .cancel_owned("local", &manifest.id, None)
        .await
        .unwrap();
    assert_eq!(
        supervisor
            .conversation_commands_owned("local", &manifest.id)
            .await
            .unwrap()["runtimeId"],
        catalog["runtimeId"]
    );
    assert_eq!(
        supervisor
            .cancel_workspace_owned("local", &workspace)
            .await
            .unwrap(),
        0
    );
    assert!(store
        .complete_history(&manifest.id)
        .await
        .unwrap()
        .iter()
        .any(|event| event.event_type == "provider.runtime"
            && event.payload["reason"] == "workspace_access_revoked"));
    supervisor
        .prompt(&manifest.id, "reopen".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    let reopened = supervisor
        .conversation_commands_owned("local", &manifest.id)
        .await
        .unwrap();
    assert_ne!(catalog["runtimeId"], reopened["runtimeId"]);
    let stopped = supervisor
        .stop_runtime_owned("local", &manifest.id)
        .await
        .unwrap();
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(
        store.get(&manifest.id).await.unwrap().status,
        ConversationStatus::Idle
    );
    assert!(store
        .provider_state(&manifest.id)
        .await
        .unwrap()
        .native_session_id
        .is_some());
    supervisor
        .prompt(&manifest.id, "reopen before delete".to_owned(), None)
        .await
        .unwrap();
    wait_until_idle(&supervisor).await;
    // Another owner cannot stop this conversation's idle runtime.
    assert_eq!(
        supervisor
            .restart_idle_for_provider("other", ProviderKind::Pi)
            .await
            .unwrap(),
        json!({ "restarted": false, "stoppedCount": 0, "skippedBusy": false })
    );
    // Idle Pi runtime closes with `config_changed` for its owner.
    assert_eq!(
        supervisor
            .restart_idle_for_provider("local", ProviderKind::Pi)
            .await
            .unwrap(),
        json!({ "restarted": true, "stoppedCount": 1, "skippedBusy": false })
    );
    assert!(store
        .complete_history(&manifest.id)
        .await
        .unwrap()
        .iter()
        .any(|event| event.event_type == "provider.runtime"
            && event.payload["reason"] == "config_changed"));
    supervisor
        .delete_owned("local", &manifest.id)
        .await
        .unwrap();
    assert!(supervisor
        .registry
        .driver(ProviderKind::Pi)
        .unwrap()
        .session_commands(&manifest.id)
        .await
        .unwrap()
        .is_none());
    supervisor.shutdown_all().await;
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn conversation_owner_scope_prevents_cross_owner_access() {
    let root = temp_dir("todex-owner-scope");
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let fixture = write_provider_fixture(&root);
    let workspace_root = fs::canonicalize(workspace_root).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let config = Arc::new(Config {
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
            codex_bin: fixture.to_string_lossy().to_string(),
            claude_bin: fixture.to_string_lossy().to_string(),
            pi_bin: fixture.to_string_lossy().to_string(),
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
    });
    let store = ConversationStore::new(config.data_dir.clone())
        .await
        .unwrap();
    let supervisor = ConversationSupervisor::new(config, store, ConversationEventHub::default());
    let manifest = supervisor
        .create_owned("owner-a", ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    assert!(supervisor.get_owned("owner-a", &manifest.id).await.is_ok());
    assert!(matches!(
        supervisor.get_owned("owner-b", &manifest.id).await,
        Err(AppError::NotFound(_))
    ));
    assert!(supervisor.list_owned("owner-b").await.unwrap().is_empty());
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn invalid_provider_state_does_not_reserve_a_turn_slot() {
    let root = temp_dir("todex-provider-state-failure");
    let data_dir = root.join("data");
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let fixture = write_provider_fixture(&root);
    let workspace_root = fs::canonicalize(workspace_root).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let config = Arc::new(Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        network_enabled: true,
        pairing_encryption: PairingEncryption::None,
        data_dir: data_dir.clone(),
        workspace_roots: vec![workspace_root],
        history_retention_days: None,
        history_seal_min_bytes: crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
        keep_awake: false,
        agent: AgentConfig {
            default_agent: "codex".to_owned(),
            codex_bin: fixture.to_string_lossy().to_string(),
            claude_bin: fixture.to_string_lossy().to_string(),
            pi_bin: fixture.to_string_lossy().to_string(),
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
    });
    let store = ConversationStore::new(data_dir.clone()).await.unwrap();
    let supervisor =
        ConversationSupervisor::new(config, store.clone(), ConversationEventHub::default());
    let manifest = supervisor
        .create(ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    fs::write(
        data_dir
            .join("conversations")
            .join(&manifest.id)
            .join("provider-state.json"),
        "{ malformed",
    )
    .unwrap();

    assert!(supervisor
        .prompt(&manifest.id, "hello".to_owned(), None)
        .await
        .is_err());
    assert!(supervisor.active.is_empty());
    assert_eq!(
        store.get(&manifest.id).await.unwrap().status,
        ConversationStatus::Idle
    );
    assert_eq!(
        store
            .replay(&manifest.id, 0, 10)
            .await
            .unwrap()
            .events
            .len(),
        1
    );
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
fn write_provider_fixture(root: &std::path::Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = root.join("provider-fixture.sh");
    fs::create_dir_all(root).unwrap();
    fs::write(
        &path,
        r#"#!/bin/sh
mode="$1"
extract_id() {
  printf '%s' "$1" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p'
}

if [ "$mode" = "--no-auto-update" ]; then
  while IFS= read -r line; do
case "$line" in
  *'"method":"initialize"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"_meta":{"modelState":{"currentModelId":"grok-fixture","availableModels":[{"modelId":"grok-fixture","name":"Grok Fixture","_meta":{"supportsReasoningEffort":true}}]}}}}\n' "$id"
    ;;
  *'"method":"session/new"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"sessionId":"grok-native","models":{"currentModelId":"grok-fixture","availableModels":[{"modelId":"grok-fixture","name":"Grok Fixture","_meta":{"supportsReasoningEffort":true}}]}}}\n' "$id"
    ;;
  *'"method":"session/load"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"models":{"currentModelId":"grok-fixture","availableModels":[{"modelId":"grok-fixture","name":"Grok Fixture","_meta":{"supportsReasoningEffort":true}}]}}}\n' "$id"
    ;;
  *'"method":"session/prompt"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"stopReason":"end_turn"}}\n' "$id"
    ;;
esac
  done
elif [ "$mode" = "acp" ] || [ "$mode" = "--profile" ]; then
  while IFS= read -r line; do
case "$line" in
  *'"method":"initialize"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"fork":{}}},"authMethods":[{"id":"fixture-key","name":"API key"}]}}\n' "$id"
    ;;
  *'"method":"authenticate"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{}}\n' "$id"
    ;;
  *'"method":"session/new"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"sessionId":"acp-native","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"fixture-model","options":[{"value":"fixture-model","name":"Fixture"}]},{"id":"mode","name":"Mode","category":"mode","type":"select","currentValue":"build","options":[{"value":"build","name":"build"},{"value":"plan","name":"plan"}]}]}}\n' "$id"
    ;;
  *'"method":"session/load"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"fixture-model","options":[{"value":"fixture-model","name":"Fixture"}]},{"id":"mode","name":"Mode","category":"mode","type":"select","currentValue":"build","options":[{"value":"build","name":"build"},{"value":"plan","name":"plan"}]}]}}\n' "$id"
    ;;
  *'"method":"session/set_config_option"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"fixture-model","options":[{"value":"fixture-model","name":"Fixture"}]},{"id":"mode","name":"Mode","category":"mode","type":"select","currentValue":"build","options":[{"value":"build","name":"build"},{"value":"plan","name":"plan"}]}]}}\n' "$id"
    ;;
  *'"method":"session/fork"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"sessionId":"acp-fork-native"}}\n' "$id"
    ;;
  *'"method":"session/prompt"'*)
    id=$(extract_id "$line")
    printf '{"jsonrpc":"2.0","id":"%s","result":{"stopReason":"end_turn"}}\n' "$id"
    ;;
esac
  done
elif [ "$mode" = "app-server" ]; then
  while IFS= read -r line; do
case "$line" in
  *'"method":"initialize"'*)
    printf '{"id":"initialize","result":{}}\n'
    ;;
  *'"method":"initialized"'*)
    ;;
  *'"method":"thread/start"'*)
    printf '{"id":"thread","result":{"thread":{"id":"codex-native"}}}\n'
    ;;
  *'"method":"thread/resume"'*)
    id=$(extract_id "$line")
    printf '{"id":"%s","result":{}}\n' "$id"
    ;;
  *'"method":"thread/memoryMode/set"'*)
    printf '%s\n' "$line" >> memory-requests.log
    printf '{"id":"memory","result":{}}\n'
    ;;
  *'"method":"thread/fork"'*)
    printf '%s\n' "$line" >> fork-requests.log
    printf '{"id":"fork","result":{"thread":{"id":"codex-fork-native"}}}\n'
    ;;
  *'"method":"thread/goal/set"'*)
    # Like Codex, an active goal starts a turn of its own at once.
    id=$(extract_id "$line")
    goal='{"threadId":"codex-native","objective":"ship it","status":"active","tokenBudget":null,"tokensUsed":0,"timeUsedSeconds":0,"createdAt":1,"updatedAt":1}'
    printf '{"id":"%s","result":{"goal":%s}}\n' "$id" "$goal"
    printf '{"method":"thread/goal/updated","params":{"threadId":"codex-native","turnId":null,"goal":%s}}\n' "$goal"
    printf '{"method":"turn/started","params":{"threadId":"codex-native","turn":{"id":"goal-turn","status":"inProgress"}}}\n'
    printf '{"method":"item/agentMessage/delta","params":{"threadId":"codex-native","turnId":"goal-turn","itemId":"goal-item","delta":"working on the goal"}}\n'
    printf '{"method":"turn/completed","params":{"threadId":"codex-native","turn":{"id":"goal-turn","status":"completed"}}}\n'
    ;;
  *'"method":"thread/goal/clear"'*)
    id=$(extract_id "$line")
    printf '{"id":"%s","result":{"cleared":true}}\n' "$id"
    printf '{"method":"thread/goal/cleared","params":{"threadId":"codex-native"}}\n'
    ;;
  *'"method":"thread/compact/start"'*)
    printf '{"id":"compact","result":{}}\n'
    printf '{"method":"item/completed","params":{"threadId":"codex-native","item":{"type":"contextCompaction","id":"compact-item"}}}\n'
    ;;
  *'"method":"turn/start"'*)
    printf '%s\n' "$line" >> turn-requests.log
    id=$(extract_id "$line")
    printf '{"id":"%s","result":{"turn":{"id":"native-%s"}}}\n' "$id" "$id"
    printf '{"method":"item/agentMessage/delta","params":{"turnId":"native-%s","delta":"codex fixture"}}\n' "$id"
    printf '{"method":"turn/completed","params":{"turn":{"id":"native-%s","status":"completed"}}}\n' "$id"
    ;;
esac
  done
elif [ "$mode" = "--mode" ]; then
  while IFS= read -r line; do
case "$line" in
  *'"type":"get_state"'*)
    id=$(extract_id "$line")
    printf '{"id":"%s","type":"response","success":true,"data":{"sessionId":"pi-native","isStreaming":false,"isCompacting":false,"pendingMessageCount":0}}\n' "$id"
    ;;
  *'"type":"prompt"'*)
    id=$(extract_id "$line")
    printf '{"id":"%s","type":"response","success":true}\n' "$id"
    printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"pi fixture"}}\n'
    printf '{"type":"agent_settled"}\n'
    ;;
  *'"type":"get_fork_messages"'*)
    id=$(extract_id "$line")
    printf '{"id":"%s","type":"response","success":true,"data":{"messages":[]}}\n' "$id"
    ;;
esac
  done
elif [ -f "$(dirname "$0")/late-idle" ]; then
  # Frame order captured from Claude Code 2.1.310: the `result` arrives while the
  # tracker still counts a background task as live, and only then does the
  # `idle` that ends the turn follow. A turn that dropped such a `result` had
  # nothing left to end on and stayed open until the user cancelled it.
  while IFS= read -r line; do
printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
esac
[ -n "$started" ] && continue
started=1
(
  printf '{"type":"system","subtype":"task_started","task_id":"bg-late","is_backgrounded":true,"task_type":"local_bash"}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"answered before idle"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"answered before idle"}\n'
  printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
) &
  done
elif [ -f "$(dirname "$0")/idle-without-result" ]; then
  # Claude answers, but the `result` line is over 4 MiB and TodeX drops it:
  # only the `idle` that follows reaches the turn.
  while IFS= read -r line; do
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
esac
printf '{"type":"system","subtype":"session_state_changed","state":"running"}\n'
printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"answered"}}}\n'
head -c 4194400 /dev/zero | tr '\0' x
printf '\n'
printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
  done
elif [ -f "$(dirname "$0")/zero-turn-idle" ]; then
  # A queued notification consumes the prompt in a zero-turn invocation that
  # ends in `idle`; the resent prompt is answered after a pause shorter than
  # the wait that `idle` starts.
  while IFS= read -r line; do
printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
esac
if [ -z "$started" ]; then
  started=1
  printf '{"type":"system","subtype":"session_state_changed","state":"running"}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":0,"session_id":"claude-native","result":""}\n'
  printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
  continue
fi
sleep 0.5
printf '{"type":"system","subtype":"session_state_changed","state":"running"}\n'
printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"answered on resend"}}}\n'
printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"answered on resend"}\n'
printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
  done
elif [ -f "$(dirname "$0")/dropped-tool-result" ]; then
  # A main-thread tool whose `tool_result` line is over 4 MiB and dropped; the
  # turn still ends normally. A subagent's call without a result stays open.
  while IFS= read -r line; do
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
esac
printf '{"type":"system","subtype":"session_state_changed","state":"running"}\n'
printf '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_lost","name":"Bash","input":{"command":"cat huge.log"}}]}}\n'
printf '{"type":"assistant","parent_tool_use_id":"toolu_agent","message":{"content":[{"type":"tool_use","id":"toolu_sub","name":"Read","input":{"file_path":"a.txt"}}]}}\n'
head -c 4194400 /dev/zero | tr '\0' x
printf '\n'
printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"done anyway"}}}\n'
printf '{"type":"result","subtype":"success","is_error":false,"num_turns":2,"session_id":"claude-native","result":"done anyway"}\n'
printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
  done
elif [ -f "$(dirname "$0")/followup-stall" ]; then
  # Frame order captured from Claude Code 2.1.329: the first answer comes while
  # a background subagent runs; its notification starts a follow-up invocation
  # inside the same `running` state, with no new `running` frame. That
  # invocation's stream then stalls for longer than the idle grace before it
  # resumes. The stale first `result` must not end the turn during the stall.
  while IFS= read -r line; do
printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
esac
[ -n "$started" ] && continue
started=1
(
  printf '{"type":"system","subtype":"session_state_changed","state":"running"}\n'
  printf '{"type":"system","subtype":"init"}\n'
  printf '{"type":"system","subtype":"task_started","task_id":"agent-bg","is_backgrounded":true,"task_type":"local_agent"}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"waiting on the subagent"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"waiting on the subagent"}\n'
  printf '{"type":"system","subtype":"task_notification","task_id":"agent-bg","status":"completed","task_type":"local_agent"}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"follow-up started"}}}\n'
  sleep 3
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"follow-up resumed"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"follow-up resumed"}\n'
  printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
) &
  done
elif [ -f "$(dirname "$0")/withheld-idle" ]; then
  # Frame order captured from Claude Code 2.1.310: the answer is out while
  # Claude still counts a background task as live, and the `idle` that would
  # end the turn never comes — no task notification either. The turn has to end
  # on the answer it already gave instead of waiting for a frame that never
  # arrives.
  while IFS= read -r line; do
printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
esac
[ -n "$started" ] && continue
started=1
(
  printf '{"type":"system","subtype":"session_state_changed","state":"running"}\n'
  printf '{"type":"system","subtype":"init"}\n'
  printf '{"type":"system","subtype":"task_started","task_id":"bg-stuck","is_backgrounded":true,"task_type":"local_bash"}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"answered without idle"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"answered without idle"}\n'
) &
  done
elif [ -f "$(dirname "$0")/late-notification" ]; then
  # Frame order captured from Claude Code: a subagent finishes while the main
  # invocation is still answering, so its notification precedes that
  # invocation's `result` and the hand-back is answered by a follow-up
  # invocation. A redundant zero-turn invocation (the notification paired
  # with an already-delivered hand-back) comes first. Frames are written from
  # a subshell so every stdin line, including a resent prompt, is logged.
  while IFS= read -r line; do
printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
esac
[ -n "$started" ] && continue
started=1
(
  printf '{"type":"system","subtype":"task_started","task_id":"bg-1","is_backgrounded":true}\n'
  printf '{"type":"system","subtype":"task_started","task_id":"bg-2","is_backgrounded":true}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"launched"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"launched"}\n'
  printf '{"type":"system","subtype":"task_notification","task_id":"bg-1","status":"completed"}\n'
  printf '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"bg-2"}]}\n'
  printf '{"type":"system","subtype":"init"}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":0,"session_id":"claude-native","result":""}\n'
  sleep 0.3
  printf '{"type":"system","subtype":"init"}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"one is back"}}}\n'
  printf '{"type":"system","subtype":"task_notification","task_id":"bg-2","status":"completed"}\n'
  printf '{"type":"system","subtype":"background_tasks_changed","tasks":[]}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"one is back"}\n'
  printf '{"type":"system","subtype":"init"}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"fixture hand-back"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"fixture hand-back"}\n'
) &
  done
elif [ -f "$(dirname "$0")/own-work-after-idle" ]; then
  # Frame order captured from Claude Code 2.1.299: a backgrounded command is
  # still running at `idle`; when it finishes, Claude starts an invocation of
  # its own. Later prompts are answered normally.
  while IFS= read -r line; do
printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
esac
printf '{"type":"system","subtype":"session_state_changed","state":"running"}\n'
printf '%s\n' "$line"
if [ -n "$started" ]; then
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"answered"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"answered"}\n'
  printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
  continue
fi
started=1
printf '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b74","task_type":"local_bash"}]}\n'
printf '{"type":"system","subtype":"task_started","task_id":"b74","is_backgrounded":true,"task_type":"local_bash"}\n'
printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"started"}}}\n'
printf '{"type":"result","subtype":"success","is_error":false,"num_turns":2,"result":"started"}\n'
printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
(
  sleep 0.3
  printf '{"type":"system","subtype":"task_updated","task_id":"b74","patch":{"status":"completed"}}\n'
  printf '{"type":"system","subtype":"task_notification","task_id":"b74","status":"completed","summary":"Background command done (exit code 0)"}\n'
  printf '{"type":"system","subtype":"background_tasks_changed","tasks":[]}\n'
  printf '{"type":"system","subtype":"session_state_changed","state":"running"}\n'
  printf '{"type":"system","subtype":"init"}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"background done"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"background done"}\n'
  printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
) &
  done
elif [ -f "$(dirname "$0")/peer-handback" ]; then
  # Background subagents that report through `SubagentHandback`: their
  # hand-backs reach the main session as queued `peer` messages with no
  # `task_notification`, so nothing is pending at the second `result` even
  # though the second hand-back is still queued. Only `idle` ends the turn.
  while IFS= read -r line; do
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
esac
[ -n "$started" ] && continue
started=1
(
  printf '{"type":"system","subtype":"session_state_changed","state":"running"}\n'
  printf '{"type":"system","subtype":"task_started","task_id":"a-1","is_backgrounded":true}\n'
  printf '{"type":"system","subtype":"task_started","task_id":"a-2","is_backgrounded":true}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"launched"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"launched"}\n'
  printf '{"type":"system","subtype":"background_tasks_changed","tasks":[]}\n'
  printf '{"type":"system","subtype":"init"}\n'
  printf '{"type":"user","origin":{"kind":"peer","senderTaskId":"a-1"},"message":{"role":"user","content":"report one"}}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"waiting on the second"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"waiting on the second"}\n'
  sleep 0.3
  printf '{"type":"system","subtype":"init"}\n'
  printf '{"type":"user","origin":{"kind":"peer","senderTaskId":"a-2"},"message":{"role":"user","content":"report two"}}\n'
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"fixture hand-back"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"claude-native","result":"fixture hand-back"}\n'
  printf '{"type":"system","subtype":"session_state_changed","state":"idle"}\n'
) &
  done
elif [ -f "$(dirname "$0")/replan" ]; then
  # An implement turn in which Claude enters Plan mode on its own. The marker
  # holds `stay` (answer the switch to the plan model, then end the turn),
  # `exit` (then also ask ExitPlanMode and answer the handoff back), or
  # `none` (a prompt without replan: nothing to answer).
  behavior=$(cat "$(dirname "$0")/replan")
  rid_of() {
printf '%s' "$1" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p'
  }
  while IFS= read -r line; do
printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{"current_permission_mode":"auto"}}}\n'
    continue
    ;;
esac
printf '{"type":"system","subtype":"init","permissionMode":"auto","model":"claude-opus-5-5"}\n'
printf '{"type":"system","subtype":"status","permissionMode":"plan"}\n'
if [ "$behavior" != none ]; then
  answered=0
  while [ "$answered" -lt 2 ] && IFS= read -r reply; do
    printf '%s\n' "$reply" >> "$(dirname "$0")/stdin.log"
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$(rid_of "$reply")"
    answered=$((answered + 1))
  done
fi
if [ "$behavior" = exit ]; then
  printf '{"type":"control_request","request_id":"perm-replan","request":{"subtype":"can_use_tool","tool_name":"ExitPlanMode","input":{"plan":"do it again"}}}\n'
  while IFS= read -r reply; do
    printf '%s\n' "$reply" >> "$(dirname "$0")/stdin.log"
    rid=$(rid_of "$reply")
    case "$reply" in
      *'"type":"control_response"'*) break ;;
      *'"subtype":"set_permission_mode"'*)
        printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"mode":"auto"}}}\n' "$rid"
        printf '{"type":"system","subtype":"status","permissionMode":"auto"}\n'
        ;;
      *'"type":"control_request"'*)
        printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$rid"
        ;;
    esac
  done
else
  sleep 0.2
fi
printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"planned"}}}\n'
printf '{"type":"result","subtype":"success","is_error":false,"session_id":"claude-native","result":"planned"}\n'
  done
elif [ -f "$(dirname "$0")/plan-handoff" ]; then
  # A Plan-mode turn whose plan the user approves: Claude asks for
  # ExitPlanMode and answers the switches TodeX sends before the approval.
  # The marker holds `ok`, or `fail-model` to refuse set_model.
  behavior=$(cat "$(dirname "$0")/plan-handoff")
  rid_of() {
printf '%s' "$1" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p'
  }
  while IFS= read -r line; do
printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{"current_permission_mode":"plan"}}}\n'
    continue
    ;;
esac
printf '{"type":"system","subtype":"init","permissionMode":"plan","model":"claude-plan-fixture"}\n'
printf '{"type":"control_request","request_id":"perm-plan","request":{"subtype":"can_use_tool","tool_name":"ExitPlanMode","input":{"plan":"do it"}}}\n'
while IFS= read -r reply; do
  printf '%s\n' "$reply" >> "$(dirname "$0")/stdin.log"
  rid=$(rid_of "$reply")
  case "$reply" in
    *'"type":"control_response"'*) break ;;
    *'"subtype":"set_model"'*)
      if [ "$behavior" = fail-model ]; then
        printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"model not available"}}\n' "$rid"
      else
        printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"model":"claude-opus-5-5"}}}\n' "$rid"
      fi
      ;;
    *'"subtype":"set_permission_mode"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"mode":"auto"}}}\n' "$rid"
      printf '{"type":"system","subtype":"status","permissionMode":"auto"}\n'
      ;;
    *'"subtype":"apply_flag_settings"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$rid"
      ;;
  esac
done
case "$reply" in
  *'"behavior":"allow"'*) text="implemented" ;;
  *) text="still planning" ;;
esac
printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"%s"}}}\n' "$text"
printf '{"type":"result","subtype":"success","is_error":false,"session_id":"claude-native","result":"%s"}\n' "$text"
  done
elif [ -f "$(dirname "$0")/mode-settings" ]; then
  # Claude replacing a requested permission mode. The marker holds the mode
  # initialize reports, the init frame's mode, a mid-turn status frame's
  # mode (or -), and the settings layer get_settings names.
  read -r reported init_mode status_mode layer < "$(dirname "$0")/mode-settings"
  settings_answer() {
printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-get-settings","response":{"effective":{},"sources":[{"source":"userSettings","settings":{"permissions":{"defaultMode":"auto"}}},{"source":"%s","settings":{"permissions":{"disableAutoMode":"disable","disableBypassPermissionsMode":"disable"}}}]}}}\n' "$layer"
  }
  while IFS= read -r line; do
printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{"current_permission_mode":"%s"}}}\n' "$reported"
    continue
    ;;
  *'"subtype":"get_settings"'*)
    settings_answer
    continue
    ;;
esac
printf '{"type":"system","subtype":"init","permissionMode":"%s","model":"claude-fixture"}\n' "$init_mode"
if [ "$status_mode" != "-" ]; then
  printf '{"type":"system","subtype":"status","permissionMode":"%s"}\n' "$status_mode"
  # The turn asks for the settings before it reports the change.
  IFS= read -r probe
  printf '%s\n' "$probe" >> "$(dirname "$0")/stdin.log"
  settings_answer
fi
printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"claude fixture"}}}\n'
printf '{"type":"result","subtype":"success","is_error":false,"session_id":"claude-native","result":"ok"}\n'
  done
else
  while IFS= read -r line; do
if [ -f "$(dirname "$0")/permission-withdrawn" ]; then
  printf '%s\n' "$line" >> "$(dirname "$0")/stdin.log"
fi
case "$line" in
  *'"subtype":"initialize"'*)
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"todex-initialize","response":{}}}\n'
    continue
    ;;
  *'"type":"control_response"'*)
    if [ -f "$(dirname "$0")/permission-withdrawn" ]; then
      continue
    fi
    ;;
esac
if [ -f "$(dirname "$0")/silent-turn" ]; then
  continue
fi
if [ -f "$(dirname "$0")/noisy-stdout" ]; then
  printf 'provider banner: not json\n'
  head -c 4194400 /dev/zero | tr '\0' x
  printf '\n'
fi
if [ -f "$(dirname "$0")/big-tool-result" ]; then
  printf '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_big","name":"Bash","input":{"command":"cat big.log"}}]}}\n'
  printf '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_big","is_error":false,"content":[{"type":"text","text":"'
  head -c 2097152 /dev/zero | tr '\0' y
  printf '"}]}]}}\n'
fi
if [ -f "$(dirname "$0")/mode-mismatch" ]; then
  printf '{"type":"system","subtype":"init","permissionMode":"plan","model":"claude-fixture"}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"session_id":"claude-native","result":"ok"}\n'
  continue
fi
if [ -f "$(dirname "$0")/auto-unavailable" ]; then
  # Claude Code without auto mode for the model: it reports `default`
  # and asks for every tool through can_use_tool.
  printf '{"type":"system","subtype":"init","permissionMode":"default","model":"claude-haiku-fixture"}\n'
  printf '{"type":"control_request","request_id":"perm-auto","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}}\n'
  IFS= read -r reply
  case "$reply" in
    *'"request_id":"perm-auto"'*'"behavior":"allow"'*)
      printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"claude fixture"}}}\n'
      printf '{"type":"result","subtype":"success","is_error":false,"session_id":"claude-native","result":"allowed"}\n'
      ;;
    *)
      printf '{"type":"result","subtype":"success","is_error":true,"session_id":"claude-native","result":"not allowed"}\n'
      ;;
  esac
  continue
fi
if [ -f "$(dirname "$0")/permission-withdrawn" ]; then
  # Claude withdraws the prompt (an interrupt while it was open) and
  # goes on; it reads nothing more for it.
  printf '{"type":"control_request","request_id":"perm-w","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}}\n'
  while [ ! -f "$(dirname "$0")/withdraw" ]; do sleep 0.02; done
  printf '{"type":"control_cancel_request","request_id":"perm-w"}\n'
  sleep 0.3
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"claude fixture"}}}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"session_id":"claude-native","result":"ok"}\n'
  continue
fi
if [ -f "$(dirname "$0")/permission-drain" ]; then
  printf '{"type":"control_request","request_id":"perm-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}}\n'
  # Written while the prompt is still open; the turn completes only if
  # this frame was drained and the control_response arrives on stdin.
  printf '{"type":"stream_event","event":{"type":"fixture_marker"}}\n'
  IFS= read -r reply
  case "$reply" in
    *'"request_id":"perm-1"'*)
      printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"claude fixture"}}}\n'
      printf '{"type":"result","subtype":"success","is_error":false,"session_id":"claude-native","result":"ok"}\n'
      ;;
    *)
      printf '{"type":"result","subtype":"success","is_error":true,"session_id":"claude-native","result":"missing control response"}\n'
      ;;
  esac
  continue
fi
printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"claude fixture"}}}\n'
printf '{"type":"result","subtype":"success","is_error":false,"session_id":"claude-native","result":"ok"}\n'
  done
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_pi_launch_fixture(root: &Path, marker: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = root.join("pi-launch-fixture.sh");
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
extract_id() {{
  printf '%s' "$1" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p'
}}
while IFS= read -r line; do
  case "$line" in
*'"type":"get_available_models"'*)
  printf '{{"id":"models","type":"response","success":true,"data":{{"models":[]}}}}\n'
  ;;
*'"type":"get_commands"'*)
  id=$(extract_id "$line")
  printf '{{"id":"%s","type":"response","success":true,"data":{{"commands":[]}}}}\n' "$id"
  ;;
*'"type":"get_state"'*)
  id=$(extract_id "$line")
  printf '{{"id":"%s","type":"response","success":true,"data":{{"sessionId":"pi-native","isStreaming":false,"isCompacting":false,"pendingMessageCount":0}}}}\n' "$id"
  ;;
*'"type":"prompt"'*)
  id=$(extract_id "$line")
  printf '{{"id":"%s","type":"response","success":true}}\n' "$id"
  printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"pi fixture"}}}}\n'
  printf '{{"type":"agent_settled"}}\n'
  ;;
*'"type":"get_fork_messages"'*)
  id=$(extract_id "$line")
  printf '{{"id":"%s","type":"response","success":true,"data":{{"messages":[]}}}}\n' "$id"
  ;;
  esac
done
"#,
        marker.display()
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn temp_dir(prefix: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()))
}

#[test]
fn skill_context_is_prefixed_to_provider_text() {
    let composed = super::compose_prompt_with_skills(
        "do the task",
        &[("build".to_owned(), "use pnpm install".to_owned())],
    );
    assert!(composed.contains("use pnpm install"));
    assert!(composed.contains("do the task"));
    assert!(composed.contains("<skill name=\"build\">"));
}

#[test]
fn prompt_images_accept_camel_case_and_legacy_mime_fields() {
    for value in [
        serde_json::json!({ "type": "image", "data": "cG5n", "mimeType": "image/png" }),
        serde_json::json!({ "type": "image", "data": "cG5n", "mime_type": "image/png" }),
    ] {
        let content: PromptContentRef = serde_json::from_value(value).unwrap();
        assert!(matches!(
            content,
            PromptContentRef::Image { data, mime_type }
                if data == "cG5n" && mime_type == "image/png"
        ));
    }

    let error = serde_json::from_value::<PromptContentRef>(serde_json::json!({
        "type": "image",
        "data": "cG5n",
        "mimeType": "image/png",
        "unexpected": true,
    }))
    .expect_err("unknown prompt image fields must remain rejected");
    assert!(error.to_string().contains("unknown field"));
}

#[tokio::test]
async fn prompt_content_is_confined_to_workspace() {
    let root = temp_dir("todex-prompt-content");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let image = workspace.join("image.png");
    fs::write(&image, b"png fixture").unwrap();
    let outside = root.join("outside.txt");
    fs::write(&outside, b"outside").unwrap();

    let (text, content) = prepare_prompt_content(
        &workspace,
        None,
        vec![
            PromptContentRef::Text {
                text: "look here".to_owned(),
            },
            PromptContentRef::LocalImage {
                path: image.clone(),
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        text,
        format!(
            "look here\n\nAttached image: {}",
            fs::canonicalize(&image).unwrap().display()
        )
    );
    assert!(matches!(
        content.as_slice(),
        [DriverPromptContent::LocalImage { .. }]
    ));

    let error = prepare_prompt_content(
        &workspace,
        None,
        vec![PromptContentRef::File {
            path: outside,
            name: None,
        }],
    )
    .await
    .expect_err("files outside the trusted workspace must be rejected");
    assert!(error.to_string().contains("trusted workspace"));
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn prompt_content_may_name_uploaded_files() {
    let root = temp_dir("todex-prompt-uploads");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let uploads = crate::prompt_uploads::upload_root();
    let file = crate::prompt_uploads::write_chunk(&uploads, None, "notes.md", 0, b"# notes")
        .await
        .unwrap();
    let image = crate::prompt_uploads::write_chunk(&uploads, None, "shot.png", 0, b"png")
        .await
        .unwrap();

    let (text, content) = prepare_prompt_content(
        &workspace,
        None,
        vec![
            PromptContentRef::File {
                path: file.path.clone(),
                name: None,
            },
            PromptContentRef::LocalImage {
                path: image.path.clone(),
            },
        ],
    )
    .await
    .unwrap();
    let file_path = fs::canonicalize(&file.path).unwrap();
    let image_path = fs::canonicalize(&image.path).unwrap();
    assert_eq!(
        text,
        format!(
            "Attached file: @{}\n\nAttached image: {}",
            file_path.display(),
            image_path.display()
        )
    );
    assert!(matches!(
        content.as_slice(),
        [
            DriverPromptContent::File { .. },
            DriverPromptContent::LocalImage { .. }
        ]
    ));

    // A path that climbs back out of the upload directory is refused.
    let error = prepare_prompt_content(
        &workspace,
        None,
        vec![PromptContentRef::File {
            path: uploads.join(&file.upload_id).join("..").join(".."),
            name: None,
        }],
    )
    .await
    .expect_err("paths that leave the upload directory must be rejected");
    assert!(error.to_string().contains("trusted workspace"));

    let _ = fs::remove_dir_all(uploads.join(&file.upload_id));
    let _ = fs::remove_dir_all(uploads.join(&image.upload_id));
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn prompt_content_may_name_linked_files_only() {
    let root = temp_dir("todex-prompt-links");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let linked = root.join("Downloads").join("report.pdf");
    let image = root.join("Downloads").join("shot.png");
    let unlinked = root.join("Downloads").join("other.txt");
    fs::create_dir_all(linked.parent().unwrap()).unwrap();
    fs::write(&linked, b"%PDF").unwrap();
    fs::write(&image, b"png").unwrap();
    fs::write(&unlinked, b"other").unwrap();
    let uploads = crate::prompt_uploads::upload_root();
    let linked = fs::canonicalize(&linked).unwrap();
    let image = fs::canonicalize(&image).unwrap();
    let mut ids = Vec::new();
    for path in [&linked, &image] {
        ids.push(
            crate::prompt_uploads::register_link(&uploads, path)
                .await
                .unwrap(),
        );
    }

    let (text, content) = prepare_prompt_content(
        &workspace,
        None,
        vec![
            PromptContentRef::File {
                path: linked.clone(),
                name: None,
            },
            PromptContentRef::LocalImage {
                path: image.clone(),
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        text,
        format!(
            "Attached file: @{}\n\nAttached image: {}",
            linked.display(),
            image.display()
        )
    );
    assert!(matches!(
        content.as_slice(),
        [
            DriverPromptContent::File { .. },
            DriverPromptContent::LocalImage { .. }
        ]
    ));

    // A sibling of a linked file stays out of reach.
    let error = prepare_prompt_content(
        &workspace,
        None,
        vec![PromptContentRef::File {
            path: unlinked,
            name: None,
        }],
    )
    .await
    .expect_err("files nobody linked must stay outside");
    assert!(error.to_string().contains("trusted workspace"));

    for id in ids {
        let _ = fs::remove_dir_all(uploads.join(id));
    }
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn typed_image_support_matches_provider_capabilities() {
    let root = temp_dir("todex-provider-image-capabilities");
    fs::create_dir_all(&root).unwrap();
    let (_, content) = prepare_prompt_content(
        &root,
        None,
        vec![PromptContentRef::Image {
            data: "cG5n".to_owned(),
            mime_type: "image/png".to_owned(),
        }],
    )
    .await
    .expect("typed image input passes through to every provider");
    assert!(matches!(
        content.as_slice(),
        [DriverPromptContent::Image { .. }]
    ));
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn unknown_skill_resource_is_rejected() {
    let root = temp_dir("todex-skill-reject");
    let workspace_root = root.join("workspaces");
    let workspace = workspace_root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let config = Arc::new(Config {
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
    });
    let store = ConversationStore::new(config.data_dir.clone())
        .await
        .unwrap();
    let supervisor = ConversationSupervisor::new(config, store, ConversationEventHub::default());
    let manifest = supervisor
        .create_owned("owner-a", ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    let error = supervisor
        .prompt_owned(
            "owner-a",
            &manifest.id,
            ConversationPrompt {
                client_request_id: None,
                text: "hello".to_owned(),
                model: None,
                reasoning_effort: None,
                permission_mode: None,
                work_mode: None,
                permission_profile: None,
                sandbox_mode: None,
                approval_policy: None,
                skills: vec![PromptSkillRef {
                    resource_id: "res_missing".to_owned(),
                    name: Some("missing".to_owned()),
                }],
                content: Vec::new(),
                after_plan: None,
                replan: None,
            },
        )
        .await
        .expect_err("missing skill must be rejected");
    assert!(error.to_string().contains("skill resource"));
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn opening_batch_manifest_failure_still_executes_committed_turn_and_announces_status() {
    let (root, base_store, _, workspace) = control_fixture("todex-store04-opening-manifest").await;
    let events_bus = crate::event::EventBus::new(64);
    let mut bus_rx = events_bus.subscribe();
    let store = base_store.with_events(events_bus);
    let executable = write_provider_fixture(&root).to_string_lossy().to_string();
    let workspace_root = workspace.parent().unwrap().to_path_buf();
    let config = Arc::new(Config {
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
            provider_prewarm: false,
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
    });
    let supervisor =
        ConversationSupervisor::new(config, store.clone(), ConversationEventHub::default());
    let manifest = supervisor
        .create_owned("owner-a", ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    // Seed read position before injecting the manifest fault so the fault hits
    // the opening batch (`message.created` + `turn.started`) specifically.
    let _ = store.ensure_read_initialized(&manifest.id).await;
    while bus_rx.try_recv().is_ok() {}

    // Fail the opening batch's manifest write AFTER journal commit succeeds.
    store.fail_next_manifest_write();
    let mut sub = supervisor.subscribe(&manifest.id);

    let turn_id = supervisor
        .prompt_owned(
            "owner-a",
            &manifest.id,
            ConversationPrompt {
                client_request_id: Some("req-manifest-err".to_owned()),
                text: "run even if manifest mirror failed".to_owned(),
                model: None,
                reasoning_effort: None,
                permission_mode: None,
                work_mode: None,
                permission_profile: None,
                sandbox_mode: None,
                approval_policy: None,
                skills: Vec::new(),
                content: Vec::new(),
                after_plan: None,
                replan: None,
            },
        )
        .await
        .expect("committed opening batch must still spawn and run the turn");

    // Wait for the spawned turn to finish executing (proving it was NOT left
    // stranded as an unexecuted turn).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut saw_terminal = false;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(500), sub.recv()).await {
            Ok(Ok(event)) if event.event_type == "turn.completed" => {
                assert_eq!(event.payload["turnId"], turn_id);
                saw_terminal = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => {
                let history = store.complete_history(&manifest.id).await.unwrap();
                if history
                    .iter()
                    .any(|ev| ev.event_type == "turn.completed" && ev.payload["turnId"] == turn_id)
                {
                    saw_terminal = true;
                    break;
                }
            }
        }
    }
    assert!(
        saw_terminal,
        "committed turn must execute to completion after opening manifest write failure"
    );

    // Verify `conversation.list.updated` was still emitted for the `Running`
    // status transition even though the opening manifest write failed.
    let mut saw_running_list_update = false;
    while let Ok(event) = bus_rx.try_recv() {
        if event.event_type == "conversation.list.updated"
            && event.payload["conversationId"] == manifest.id
            && event.payload["status"] == "running"
        {
            saw_running_list_update = true;
        }
    }
    assert!(
        saw_running_list_update,
        "expected conversation.list.updated(running) even when opening manifest write failed"
    );

    // Verify `journal_has_turn_event` tri-state:
    // - Ok(true) when recorded
    // - Ok(false) when absent
    // - Err(_) when digest/read fails (never collapsed into false)
    assert!(supervisor
        .journal_has_turn_event(&manifest.id, &turn_id, "turn.completed")
        .await
        .unwrap());
    assert!(!supervisor
        .journal_has_turn_event(&manifest.id, "nonexistent-turn", "turn.completed")
        .await
        .unwrap());
    assert!(supervisor
        .journal_has_turn_event(&manifest.id, &turn_id, "not.a.terminal.event")
        .await
        .is_err());
    assert!(supervisor
        .journal_has_turn_event("nonexistent-conversation-id", &turn_id, "turn.completed")
        .await
        .is_err());

    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
// The held guard is the point: it parks the opening journal write.
#[allow(clippy::await_holding_lock)]
async fn dropped_prompt_future_during_opening_journal_write_completes_turn_and_releases_active() {
    let (root, store, _, workspace) = control_fixture("todex-store04-drop-prompt-future").await;
    let executable = write_provider_fixture(&root).to_string_lossy().to_string();
    let workspace_root = workspace.parent().unwrap().to_path_buf();
    let config = Arc::new(Config {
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
            provider_prewarm: false,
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
    });
    let supervisor =
        ConversationSupervisor::new(config, store.clone(), ConversationEventHub::default());
    let manifest = supervisor
        .create_owned("owner-a", ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    let _ = store.ensure_read_initialized(&manifest.id).await;

    let started_before = store.journal_writes_started();
    let hold = store.hold_journal_writes();

    let prompt_supervisor = supervisor.clone();
    let conv_id = manifest.id.clone();
    let prompt_task = tokio::spawn(async move {
        prompt_supervisor
            .prompt_owned(
                "owner-a",
                &conv_id,
                ConversationPrompt {
                    client_request_id: Some("req-drop-mid-write".to_owned()),
                    text: "complete even if http prompt request drops".to_owned(),
                    model: None,
                    reasoning_effort: None,
                    permission_mode: None,
                    work_mode: None,
                    permission_profile: None,
                    sandbox_mode: None,
                    approval_policy: None,
                    skills: Vec::new(),
                    content: Vec::new(),
                    after_plan: None,
                    replan: None,
                },
            )
            .await
    });

    // Wait until the opening batch write has started and paused on `hold`,
    // which happens AFTER `begin_turn` registered `active`.
    let wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while store.journal_writes_started() <= started_before {
        assert!(
            tokio::time::Instant::now() < wait_deadline,
            "prompt never reached the held opening journal write"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        supervisor.active.contains_key(&manifest.id),
        "turn should be registered in active while opening journal write is held"
    );

    // Drop/cancel the outer HTTP prompt request future while paused in the
    // journal write.
    prompt_task.abort();
    let _ = prompt_task.await;

    // Release the held journal write and verify the detached startup spawns
    // the driver, drives the turn to a terminal event, and releases `active`.
    drop(hold);

    let finish_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut completed_turn_id = None;
    while tokio::time::Instant::now() < finish_deadline {
        if !supervisor.active.contains_key(&manifest.id) {
            let history = store.complete_history(&manifest.id).await.unwrap();
            if let Some(terminal) = history.iter().find(|ev| ev.event_type == "turn.completed") {
                completed_turn_id = terminal
                    .payload
                    .get("turnId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let turn_id = completed_turn_id
        .expect("detached turn must execute to turn.completed after outer prompt future dropped");
    assert!(
        !supervisor.active.contains_key(&manifest.id),
        "active entry must be released once detached turn finishes"
    );
    let history = store.complete_history(&manifest.id).await.unwrap();
    assert!(
        history
            .iter()
            .any(|ev| ev.event_type == "turn.started" && ev.payload["turnId"] == turn_id),
        "expected matching turn.started for completed turn"
    );
    assert_eq!(
        history
            .iter()
            .filter(|ev| ev.event_type == "turn.completed" && ev.payload["turnId"] == turn_id)
            .count(),
        1,
        "expected exactly one turn.completed terminal event"
    );

    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn emit_terminal_with_manifest_failure_commits_once_without_duplicating() {
    let (root, store, _, workspace) = control_fixture("todex-store04-terminal-manifest").await;
    let executable = write_provider_fixture(&root).to_string_lossy().to_string();
    let workspace_root = workspace.parent().unwrap().to_path_buf();
    let config = Arc::new(Config {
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
            provider_prewarm: false,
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
    });
    let supervisor =
        ConversationSupervisor::new(config, store.clone(), ConversationEventHub::default());
    let manifest = supervisor
        .create_owned("owner-a", ProviderKind::Codex, workspace, None, None)
        .await
        .unwrap();
    store
        .append(
            &manifest.id,
            "turn.started",
            json!({ "turnId": "turn-term-1", "provider": "codex" }),
        )
        .await
        .unwrap();

    // Fail the manifest write during terminal emission; journal commit still
    // succeeds, so `emit_terminal` must NOT retry/duplicate or force `Failed`.
    store.fail_next_manifest_write();
    supervisor
        .emit_terminal(
            &manifest.id,
            "turn-term-1",
            "turn.completed",
            json!({ "turnId": "turn-term-1" }),
        )
        .await;

    let history = store.complete_history(&manifest.id).await.unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|ev| ev.event_type == "turn.completed" && ev.payload["turnId"] == "turn-term-1")
            .count(),
        1,
        "terminal event must be written exactly once when manifest mirror write fails"
    );
    assert_ne!(
        store.get(&manifest.id).await.unwrap().status,
        ConversationStatus::Failed,
        "committed terminal event must not force status to Failed"
    );

    let _ = fs::remove_dir_all(root);
}
