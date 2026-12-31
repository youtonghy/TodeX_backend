use super::*;

impl ConversationSupervisor {
    pub(crate) fn store(&self) -> &ConversationStore {
        &self.store
    }

    #[allow(dead_code)]
    pub async fn create(
        &self,
        provider: ProviderKind,
        workspace: PathBuf,
        title: Option<String>,
        provider_profile: Option<String>,
    ) -> Result<ConversationManifest, AppError> {
        self.create_owned("local", provider, workspace, title, provider_profile)
            .await
    }

    pub async fn create_owned(
        &self,
        owner_id: &str,
        provider: ProviderKind,
        workspace: PathBuf,
        title: Option<String>,
        provider_profile: Option<String>,
    ) -> Result<ConversationManifest, AppError> {
        self.create_owned_with_auto_title(
            owner_id,
            provider,
            workspace,
            title,
            provider_profile,
            false,
        )
        .await
    }

    pub async fn create_owned_with_auto_title(
        &self,
        owner_id: &str,
        provider: ProviderKind,
        workspace: PathBuf,
        title: Option<String>,
        provider_profile: Option<String>,
        auto_title: bool,
    ) -> Result<ConversationManifest, AppError> {
        self.create_inner(
            owner_id,
            provider,
            Some(workspace),
            title,
            provider_profile,
            None,
            false,
            None,
            auto_title,
        )
        .await
    }

    /// [`Self::create_owned`] for a private (RAM-only) conversation
    /// (`ephemeral: true`): it needs a workspace and a provider that supports
    /// private conversations ([`ProviderDriver::private_conversations`]).
    #[allow(dead_code)]
    pub async fn create_private_owned(
        &self,
        owner_id: &str,
        provider: ProviderKind,
        workspace: PathBuf,
        title: Option<String>,
        provider_profile: Option<String>,
    ) -> Result<ConversationManifest, AppError> {
        self.create_private_owned_with_auto_title(
            owner_id,
            provider,
            workspace,
            title,
            provider_profile,
            false,
        )
        .await
    }

    pub async fn create_private_owned_with_auto_title(
        &self,
        owner_id: &str,
        provider: ProviderKind,
        workspace: PathBuf,
        title: Option<String>,
        provider_profile: Option<String>,
        auto_title: bool,
    ) -> Result<ConversationManifest, AppError> {
        self.create_inner(
            owner_id,
            provider,
            Some(workspace),
            title,
            provider_profile,
            None,
            true,
            None,
            auto_title,
        )
        .await
    }

    /// [`Self::create_owned`] for an agent-call child of `parent_id`
    /// (`manifest.parentConversationId`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_child_owned(
        &self,
        owner_id: &str,
        provider: ProviderKind,
        workspace: PathBuf,
        title: Option<String>,
        provider_profile: Option<String>,
        parent_id: &str,
        agent_preset: Option<crate::conversation::AgentPresetRef>,
    ) -> Result<ConversationManifest, AppError> {
        // A private conversation's children are private too: what it hands
        // them must not reach the disk either.
        let ephemeral = self.store.get(parent_id).await?.ephemeral;
        self.create_inner(
            owner_id,
            provider,
            Some(workspace),
            title,
            provider_profile,
            Some(parent_id.to_owned()),
            ephemeral,
            agent_preset,
            false,
        )
        .await
    }

    /// Creates a conversation without a user workspace: the daemon makes
    /// `<data_dir>/workspace/<conversation id>` and uses it as the workspace.
    #[allow(dead_code)]
    pub async fn create_scratch_owned(
        &self,
        owner_id: &str,
        provider: ProviderKind,
        title: Option<String>,
        provider_profile: Option<String>,
    ) -> Result<ConversationManifest, AppError> {
        self.create_scratch_owned_with_auto_title(
            owner_id,
            provider,
            title,
            provider_profile,
            false,
        )
        .await
    }

    pub async fn create_scratch_owned_with_auto_title(
        &self,
        owner_id: &str,
        provider: ProviderKind,
        title: Option<String>,
        provider_profile: Option<String>,
        auto_title: bool,
    ) -> Result<ConversationManifest, AppError> {
        self.create_inner(
            owner_id,
            provider,
            None,
            title,
            provider_profile,
            None,
            false,
            None,
            auto_title,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn create_inner(
        &self,
        owner_id: &str,
        provider: ProviderKind,
        workspace: Option<PathBuf>,
        title: Option<String>,
        provider_profile: Option<String>,
        parent_conversation_id: Option<String>,
        ephemeral: bool,
        agent_preset: Option<crate::conversation::AgentPresetRef>,
        auto_title: bool,
    ) -> Result<ConversationManifest, AppError> {
        validate_owner_id(owner_id)?;
        if ephemeral && workspace.is_none() {
            return Err(AppError::InvalidRequest(
                "a private conversation needs a workspace; scratchWorkspace cannot be private"
                    .to_owned(),
            ));
        }
        let validate = |workspace: &Path| {
            validate_workspace_directory_text(
                &self.config.workspace_access_roots(),
                workspace.to_str().ok_or_else(|| {
                    AppError::InvalidRequest("workspace path is not UTF-8".to_owned())
                })?,
            )
        };
        let validated = workspace.as_deref().map(validate).transpose()?;
        let driver = self.registry.driver(provider)?;
        if ephemeral && driver.private_conversations().is_none() {
            return Err(AppError::InvalidRequest(format!(
                "provider {} does not support private conversations",
                provider.as_str()
            )));
        }
        let descriptor = driver.descriptor();
        if !descriptor.available {
            return Err(AppError::ProviderUnavailable(
                descriptor
                    .unavailable_reason
                    .unwrap_or_else(|| format!("provider {} is unavailable", provider.as_str())),
            ));
        }
        let provider_profile = normalize_profile(provider, provider_profile, &descriptor.profiles)?;
        let title = title
            .map(|title| title.trim().chars().take(200).collect::<String>())
            .filter(|title| !title.is_empty());
        let mut manifest = ConversationManifest::new(
            provider,
            validated.unwrap_or_default(),
            title,
            provider_profile,
        );
        if workspace.is_none() {
            let folder = self.config.scratch_workspace_root().join(&manifest.id);
            tokio::fs::create_dir_all(&folder).await?;
            manifest.workspace = validate(&folder)?;
            manifest.scratch_workspace = true;
        }
        manifest.owner_id = owner_id.to_owned();
        manifest.parent_conversation_id = parent_conversation_id;
        manifest.agent_preset = agent_preset;
        manifest.ephemeral = ephemeral;
        manifest.title_auto = auto_title;
        manifest.workspace_id = Some(stable_workspace_id(&manifest.workspace));
        let scratch_folder = manifest
            .scratch_workspace
            .then(|| manifest.workspace.clone());
        let manifest = match self.store.create(manifest).await {
            Ok(manifest) => manifest,
            Err(error) => {
                // The folder is still empty; do not leave it orphaned.
                if let Some(folder) = scratch_folder {
                    let _ = tokio::fs::remove_dir(folder).await;
                }
                return Err(error);
            }
        };
        self.emit(
            &manifest.id,
            "conversation.created",
            json!({
                "provider": provider,
                "workspace": manifest.workspace,
                "providerProfile": manifest.provider_profile,
            }),
        )
        .await?;
        self.store.get(&manifest.id).await
    }

    pub async fn list(&self) -> Result<Vec<ConversationManifest>, AppError> {
        self.store.list().await
    }

    pub async fn list_owned(&self, owner_id: &str) -> Result<Vec<ConversationManifest>, AppError> {
        validate_owner_id(owner_id)?;
        self.store.list_owned(owner_id).await
    }

    pub async fn list_owned_snapshot(
        &self,
        owner_id: &str,
        include_children: bool,
    ) -> Result<crate::conversation::ConversationListSnapshot, AppError> {
        validate_owner_id(owner_id)?;
        self.store
            .list_owned_snapshot(owner_id, include_children)
            .await
    }

    pub async fn get(&self, conversation_id: &str) -> Result<ConversationManifest, AppError> {
        self.store.get(conversation_id).await
    }

    /// `detail` for a log line, or only `code` for a private conversation:
    /// provider errors can quote its content (stderr excerpts, prompts).
    pub(super) fn loggable(
        &self,
        conversation_id: &str,
        code: &str,
        detail: &dyn std::fmt::Display,
    ) -> String {
        if self.store.is_ephemeral(conversation_id) {
            code.to_owned()
        } else {
            detail.to_string()
        }
    }

    /// Whether `conversation_id` is a private (RAM-only) conversation that
    /// still exists.
    pub fn is_private(&self, conversation_id: &str) -> bool {
        self.store.is_ephemeral(conversation_id)
    }

    pub async fn get_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<ConversationManifest, AppError> {
        let manifest = self.get(conversation_id).await?;
        ensure_owner(&manifest, owner_id)?;
        Ok(manifest)
    }

    /// `conversation.read`: the owner's devices have seen the conversation
    /// up to `sequence` (its newest event when absent). Reading needs no
    /// write access to history, so legacy read-only conversations take it
    /// too. Returns the read position in effect and whether it moved.
    pub async fn mark_read_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        sequence: Option<u64>,
    ) -> Result<(u64, bool), AppError> {
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        self.store
            .advance_read(conversation_id, sequence.unwrap_or(manifest.last_sequence))
            .await
    }

    /// [`Self::get_owned`] for an operation that writes history: legacy
    /// plaintext conversations are read-only (`HISTORY_READ_ONLY`,
    /// docs/history-encryption.md §8).
    pub async fn writable_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<ConversationManifest, AppError> {
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        self.store.ensure_not_legacy(conversation_id).await?;
        Ok(manifest)
    }

    /// Rejects a conversation workspace that is no longer an existing
    /// directory inside the configured (or scratch) workspace roots.
    pub(super) fn validate_workspace(&self, workspace: &Path) -> Result<(), AppError> {
        crate::workspace_paths::validate_workspace_directory(
            &self.config.workspace_access_roots(),
            workspace,
        )
        .map(drop)
    }

    pub async fn update_metadata_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        title: Option<Option<String>>,
        archived: Option<bool>,
    ) -> Result<ConversationManifest, AppError> {
        // Archiving only touches the manifest; renaming writes a new title.
        let manifest = if title.is_some() {
            self.writable_owned(owner_id, conversation_id).await?
        } else {
            self.get_owned(owner_id, conversation_id).await?
        };
        let updated = self
            .store
            .update_metadata(&manifest.id, title, archived)
            .await?;
        // An archived conversation is not sent later; its held items stay
        // queued under a user pause.
        if archived == Some(true) && updated.schedule.is_some() {
            self.cancel_schedule(&manifest.id).await?;
            return self.store.get(&manifest.id).await;
        }
        Ok(updated)
    }

    pub async fn delete_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<ConversationManifest, AppError> {
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        if self.active.contains_key(conversation_id)
            || matches!(
                manifest.status,
                ConversationStatus::Running | ConversationStatus::WaitingPermission
            )
        {
            return Err(AppError::Conflict(
                "active conversation cannot be deleted".to_owned(),
            ));
        }
        let driver = self.registry.driver(manifest.provider)?;
        driver
            .shutdown_session_with_reason(&manifest.id, "conversation_deleted")
            .await;
        self.store.delete(&manifest.id).await?;
        self.release_removed(&manifest, None).await;
        Ok(manifest)
    }

    /// Releases what a removed conversation still holds outside its
    /// directory: the provider session (when `shutdown_reason` is set; a
    /// caller may have shut it down before removing), the follow-up queue,
    /// the agent MCP grant and the event hub channel. Shared by every
    /// deletion path so none of them leaks a resident process or a live
    /// subscription.
    pub(super) async fn release_removed(
        &self,
        manifest: &ConversationManifest,
        shutdown_reason: Option<&str>,
    ) {
        if let Some(reason) = shutdown_reason {
            match self.registry.driver(manifest.provider) {
                Ok(driver) => {
                    driver
                        .shutdown_session_with_reason(&manifest.id, reason)
                        .await
                }
                Err(error) => tracing::warn!(
                    conversation_id = %manifest.id,
                    error = %error,
                    "no driver to shut down the session of a removed conversation"
                ),
            }
        }
        self.follow_up_queues.remove(&manifest.id);
        self.prewarm_sinks.remove(&manifest.id);
        if manifest.ephemeral {
            crate::private_dirs::root().remove_conversation(&manifest.id);
        }
        self.revoke_agent_mcp(&manifest.id).await;
        self.remove_checkpoints(manifest).await;
        if let Some(hooks) = self.hooks() {
            hooks.conversation_removed(manifest);
        }
        // Close the broadcast channel so live websocket subscriptions exit
        // instead of holding their per-connection slot forever.
        self.hub.remove(&manifest.id);
    }

    // Its tests are Unix-only.
    #[cfg(all(test, unix))]
    pub async fn replay(
        &self,
        conversation_id: &str,
        after_sequence: u64,
        limit: usize,
    ) -> Result<ConversationReplay, AppError> {
        self.store
            .replay(conversation_id, after_sequence, limit)
            .await
    }

    /// Forward replay page; encrypted records carry the ciphertext of
    /// `detail` (see [`ConversationStore::replay_detail`]).
    pub async fn replay_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        after_sequence: u64,
        limit: usize,
        detail: ReplayDetail,
    ) -> Result<ConversationReplay, AppError> {
        self.get_owned(owner_id, conversation_id).await?;
        self.store
            .replay_detail(conversation_id, after_sequence, limit, detail)
            .await
    }

    pub async fn replay_before_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        before_sequence: u64,
        limit: usize,
        detail: ReplayDetail,
    ) -> Result<ConversationReplay, AppError> {
        self.get_owned(owner_id, conversation_id).await?;
        self.store
            .replay_before_detail(conversation_id, before_sequence, limit, detail)
            .await
    }

    /// Turn outline page of an owned conversation; see
    /// [`ConversationStore::user_messages`].
    pub async fn user_messages_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        after_sequence: u64,
        before_sequence: Option<u64>,
        limit: usize,
        detail: ReplayDetail,
    ) -> Result<UserMessagePage, AppError> {
        self.get_owned(owner_id, conversation_id).await?;
        self.store
            .user_messages(
                conversation_id,
                after_sequence,
                before_sequence,
                limit,
                detail,
            )
            .await
    }

    #[allow(dead_code)]
    pub async fn prompt(
        &self,
        conversation_id: &str,
        text: String,
        model: Option<String>,
    ) -> Result<String, AppError> {
        self.prompt_owned(
            "local",
            conversation_id,
            ConversationPrompt {
                client_request_id: None,
                text,
                model,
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
    }

    pub async fn prompt_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        prompt: ConversationPrompt,
    ) -> Result<String, AppError> {
        self.writable_owned(owner_id, conversation_id).await?;
        let request_guard = self.request_gate(conversation_id).lock_owned().await;
        // Queue delivery goes through `prompt_inner` and is not refused.
        self.ensure_not_scheduled(conversation_id).await?;
        self.prompt_with_queue_item_guarded(
            owner_id,
            conversation_id,
            prompt,
            None,
            Some(request_guard),
        )
        .await
    }

    pub(super) fn request_gate(&self, conversation_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.request_gates
            .entry(conversation_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(super) async fn prompt_inner(
        &self,
        owner_id: &str,
        conversation_id: &str,
        prompt: ConversationPrompt,
    ) -> Result<String, AppError> {
        self.prompt_with_queue_item(owner_id, conversation_id, prompt, None)
            .await
    }

    pub(super) async fn prompt_with_queue_item(
        &self,
        owner_id: &str,
        conversation_id: &str,
        prompt: ConversationPrompt,
        queued: Option<follow_ups::FollowUpItem>,
    ) -> Result<String, AppError> {
        self.prompt_with_queue_item_guarded(owner_id, conversation_id, prompt, queued, None)
            .await
    }

    async fn prompt_with_queue_item_guarded(
        &self,
        owner_id: &str,
        conversation_id: &str,
        prompt: ConversationPrompt,
        queued: Option<follow_ups::FollowUpItem>,
        request_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<String, AppError> {
        // Every prompt path (direct, retry, queue delivery) passes here;
        // `save_request` checks again under the conversation lock.
        self.store.ensure_not_legacy(conversation_id).await?;
        let request_fingerprint = prompt_fingerprint(&prompt)?;
        let request_snapshot = prompt.clone();
        let fingerprint_key = self.store.fingerprint_key()?;
        let ConversationPrompt {
            client_request_id,
            text,
            model,
            reasoning_effort,
            skills,
            content,
            permission_mode,
            work_mode,
            permission_profile,
            sandbox_mode,
            approval_policy,
            after_plan,
            replan,
        } = prompt;
        if client_request_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 200)
        {
            return Err(AppError::InvalidRequest(
                "clientRequestId must contain 1 to 200 bytes".to_owned(),
            ));
        }
        let text = text.trim().to_owned();
        if text.is_empty() && skills.is_empty() && content.is_empty() {
            return Err(AppError::InvalidRequest(
                "prompt cannot be empty".to_owned(),
            ));
        }
        if text.len() > MAX_PROMPT_BYTES {
            return Err(AppError::InvalidRequest(format!(
                "prompt exceeds {MAX_PROMPT_BYTES} bytes"
            )));
        }
        let manifest = self.store.get(conversation_id).await?;
        ensure_owner(&manifest, owner_id)?;
        self.validate_workspace(&manifest.workspace)?;
        if let Some(request_id) = client_request_id.as_deref() {
            // The digest names the first message recorded under this id and
            // any native queue/steer control that delivered its text; only
            // those events are read for their payloads.
            let (previous, control) = self
                .store
                .digest(conversation_id, |digest| {
                    (
                        digest.client_request(request_id).map(|facts| facts.first),
                        digest.text_control(request_id),
                    )
                })
                .await?;
            if let Some(previous) = previous {
                let previous = self.recorded_event(conversation_id, previous).await?;
                let matches = if let Some(recorded) = previous
                    .payload
                    .get("requestFingerprint")
                    .and_then(Value::as_str)
                {
                    fingerprint_matches(recorded, &request_fingerprint, fingerprint_key.as_deref())
                } else {
                    // Native queue/steering deliveries have an original durable control,
                    // rather than a prompt snapshot. Recognize exactly that text-only
                    // submission so reconnect cannot execute its tools a second time.
                    // An encrypted control keeps only the MAC of its text.
                    let control_text = match control {
                        Some(sequence) => {
                            let event = self.recorded_event(conversation_id, sequence).await?;
                            let control = &event.payload["control"];
                            match (control["text"].as_str(), control["textMac"].as_str()) {
                                (Some(text), _) => Some(request_snapshot.text == text),
                                (None, Some(mac)) => Some(
                                    fingerprint_key
                                        .as_deref()
                                        .is_some_and(|key| key.mac(&request_snapshot.text) == mac),
                                ),
                                (None, None) => None,
                            }
                        }
                        None => None,
                    };
                    if let Some(text_matches) = control_text {
                        text_matches
                            && request_snapshot.content.is_empty()
                            && request_snapshot.skills.is_empty()
                            && request_snapshot.model.is_none()
                            && request_snapshot.reasoning_effort.is_none()
                            && request_snapshot.permission_mode.is_none()
                            && request_snapshot.work_mode.is_none()
                            && request_snapshot.permission_profile.is_none()
                            && request_snapshot.sandbox_mode.is_none()
                            && request_snapshot.approval_policy.is_none()
                            && request_snapshot.after_plan.is_none()
                            && request_snapshot.replan.is_none()
                    } else if let Some(saved) = self.store.last_request(conversation_id).await? {
                        let plain = saved_request(&request_snapshot, None)?;
                        let sealed = saved_request(&request_snapshot, fingerprint_key.as_deref())?;
                        saved.get("turnId") == previous.payload.get("turnId")
                            && saved
                                .get("request")
                                .is_some_and(|request| *request == plain || *request == sealed)
                    } else {
                        false
                    }
                };
                if !matches {
                    return Err(AppError::Conflict(
                        "clientRequestId was already used with different or unverifiable input."
                            .to_owned(),
                    ));
                }
                if let Some(turn_id) = previous.payload.get("turnId").and_then(Value::as_str) {
                    return Ok(turn_id.to_owned());
                }
                return Err(AppError::Conflict(
                    "Request was recorded but its execution state is unknown.".to_owned(),
                ));
            }
        }
        let (content_text, driver_content) = prepare_prompt_content(
            &manifest.workspace,
            manifest.ephemeral.then_some(manifest.id.as_str()),
            content,
        )
        .await?;
        let loaded_skills = self.load_prompt_skills(&manifest, &skills).await?;
        let raw_prompt_text = text.clone();
        let mut user_text = if text.is_empty() && !skills.is_empty() {
            "请使用已选择的 Skill。".to_owned()
        } else {
            text
        };
        if !content_text.is_empty() {
            if !user_text.is_empty() {
                user_text.push_str("\n\n");
            }
            user_text.push_str(&content_text);
        }
        let injected = loaded_skills
            .iter()
            .map(|skill| (skill.name.clone(), skill.content.clone()))
            .collect::<Vec<_>>();
        let mut provider_text = provider_prompt_text(manifest.provider, &user_text, &injected);
        let restore_note = self.restore_notes.contains_key(conversation_id);
        if restore_note {
            provider_text.insert_str(0, checkpoints::RESTORE_NOTE);
        }
        if provider_text.len() > MAX_PROMPT_BYTES {
            return Err(AppError::InvalidRequest(format!(
                "prompt exceeds {MAX_PROMPT_BYTES} bytes after skill injection"
            )));
        }
        let effective_permissions = crate::provider::types::resolve_execution_config(
            manifest.provider,
            permission_mode.as_deref(),
            work_mode.as_deref(),
            permission_profile.as_deref(),
            sandbox_mode.as_deref(),
            approval_policy.as_deref(),
        )?;
        if let Some(after_plan) = &after_plan {
            crate::provider::types::validate_after_plan(
                manifest.provider,
                after_plan,
                &effective_permissions,
            )?;
        }
        if let Some(replan) = &replan {
            crate::provider::types::validate_replan(
                manifest.provider,
                replan,
                &effective_permissions,
            )?;
        }
        let driver = self.registry.driver(manifest.provider)?;
        let descriptor = driver.descriptor();
        if !descriptor.available {
            return Err(AppError::ProviderUnavailable(
                descriptor
                    .unavailable_reason
                    .unwrap_or_else(|| "provider is unavailable".to_owned()),
            ));
        }
        let provider_state = self.store.provider_state(conversation_id).await?;
        let agent_mcp = self.turn_agent_mcp(&manifest).await;

        let mut snapshot_files = Vec::new();
        for item in &driver_content {
            let path = match item {
                DriverPromptContent::File { path } | DriverPromptContent::LocalImage { path } => {
                    path
                }
                DriverPromptContent::Image { .. } => continue,
            };
            snapshot_files.push(RequestFileFingerprint {
                path: path.clone(),
                sha256: fingerprint_file(path).await?,
            });
        }
        for skill in &loaded_skills {
            // The skill's whole file, as read (UTF-8, unmodified) for injection.
            snapshot_files.push(RequestFileFingerprint {
                path: skill.path.clone(),
                sha256: sha256_hex(skill.content.as_bytes()),
            });
        }
        // Detach the critical section (register `active` -> commit opening
        // batch -> spawn driver, or clean up `active` on uncommitted failure)
        // from the caller's request future so cancelling/dropping the HTTP
        // prompt request can never abort mid-startup between committing
        // `turn.started` and spawning the driver (or releasing `active`).
        let supervisor = self.clone();
        let owner_id = owner_id.to_owned();
        let conversation_id = conversation_id.to_owned();
        tokio::spawn(async move {
            let _request_guard = request_guard;
            let (turn_id, cancel_rx) = supervisor.begin_turn(&conversation_id, &manifest).await?;
            let mut active_guard = StartupActiveGuard::new(&supervisor.active, &conversation_id);
            if restore_note {
                supervisor.restore_notes.remove(&conversation_id);
            }
            supervisor.checkpoint_baseline(&manifest).await;

            let sealed_key = fingerprint_key
                .as_deref()
                .filter(|_| supervisor.store.history_encrypted());
            let (saved_request, request_sealed) =
                saved_request(&request_snapshot, sealed_key)
                    .map(|saved| (saved, sealed_key.is_some()))?;
            supervisor
                .store
                .save_request(
                    &conversation_id,
                    &json!({
                        "schemaVersion": 1,
                        "turnId": turn_id,
                        "request": saved_request,
                        "files": snapshot_files,
                    }),
                )
                .await?;
            // The user message, the injected skills and the turn start are
            // journalled with one write and one sync.
            let mut opening = vec![(
                "message.created".to_owned(),
                user_message_payload(
                    &turn_id,
                    client_request_id.as_deref(),
                    &request_fingerprint,
                    &user_text,
                    request_sealed.then_some(&request_snapshot),
                ),
            )];
            if !injected.is_empty() {
                opening.push((
                    "skill.injected".to_owned(),
                    json!({
                        "turnId": turn_id,
                        "skills": injected.iter().map(|(name, content)| json!({
                            "name": name,
                            "bytes": content.len(),
                        })).collect::<Vec<_>>(),
                    }),
                ));
            }
            opening.push((
                "turn.started".to_owned(),
                json!({
                    "turnId": turn_id,
                    "clientRequestId": client_request_id,
                    "provider": manifest.provider,
                    "requestedPermissions": {
                        "permissionMode": permission_mode,
                        "workMode": work_mode,
                        "profile": permission_profile,
                        "sandboxMode": sandbox_mode,
                        "approvalPolicy": approval_policy
                    },
                    "effectivePermissions": effective_permissions,
                    "configurationStatus": "validated"
                }),
            ));
            if let Err(error) = supervisor.store.ensure_read_initialized(&conversation_id).await {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    error = %error,
                    "read position before turn start was not initialized"
                );
            }
            let committed = supervisor
                .store
                .append_many_and_publish_outcome(&conversation_id, opening, &supervisor.hub)
                .await?;
            if let Some(error) = committed.manifest_error {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    turn_id,
                    error = %error,
                    "turn opening events committed to journal, but manifest write failed; continuing turn execution with dirty manifest healing"
                );
            }

            tracing::info!(
                conversation_id = %conversation_id,
                skill_count = injected.len(),
                prompt_bytes = provider_text.len(),
                "provider prompt includes injected skill context"
            );

            if manifest.title_auto && !manifest.ephemeral {
                let prompt_for_title = if !raw_prompt_text.trim().is_empty() {
                    raw_prompt_text
                } else {
                    user_text.clone()
                };
                if !prompt_for_title.trim().is_empty() {
                    let data_dir = supervisor.config.data_dir.clone();
                    let store = supervisor.store.clone();
                    let conv_id = manifest.id.clone();
                    tokio::spawn(async move {
                        let settings = match tokio::task::spawn_blocking(move || {
                            crate::auto_title::load(&data_dir)
                        })
                        .await
                        {
                            Ok(Ok(settings)) => settings,
                            Ok(Err(error)) => {
                                tracing::warn!(
                                    conversation_id = %conv_id,
                                    error = %error,
                                    "failed to load auto-title settings"
                                );
                                return;
                            }
                            Err(_) => return,
                        };
                        if !settings.should_auto_generate() {
                            return;
                        }
                        match crate::auto_title::generate(&settings, &prompt_for_title, None).await {
                            Ok(title) => {
                                if let Err(error) = store.update_auto_title(&conv_id, &title).await {
                                    tracing::warn!(
                                        conversation_id = %conv_id,
                                        error = %error,
                                        "failed to save generated conversation title"
                                    );
                                }
                            }
                            Err(error) => {
                                tracing::debug!(
                                    conversation_id = %conv_id,
                                    error = %error,
                                    "auto-title generation skipped or failed"
                                );
                            }
                        }
                    });
                }
            }

            active_guard.disarm();
            supervisor.spawn_turn(SpawnTurn {
                owner_id,
                turn_id: turn_id.clone(),
                client_request_id,
                manifest,
                provider_state,
                agent_mcp,
                effective_permissions,
                driver,
                prompt: DriverPrompt {
                    turn_id: turn_id.clone(),
                    text: provider_text,
                    content: driver_content,
                    skills: loaded_skills,
                    model,
                    reasoning_effort,
                    permission_mode,
                    work_mode,
                    permission_profile,
                    sandbox_mode,
                    approval_policy,
                    after_plan,
                    replan,
                },
                cancel: cancel_rx,
                adopt: None,
                queued,
            });
            Ok::<_, AppError>(turn_id)
        })
        .await
        .map_err(|error| AppError::Anyhow(anyhow::anyhow!("turn startup task failed: {error}")))?
    }

    /// Registers `conversation_id`'s new turn as running once its workspace
    /// is still accessible. Fails when a turn already runs there.
    pub(super) async fn begin_turn(
        &self,
        conversation_id: &str,
        manifest: &ConversationManifest,
    ) -> Result<(String, watch::Receiver<bool>), AppError> {
        let cli_start_permit = self
            .start_permits(manifest.provider, manifest.provider_profile.as_deref())
            .await;
        let turn_id = format!("turn_{}", Uuid::new_v4().simple());
        let (cancel, cancel_rx) = watch::channel(false);
        match self.active.entry(conversation_id.to_owned()) {
            Entry::Occupied(entry) => {
                return Err(AppError::Conflict(format!(
                    "conversation {conversation_id} is already running turn {}",
                    entry.get().turn_id
                )));
            }
            Entry::Vacant(entry) => {
                entry.insert(ActiveTurn {
                    turn_id: turn_id.clone(),
                    cancel,
                    provider: manifest.provider,
                    provider_profile: manifest.provider_profile.clone(),
                });
            }
        }
        drop(cli_start_permit);
        if let Err(error) = self.validate_workspace(&manifest.workspace) {
            self.active.remove(conversation_id);
            return Err(error);
        }
        Ok((turn_id, cancel_rx))
    }

    /// Runs a journalled, registered turn's driver in the background and
    /// journals its terminal event.
    pub(super) fn spawn_turn(&self, turn: SpawnTurn) {
        let SpawnTurn {
            owner_id,
            turn_id,
            client_request_id,
            manifest,
            provider_state,
            agent_mcp,
            effective_permissions,
            driver,
            prompt: driver_prompt,
            cancel: cancel_rx,
            adopt,
            queued,
        } = turn;
        let conversation_id = manifest.id.clone();
        let checkpoint_target = (manifest.workspace.clone(), manifest.ephemeral);
        // The turn has started: TodeX's own MCP tools follow its permission
        // mode until it ends (then they fall back to asking).
        if let Some(agent_mcp) = &self.agent_mcp {
            agent_mcp.record_turn_mode(
                &conversation_id,
                &effective_permissions.permission_mode,
                &effective_permissions.work_mode,
            );
        }
        let provider_work =
            self.provider_work_handle(owner_id, conversation_id.clone(), manifest.provider);
        let supervisor = self.clone();
        let spawned_turn_id = turn_id;
        let cleanup = ActiveTurnCleanup {
            active: self.active.clone(),
            conversation_id: conversation_id.clone(),
            agent_mcp: self.agent_mcp.clone(),
        };
        tokio::spawn(async move {
            let cleanup = cleanup;
            let activity = ProviderActivity::new();
            let sink = DriverEventSink::new(
                supervisor.store.clone(),
                supervisor.hub.clone(),
                supervisor.permissions.clone(),
                conversation_id.clone(),
            )
            .with_turn_id(spawned_turn_id.clone())
            .with_activity(activity.clone())
            .with_quota(supervisor.quota.clone());
            if let Some((_, warm)) = supervisor.prewarm_sinks.remove(&conversation_id) {
                warm.hand_over(&sink).await;
            }
            let instructions = supervisor.session_instructions(&manifest).await;
            let driver_context = DriverContext {
                manifest,
                provider_state: provider_state.clone(),
                agent_mcp,
                instructions,
                handles: TurnHandles {
                    mode: supervisor
                        .agent_mcp
                        .clone()
                        .map(|agent_mcp| TurnModeHandle {
                            agent_mcp,
                            conversation_id: conversation_id.clone(),
                        }),
                    provider_work: Some(provider_work),
                    adopt,
                },
            };
            // The driver runs in its own task so a panic surfaces as a
            // JoinError here and still produces a terminal event.
            let mut driver_task = tokio::spawn(async move {
                driver
                    .run_turn(driver_context, driver_prompt, sink, cancel_rx)
                    .await
            });
            let mut idle_timeout = None;
            let outcome = match supervisor.provider_idle_timeout {
                None => (&mut driver_task).await,
                Some(limit) => tokio::select! {
                    outcome = &mut driver_task => outcome,
                    () = supervisor.wait_for_provider_idle(&conversation_id, &activity, limit) => {
                        idle_timeout = Some(limit);
                        supervisor
                            .stop_idle_turn(&conversation_id, &spawned_turn_id, limit, driver_task)
                            .await
                    }
                },
            };
            let preflight_error = match &outcome {
                Ok(Err(error)) if error.is_claude_region_error() => Some(error.to_string()),
                _ => None,
            };
            if let (Some(item), Some(message)) = (queued, preflight_error) {
                supervisor
                    .restore_region_blocked_follow_up(&conversation_id, item, message)
                    .await;
            }
            let terminal = supervisor
                .finish_turn(
                    &conversation_id,
                    &spawned_turn_id,
                    client_request_id,
                    provider_state,
                    outcome,
                    idle_timeout,
                )
                .await;
            // While the turn still holds the conversation, so the next one
            // cannot change the files before they are snapshotted.
            supervisor
                .checkpoint_turn(
                    &conversation_id,
                    &checkpoint_target.0,
                    checkpoint_target.1,
                    &spawned_turn_id,
                    terminal,
                )
                .await;
            // The queue's next prompt needs the conversation released first.
            drop(cleanup);
            supervisor.schedule_after_turn(conversation_id, Some(spawned_turn_id), terminal);
        });
    }

    /// Lets a driver open provider-initiated turns for the conversation and
    /// report the background work its process lost.
    pub(super) fn provider_work_handle(
        &self,
        owner_id: String,
        conversation_id: String,
        provider: ProviderKind,
    ) -> ProviderWorkHandle {
        let supervisor = self.clone();
        let lost = (supervisor.clone(), conversation_id.clone(), provider);
        ProviderWorkHandle::new(move |work| {
            let supervisor = supervisor.clone();
            let owner_id = owner_id.clone();
            let conversation_id = conversation_id.clone();
            Box::pin(async move {
                supervisor
                    .start_provider_turn(&owner_id, &conversation_id, work)
                    .await
            })
        })
        .with_lost(move |work| {
            let (supervisor, conversation_id, provider) = lost.clone();
            Box::pin(async move {
                supervisor
                    .journal_lost_work(&conversation_id, provider, &work.task_ids, work.reason)
                    .await;
            })
        })
    }

    /// Opens a turn for work the provider started on its own after the
    /// conversation's last turn ended: no user message, the last turn's
    /// launch settings, and `trigger: "provider"` on `turn.started`. Refused
    /// like a prompt when the conversation is busy, gone, read-only or its
    /// workspace is no longer accessible; the driver then stops the work.
    pub(crate) async fn start_provider_turn(
        &self,
        owner_id: &str,
        conversation_id: &str,
        work: ProviderWork,
    ) -> Result<(), AppError> {
        self.writable_owned(owner_id, conversation_id).await?;
        let request_guard = self.request_gate(conversation_id).lock_owned().await;
        self.store.ensure_not_legacy(conversation_id).await?;
        let manifest = self.store.get(conversation_id).await?;
        ensure_owner(&manifest, owner_id)?;
        self.validate_workspace(&manifest.workspace)?;
        let ProviderWork {
            adoption,
            settings,
            trigger,
        } = work;
        let effective_permissions = crate::provider::types::resolve_execution_config(
            manifest.provider,
            settings.permission_mode.as_deref(),
            settings.work_mode.as_deref(),
            settings.permission_profile.as_deref(),
            settings.sandbox_mode.as_deref(),
            settings.approval_policy.as_deref(),
        )?;
        let driver = self.registry.driver(manifest.provider)?;
        let provider_state = self.store.provider_state(conversation_id).await?;
        let agent_mcp = self.turn_agent_mcp(&manifest).await;
        let supervisor = self.clone();
        let owner_id = owner_id.to_owned();
        let conversation_id = conversation_id.to_owned();
        tokio::spawn(async move {
            let _request_guard = request_guard;
            let (turn_id, cancel_rx) = supervisor.begin_turn(&conversation_id, &manifest).await?;
            let mut active_guard = StartupActiveGuard::new(&supervisor.active, &conversation_id);
            let started = json!({
                "turnId": turn_id, "clientRequestId": null, "provider": manifest.provider,
                "requestedPermissions": { "permissionMode": settings.permission_mode, "workMode": settings.work_mode, "profile": settings.permission_profile, "sandboxMode": settings.sandbox_mode, "approvalPolicy": settings.approval_policy },
                "effectivePermissions": effective_permissions, "configurationStatus": "validated",
                "trigger": "provider", "triggerDetail": trigger,
            });
            if let Err(error) = supervisor.store.ensure_read_initialized(&conversation_id).await {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    error = %error,
                    "read position before provider turn start was not initialized"
                );
            }
            let committed = supervisor
                .store
                .append_many_and_publish_outcome(
                    &conversation_id,
                    vec![("turn.started".to_owned(), started)],
                    &supervisor.hub,
                )
                .await?;
            if let Some(error) = committed.manifest_error {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    turn_id,
                    error = %error,
                    "provider-initiated turn.started committed to journal, but manifest write failed; continuing turn execution with dirty manifest healing"
                );
            }
            tracing::info!(
                conversation_id = %conversation_id,
                "provider started work on its own; opened a turn for it"
            );
            active_guard.disarm();
            supervisor.spawn_turn(SpawnTurn {
                owner_id,
                turn_id: turn_id.clone(),
                client_request_id: None,
                manifest,
                provider_state,
                agent_mcp,
                effective_permissions,
                driver,
                prompt: DriverPrompt {
                    turn_id,
                    text: String::new(),
                    content: Vec::new(),
                    skills: Vec::new(),
                    ..settings
                },
                cancel: cancel_rx,
                adopt: Some(adoption),
                queued: None,
            });
            Ok::<_, AppError>(())
        })
        .await
        .map_err(|error| AppError::Anyhow(anyhow::anyhow!("provider turn startup task failed: {error}")))?
    }

    /// Journals exactly one terminal event for a turn whose driver task ended,
    /// including a driver that panicked.
    pub(super) async fn finish_turn(
        &self,
        conversation_id: &str,
        turn_id: &str,
        client_request_id: Option<String>,
        provider_state: ProviderState,
        outcome: Result<Result<DriverTurnResult, AppError>, tokio::task::JoinError>,
        idle_timeout: Option<Duration>,
    ) -> &'static str {
        let (event_type, payload) = match (outcome, idle_timeout) {
            // However the driver wound down, the watchdog stopped this turn.
            (outcome, Some(limit)) => {
                match outcome {
                    Ok(Ok(_)) | Ok(Err(AppError::TurnCancelled)) => {}
                    Ok(Err(error)) => {
                        let error = self.loggable(conversation_id, error.code(), &error);
                        tracing::warn!(conversation_id, turn_id, error = %error, "provider driver failed while stopping an idle turn")
                    }
                    Err(error) => {
                        let error = self.loggable(conversation_id, "INTERNAL", &error);
                        tracing::warn!(conversation_id, turn_id, error = %error, "provider driver task ended abnormally while stopping an idle turn")
                    }
                }
                let message = idle_timeout_message(limit);
                self.record_provider_error(conversation_id, provider_state, &message)
                    .await;
                (
                    "turn.failed",
                    json!({
                        "turnId": turn_id,
                        "clientRequestId": client_request_id,
                        "code": "PROVIDER_IDLE_TIMEOUT",
                        "message": message,
                    }),
                )
            }
            (Ok(Ok(result)), None) => (
                if result.cancelled {
                    "turn.cancelled"
                } else {
                    "turn.completed"
                },
                json!({
                    "turnId": turn_id,
                    "clientRequestId": client_request_id,
                    "stopReason": result.stop_reason,
                    "nativeSessionId": result.native_session_id,
                }),
            ),
            (Ok(Err(AppError::TurnCancelled)), None) => (
                "turn.cancelled",
                json!({
                    "turnId": turn_id,
                    "clientRequestId": client_request_id,
                    "stopReason": "cancelled",
                    "nativeSessionId": Value::Null,
                }),
            ),
            (Ok(Err(error)), None) => {
                let message = error.to_string();
                self.record_provider_error(conversation_id, provider_state, &message)
                    .await;
                let mut payload = json!({
                    "turnId": turn_id,
                    "clientRequestId": client_request_id,
                    "code": error.code(),
                    "message": message,
                });
                if let Some(region) = error.claude_region() {
                    payload["region"] = json!(region);
                }
                ("turn.failed", payload)
            }
            (Err(error), None) => {
                let (code, message) = driver_task_failure(error);
                let logged = self.loggable(conversation_id, code, &message);
                tracing::error!(
                    conversation_id,
                    turn_id,
                    code,
                    message = %logged,
                    "provider driver task failed"
                );
                self.record_provider_error(conversation_id, provider_state, &message)
                    .await;
                (
                    "turn.failed",
                    json!({
                        "turnId": turn_id,
                        "clientRequestId": client_request_id,
                        "code": code,
                        "message": message,
                    }),
                )
            }
        };
        self.emit_terminal(conversation_id, turn_id, event_type, payload)
            .await;
        // Seal a large active journal file at the turn boundary while its DEK
        // is in memory (docs/history-encryption.md §4.1); never on shutdown,
        // where the conversion could not finish anyway.
        if !self.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
            self.store.seal_after_turn(conversation_id).await;
        }
        event_type
    }

    /// Resolves once the turn's provider has been silent for `limit` while no
    /// permission dialog of this conversation is waiting on the user.
    pub(super) async fn wait_for_provider_idle(
        &self,
        conversation_id: &str,
        activity: &ProviderActivity,
        limit: Duration,
    ) {
        loop {
            let idle = activity.idle_for();
            if idle < limit {
                sleep(limit - idle).await;
                continue;
            }
            if !self.permissions.has_pending(conversation_id) {
                return;
            }
            // Resolving the dialog emits permission.resolved, which restarts
            // the idle clock; until then poll at a coarse interval.
            sleep(limit.min(IDLE_WATCHDOG_RECHECK)).await;
        }
    }

    /// Cancels an idle turn through its normal cancellation path and waits
    /// for the driver, aborting it (which kills its process) if it does not
    /// wind down in time.
    pub(super) async fn stop_idle_turn(
        &self,
        conversation_id: &str,
        turn_id: &str,
        limit: Duration,
        mut driver_task: tokio::task::JoinHandle<Result<DriverTurnResult, AppError>>,
    ) -> Result<Result<DriverTurnResult, AppError>, tokio::task::JoinError> {
        tracing::warn!(
            conversation_id,
            turn_id,
            idle_secs = limit.as_secs(),
            "provider produced no output within the idle timeout; stopping the turn"
        );
        if let Some(active) = self
            .active
            .get(conversation_id)
            .filter(|active| active.turn_id == turn_id)
        {
            // The receiver lives in the driver task; a closed channel means it
            // is already finishing, which the join below observes.
            let _ = active.cancel.send(true);
        }
        match tokio::time::timeout(IDLE_TURN_STOP_GRACE, &mut driver_task).await {
            Ok(outcome) => outcome,
            Err(_) => {
                tracing::error!(
                    conversation_id,
                    turn_id,
                    "provider driver ignored cancellation after the idle timeout; aborting it"
                );
                driver_task.abort();
                driver_task.await
            }
        }
    }

    pub(super) async fn record_provider_error(
        &self,
        conversation_id: &str,
        provider_state: ProviderState,
        message: &str,
    ) {
        // A driver may have persisted a new native session or an extension
        // switch during this turn. Do not roll it back.
        let mut state = match self.store.provider_state(conversation_id).await {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(conversation_id, error = %error, "failed to reload provider state; recording the error on the turn's snapshot");
                provider_state
            }
        };
        state.last_error = Some(message.chars().take(1000).collect());
        if let Err(error) = self.store.save_provider_state(conversation_id, state).await {
            tracing::error!(conversation_id, error = %error, "failed to persist provider error state");
        }
    }

    /// A terminal event is what returns a conversation to idle, so a transient
    /// store failure is retried. A retry first checks whether the previous
    /// attempt reached the journal before failing, so it never duplicates.
    pub(super) async fn emit_terminal(
        &self,
        conversation_id: &str,
        turn_id: &str,
        event_type: &str,
        payload: Value,
    ) {
        let journal_state_uncertain = std::sync::atomic::AtomicBool::new(false);
        let result = retry_with_backoff(&TERMINAL_EVENT_RETRY_DELAYS, |attempt| {
            let payload = payload.clone();
            let journal_state_uncertain = &journal_state_uncertain;
            async move {
                if attempt > 0 {
                    match self
                        .journal_has_turn_event(conversation_id, turn_id, event_type)
                        .await
                    {
                        Ok(true) => {
                            journal_state_uncertain
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                            return Ok(());
                        }
                        Ok(false) => {
                            journal_state_uncertain
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                        }
                        Err(error) => {
                            journal_state_uncertain
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            return Err(error);
                        }
                    }
                }
                match self
                    .store
                    .append_many_and_publish_outcome(
                        conversation_id,
                        vec![(event_type.to_owned(), payload)],
                        &self.hub,
                    )
                    .await
                {
                    Ok(committed) => {
                        if let Some(error) = committed.manifest_error {
                            tracing::warn!(
                                conversation_id,
                                turn_id,
                                event_type,
                                error = %error,
                                "terminal turn event committed to journal, but manifest write failed; relying on dirty manifest healing"
                            );
                        }
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
        })
        .await;
        if let Err(error) = result {
            if journal_state_uncertain.load(std::sync::atomic::Ordering::SeqCst) {
                tracing::error!(
                    conversation_id,
                    turn_id,
                    event_type,
                    error = %error,
                    "unable to confirm whether terminal turn event reached the journal; skipping forced Failed status so recovery reconciles from the journal"
                );
                return;
            }
            match self
                .journal_has_turn_event(conversation_id, turn_id, event_type)
                .await
            {
                Ok(true) => return,
                Err(check_error) => {
                    tracing::error!(
                        conversation_id,
                        turn_id,
                        event_type,
                        error = %error,
                        check_error = %check_error,
                        "failed to persist terminal turn event and could not confirm journal state; skipping forced Failed status so recovery reconciles from the journal"
                    );
                    return;
                }
                Ok(false) => {}
            }
            tracing::error!(
                conversation_id,
                turn_id,
                event_type,
                error = %error,
                "failed to persist terminal turn event; restart recovery closes the turn in the journal"
            );
            if let Err(error) = self
                .store
                .set_status(conversation_id, ConversationStatus::Failed)
                .await
            {
                tracing::error!(
                    conversation_id,
                    error = %error,
                    "failed to mark the conversation failed after losing its terminal event"
                );
            }
        }
    }

    pub(super) async fn journal_has_turn_event(
        &self,
        conversation_id: &str,
        turn_id: &str,
        event_type: &str,
    ) -> Result<bool, AppError> {
        let recorded = self
            .store
            .digest(conversation_id, |digest| {
                digest.has_turn_terminal(turn_id, event_type)
            })
            .await
            .and_then(|recorded| {
                recorded.ok_or_else(|| {
                    AppError::InvalidRequest(format!(
                        "{event_type} is not a turn terminal event the journal digest tracks"
                    ))
                })
            });
        if let Err(error) = &recorded {
            tracing::warn!(
                conversation_id,
                error = %error,
                "failed to read the journal before retrying a terminal event"
            );
        }
        recorded
    }

    #[allow(dead_code)]
    pub async fn cancel(&self, conversation_id: &str) -> Result<(), AppError> {
        self.cancel_owned("local", conversation_id, None)
            .await
            .map(drop)
    }

    /// Signals the conversation's active turn to stop. With
    /// `expected_turn_id`, only that turn is stopped: a request that names a
    /// turn which already ended (or another one) must not cancel whatever
    /// runs now, so it reports the active turn instead. Without it, whatever
    /// is active stops, and an idle conversation is a no-op.
    pub async fn cancel_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<CancelOutcome, AppError> {
        ensure_owner(&self.store.get(conversation_id).await?, owner_id)?;
        // The map guard is held from the comparison through the send, so the
        // named turn cannot end and be replaced in between.
        let Some(active) = self.active.get(conversation_id) else {
            return Ok(match expected_turn_id {
                Some(_) => CancelOutcome::NotActive {
                    active_turn_id: None,
                },
                None => CancelOutcome::Signalled,
            });
        };
        if expected_turn_id.is_some_and(|expected| expected != active.turn_id) {
            return Ok(CancelOutcome::NotActive {
                active_turn_id: Some(active.turn_id.clone()),
            });
        }
        active
            .cancel
            .send(true)
            .map_err(|_| AppError::Conflict("turn has already stopped".to_owned()))?;
        Ok(CancelOutcome::Signalled)
    }

    pub async fn cancel_workspace_owned(
        &self,
        owner_id: &str,
        workspace: &Path,
    ) -> Result<usize, AppError> {
        let mut cancelled = 0;
        for manifest in self.list_owned(owner_id).await? {
            if manifest.workspace != workspace {
                continue;
            }
            if let Some(active) = self.active.get(&manifest.id) {
                if active.cancel.send(true).is_ok() {
                    cancelled += 1;
                }
            }
            // Workspace deletion also stops resident extensions that are
            // running between model turns.
            self.registry
                .driver(manifest.provider)?
                .shutdown_session_with_reason(&manifest.id, "workspace_access_revoked")
                .await;
        }
        Ok(cancelled)
    }

    pub fn subscribe(
        &self,
        conversation_id: &str,
    ) -> tokio::sync::broadcast::Receiver<crate::conversation::SharedConversationEvent> {
        self.hub.subscribe(conversation_id)
    }

    pub(super) async fn load_prompt_skills(
        &self,
        manifest: &ConversationManifest,
        skills: &[PromptSkillRef],
    ) -> Result<Vec<DriverSkill>, AppError> {
        let resource_ids = skills
            .iter()
            .map(|skill| skill.resource_id.as_str())
            .collect::<Vec<_>>();
        // One scan of the skill roots serves every selected skill.
        let resources = self
            .catalog
            .skill_resources(manifest.provider, manifest.workspace.clone(), &resource_ids)
            .await?;
        let mut injected = Vec::new();
        for (skill, resource) in skills.iter().zip(resources) {
            if !resource.descriptor.valid || !resource.descriptor.active {
                return Err(AppError::InvalidRequest(format!(
                    "skill {} is not active",
                    resource.descriptor.name
                )));
            }
            if let Some(name) = skill.name.as_deref() {
                if !name.trim().is_empty() && name.trim() != resource.descriptor.name {
                    return Err(AppError::InvalidRequest(format!(
                        "skill name '{name}' does not match resource {}",
                        resource.descriptor.name
                    )));
                }
            }
            injected.push(DriverSkill {
                name: resource.descriptor.name,
                path: resource.descriptor.path,
                content: resource.content,
            });
        }
        Ok(injected)
    }

    pub(super) async fn emit(
        &self,
        conversation_id: &str,
        event_type: &str,
        payload: Value,
    ) -> Result<(), AppError> {
        self.store
            .append_and_publish(conversation_id, event_type, payload, &self.hub)
            .await?;
        Ok(())
    }

    /// The journal event a digest lookup named. Journals keep every sequence
    /// (compaction and salvage only replace records in place), so a missing
    /// one means the journal was cut back underneath the lookup.
    pub(super) async fn recorded_event(
        &self,
        conversation_id: &str,
        sequence: u64,
    ) -> Result<crate::conversation::ConversationEvent, AppError> {
        self.store
            .event_at(conversation_id, sequence)
            .await?
            .ok_or_else(|| {
                AppError::Conflict(format!(
                    "conversation {conversation_id} no longer holds journal event {sequence}"
                ))
            })
    }
}

/// Removes the `active` entry registered by `begin_turn` if startup fails or
/// panics before handing ownership to `spawn_turn`.
struct StartupActiveGuard {
    active: Arc<DashMap<String, ActiveTurn>>,
    conversation_id: Option<String>,
}

impl StartupActiveGuard {
    fn new(active: &Arc<DashMap<String, ActiveTurn>>, conversation_id: &str) -> Self {
        Self {
            active: Arc::clone(active),
            conversation_id: Some(conversation_id.to_owned()),
        }
    }

    fn disarm(&mut self) {
        self.conversation_id = None;
    }
}

impl Drop for StartupActiveGuard {
    fn drop(&mut self) {
        if let Some(conversation_id) = self.conversation_id.take() {
            self.active.remove(&conversation_id);
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct RequestFileFingerprint {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) async fn fingerprint_file(path: &Path) -> Result<String, AppError> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    // On the heap: a buffer held across `.await` is stored inline in this
    // future and from there in every caller's (`prompt_inner` and the
    // WebSocket, REST and follow-up queue paths above it). The inline 64 KiB
    // array made each of those futures 64 KiB larger, and unoptimized builds
    // keep several stack copies per frame, overflowing the 2 MiB worker stack.
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let length = file.read(&mut buffer).await?;
        if length == 0 {
            break;
        }
        hasher.update(&buffer[..length]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The text that names a prompt's attachments, and the items the driver
/// gets. `private_conversation` names a private conversation, whose private
/// upload folder prompt files may also come from.
pub(super) async fn prepare_prompt_content(
    workspace: &Path,
    private_conversation: Option<&str>,
    content: Vec<PromptContentRef>,
) -> Result<(String, Vec<DriverPromptContent>), AppError> {
    if content.len() > MAX_PROMPT_CONTENT_ITEMS {
        return Err(AppError::InvalidRequest(format!(
            "prompt content allows at most {MAX_PROMPT_CONTENT_ITEMS} items"
        )));
    }
    let workspace = tokio::fs::canonicalize(workspace).await?;
    let mut text = Vec::new();
    let mut driver_content = Vec::new();
    let mut image_bytes = 0usize;
    for item in content {
        match item {
            PromptContentRef::Text { text: value } => {
                if !value.trim().is_empty() {
                    text.push(value);
                }
            }
            PromptContentRef::LocalImage { path } => {
                let path = canonical_workspace_file(&workspace, private_conversation, path).await?;
                ensure_image_file(&path)?;
                let file_bytes =
                    usize::try_from(tokio::fs::metadata(&path).await?.len()).unwrap_or(usize::MAX);
                image_bytes = image_bytes.saturating_add(file_bytes);
                ensure_image_budget(image_bytes)?;
                // Only the path goes to the agent, which opens the file itself:
                // inlined, a few MiB of images would not fit a protocol frame.
                text.push(format!("Attached image: {}", path.display()));
                driver_content.push(DriverPromptContent::LocalImage { path });
            }
            PromptContentRef::Image { data, mime_type } => {
                let mime_type = mime_type.trim().to_ascii_lowercase();
                if !matches!(
                    mime_type.as_str(),
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                ) {
                    return Err(AppError::InvalidRequest(format!(
                        "unsupported prompt image MIME type {mime_type:?}"
                    )));
                }
                let data = data.trim();
                let remaining = MAX_PROMPT_IMAGE_BYTES.saturating_sub(image_bytes);
                let max_encoded_len = remaining.saturating_add(2) / 3 * 4 + 4;
                if data.len() > max_encoded_len {
                    return Err(AppError::InvalidRequest(format!(
                        "prompt images exceed {MAX_PROMPT_IMAGE_BYTES} decoded bytes"
                    )));
                }
                let bytes = BASE64_STANDARD.decode(data).map_err(|error| {
                    AppError::InvalidRequest(format!("invalid prompt image base64: {error}"))
                })?;
                image_bytes = image_bytes.saturating_add(bytes.len());
                ensure_image_budget(image_bytes)?;
                driver_content.push(DriverPromptContent::Image {
                    data: BASE64_STANDARD.encode(bytes),
                    mime_type,
                });
            }
            PromptContentRef::File { path, name } => {
                let path = canonical_workspace_file(&workspace, private_conversation, path).await?;
                let fallback = path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("file");
                let name = name.as_deref().unwrap_or(fallback).trim().to_owned();
                if name.is_empty() || name.len() > 255 || name.contains(['\r', '\n']) {
                    return Err(AppError::InvalidRequest(
                        "prompt file name is invalid".to_owned(),
                    ));
                }
                let relative = path.strip_prefix(&workspace).unwrap_or(&path);
                // Named in the text for every provider: none hands a typed file
                // item to the model (Codex `mention` items select apps only).
                text.push(format!("Attached file: @{}", relative.display()));
                driver_content.push(DriverPromptContent::File { path });
            }
        }
    }
    Ok((text.join("\n\n"), driver_content))
}

/// Whether `canonical` is a prompt upload: in the shared upload directory or
/// in the private upload folder of `private_conversation`, or a file on this
/// machine linked into either (`POST /v2/uploads/link`).
pub(super) async fn is_uploaded(private_conversation: Option<&str>, canonical: &Path) -> bool {
    if private_conversation
        .is_some_and(|id| crate::private_dirs::root().contains_upload(id, canonical))
        || crate::prompt_uploads::contains(canonical).await
    {
        return true;
    }
    if let Some(id) = private_conversation {
        let uploads = crate::private_dirs::root()
            .conversation_path(id)
            .join(crate::private_dirs::UPLOADS_DIR);
        if crate::prompt_uploads::is_linked(&uploads, canonical).await {
            return true;
        }
    }
    crate::prompt_uploads::is_linked(&crate::prompt_uploads::upload_root(), canonical).await
}

/// `path` canonicalized, when it is a regular file inside `workspace` or
/// the prompt upload directory (or `private_conversation`'s private one),
/// or a linked file.
pub(super) async fn canonical_workspace_file(
    workspace: &Path,
    private_conversation: Option<&str>,
    path: PathBuf,
) -> Result<PathBuf, AppError> {
    let candidate = if path.is_absolute() {
        path
    } else {
        workspace.join(path)
    };
    let canonical = tokio::fs::canonicalize(&candidate).await.map_err(|error| {
        AppError::InvalidRequest(format!(
            "prompt file {} is not readable: {error}",
            candidate.display()
        ))
    })?;
    // Files uploaded with the prompt live outside the workspace, in the
    // upload directory the drivers let the agents read.
    if !canonical.starts_with(workspace) && !is_uploaded(private_conversation, &canonical).await {
        return Err(AppError::InvalidRequest(
            "prompt files must stay inside the trusted workspace".to_owned(),
        ));
    }
    if !tokio::fs::metadata(&canonical).await?.is_file() {
        return Err(AppError::InvalidRequest(format!(
            "prompt path {} is not a regular file",
            canonical.display()
        )));
    }
    Ok(canonical)
}

pub(super) fn ensure_image_budget(bytes: usize) -> Result<(), AppError> {
    if bytes <= MAX_PROMPT_IMAGE_BYTES {
        Ok(())
    } else {
        Err(AppError::InvalidRequest(format!(
            "prompt images exceed {MAX_PROMPT_IMAGE_BYTES} decoded bytes"
        )))
    }
}

/// Refuses a file whose extension is not an image type agents can open.
pub(super) fn ensure_image_file(path: &Path) -> Result<(), AppError> {
    match path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp") => Ok(()),
        _ => Err(AppError::InvalidRequest(format!(
            "unsupported prompt image file {}",
            path.display()
        ))),
    }
}

/// Whether a running turn executes `binary`, the CLI of `cli_provider`: its
/// own provider's CLI, or a configured profile launching the same executable.
pub(super) fn turn_runs_cli(
    agent: &crate::config::AgentConfig,
    turn_provider: ProviderKind,
    turn_profile: Option<&str>,
    cli_provider: ProviderKind,
    binary: &str,
) -> bool {
    if turn_provider == cli_provider {
        return true;
    }
    if !profile(turn_provider).profile_required {
        return false;
    }
    turn_profile
        .and_then(|name| agent.acp_profiles.get(name))
        .is_some_and(|profile| same_executable(&profile.command, binary))
}

/// The prompt text a provider receives: providers that load selected skills
/// natively get the user text alone, the others the skills inlined.
pub(super) fn provider_prompt_text(
    provider: ProviderKind,
    user_text: &str,
    injected: &[(String, String)],
) -> String {
    match profile(provider).skill_injection {
        SkillInjection::Native => user_text.to_owned(),
        SkillInjection::PromptText => compose_prompt_with_skills(user_text, injected),
    }
}

pub(crate) fn compose_prompt_with_skills(user_text: &str, skills: &[(String, String)]) -> String {
    if skills.is_empty() {
        return user_text.to_owned();
    }
    let mut composed = String::from(
        "The following skills are attached to this request. Follow their instructions.\n",
    );
    for (name, content) in skills {
        composed.push_str("\n<skill name=\"");
        composed.push_str(name);
        composed.push_str("\">\n");
        composed.push_str(content);
        composed.push_str("\n</skill>\n");
    }
    composed.push('\n');
    composed.push_str(user_text);
    composed
}

pub(super) fn validate_owner_id(owner_id: &str) -> Result<(), AppError> {
    if owner_id.trim().is_empty() || owner_id.len() > 256 {
        Err(AppError::InvalidRequest("owner id is invalid".to_owned()))
    } else {
        Ok(())
    }
}
