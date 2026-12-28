use super::*;

impl ConversationSupervisor {
    /// Descriptors without running capability probes.
    #[cfg(all(test, unix))]
    pub fn providers(&self) -> Vec<ProviderDescriptor> {
        self.registry.descriptors()
    }

    /// The `/v2/providers` list, in `ProviderKind` order. Each driver's
    /// capability probes (cached, single-flight) run first, all drivers in
    /// parallel, so each entry reflects them.
    pub async fn providers_snapshot(&self) -> Vec<ProviderSnapshot> {
        futures_util::future::join_all(self.registry.drivers().map(|driver| async move {
            driver.refresh_control_capabilities().await;
            ProviderSnapshot::of(driver.as_ref())
        }))
        .await
    }

    pub fn has_active_turns(&self) -> bool {
        !self.active.is_empty()
    }

    /// Whether some follow-up queue holds items, paused or not: they exist
    /// only in memory, so a restart would destroy them.
    pub fn has_pending_follow_ups(&self) -> bool {
        self.follow_up_queues
            .iter()
            .any(|queue| queue.holds_items())
    }

    pub fn has_active_turns_for_cli(&self, cli: ManagedCli) -> bool {
        let provider = cli.provider_kind();
        let binary = cli.binary(&self.config);
        self.active.iter().any(|entry| {
            let turn = entry.value();
            turn_runs_cli(
                &self.config.agent,
                turn.provider,
                turn.provider_profile.as_deref(),
                provider,
                binary,
            )
        })
    }

    pub async fn models_live(
        &self,
        provider: ProviderKind,
        workspace: &Path,
    ) -> Result<Vec<ProviderModelDescriptor>, AppError> {
        Ok(self
            .models_catalog_live(provider, workspace, true)
            .await?
            .models)
    }

    pub async fn models_catalog_live(
        &self,
        provider: ProviderKind,
        workspace: &Path,
        include_more: bool,
    ) -> Result<crate::provider::types::ProviderModelCatalog, AppError> {
        let _cli_permit = self.try_discovery_permits(provider, None)?;
        self.validate_workspace(workspace)?;
        let driver = self.registry.driver(provider)?;
        tokio::time::timeout(
            driver.discovery_timeout(),
            driver.discover_model_catalog(workspace, include_more),
        )
        .await
        .map_err(|_| {
            AppError::ProviderUnavailable(format!(
                "{} model discovery timed out",
                provider.as_str()
            ))
        })?
    }

    pub async fn image_input_live(
        &self,
        provider: ProviderKind,
        workspace: &Path,
        profile: Option<&str>,
        model: Option<&str>,
    ) -> Result<ProviderImageInputCapability, AppError> {
        let descriptor = self.registry.driver(provider)?.descriptor();
        let (image_input, source, reason) = match descriptor.capabilities.image_input_mode {
            ImageInputMode::Always => (true, "provider".to_owned(), None),
            ImageInputMode::Model => {
                let models = self.models_live(provider, workspace).await?;
                let selected = model
                    .and_then(|id| models.iter().find(|candidate| candidate.id == id))
                    .or_else(|| models.iter().find(|candidate| candidate.is_default));
                match selected {
                    Some(selected) => (
                        selected.image_input.unwrap_or(false),
                        "model".to_owned(),
                        (!selected.image_input.unwrap_or(false)).then(|| {
                            format!("model '{}' does not support image input", selected.id)
                        }),
                    ),
                    None => (
                        false,
                        "model".to_owned(),
                        Some("the selected model's image capability is unknown".to_owned()),
                    ),
                }
            }
            ImageInputMode::Profile => {
                let _cli_permit = self.try_discovery_permits(provider, profile)?;
                self.validate_workspace(workspace)?;
                let driver = self.registry.driver(provider)?;
                let image_input = tokio::time::timeout(
                    driver.discovery_timeout(),
                    driver.discover_image_input(workspace, profile),
                )
                .await
                .map_err(|_| {
                    AppError::ProviderUnavailable(format!(
                        "{} image capability discovery timed out",
                        provider.as_str()
                    ))
                })??;
                (
                    image_input,
                    "profile".to_owned(),
                    (!image_input).then(|| {
                        "the selected ACP profile does not advertise image input".to_owned()
                    }),
                )
            }
        };
        Ok(ProviderImageInputCapability {
            provider,
            profile: profile.map(ToOwned::to_owned),
            model: model.map(ToOwned::to_owned),
            image_input,
            source,
            reason,
        })
    }

    pub async fn commands_live(
        &self,
        provider: ProviderKind,
        workspace: &Path,
    ) -> Result<Vec<ProviderCommandDescriptor>, AppError> {
        let _cli_permit = self.try_discovery_permits(provider, None)?;
        self.validate_workspace(workspace)?;
        let driver = self.registry.driver(provider)?;
        tokio::time::timeout(
            driver.discovery_timeout(),
            driver.discover_commands(workspace),
        )
        .await
        .map_err(|_| {
            AppError::ProviderUnavailable(format!(
                "{} command discovery timed out",
                provider.as_str()
            ))
        })?
    }

    /// A conversation query must use its authorized manifest, never a client's
    /// independently supplied provider or workspace. Only the owning worker may
    /// read the resident provider's stdout.
    pub async fn conversation_commands_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Value, AppError> {
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        let _cli_permit =
            self.try_discovery_permits(manifest.provider, manifest.provider_profile.as_deref())?;
        self.validate_workspace(&manifest.workspace)?;
        let driver = self.registry.driver(manifest.provider)?;
        let catalog = tokio::time::timeout(driver.discovery_timeout(), async {
            if let Some(catalog) = driver.session_commands(&manifest.id).await? {
                Ok(json!({
                    "provider": manifest.provider, "conversationId": manifest.id,
                    "runtimeId": catalog.runtime_id, "commands": catalog.commands,
                    "catalogSource": "session", "source": "provider-session",
                    "fetchedAt": jiff::Timestamp::now().to_rfc3339(),
                }))
            } else {
                let commands = driver.discover_commands(&manifest.workspace).await?;
                Ok(json!({
                    "provider": manifest.provider, "conversationId": manifest.id,
                    "commands": commands, "catalogSource": "discovery",
                    "source": "provider-discovery", "fetchedAt": jiff::Timestamp::now().to_rfc3339(),
                }))
            }
        })
        .await
        .map_err(|_| {
            AppError::ProviderUnavailable("Conversation command discovery timed out".to_owned())
        })?;
        catalog
    }

    /// Closes idle resident sessions for `provider` belonging to `owner_id` so
    /// newly saved provider/account config and models take effect immediately.
    /// Does nothing when `provider` currently has an active turn, and skips
    /// conversations with pending follow-ups, pending permissions, or
    /// ephemeral/private state whose context would be lost on restart.
    pub async fn restart_idle_for_provider(
        &self,
        owner_id: &str,
        provider: ProviderKind,
    ) -> Result<Value, AppError> {
        let cli = ManagedCli::from_provider(provider);
        let has_active = || {
            cli.map(|c| self.has_active_turns_for_cli(c))
                .unwrap_or_else(|| {
                    self.active
                        .iter()
                        .any(|entry| entry.value().provider == provider)
                })
        };
        if has_active() {
            return Ok(json!({
                "restarted": false,
                "stoppedCount": 0,
                "skippedBusy": true,
            }));
        }
        let driver = self.registry.driver(provider)?;
        let candidates = driver.idle_session_ids().await;
        let mut stopped_count = 0usize;
        let mut skipped_busy = false;
        for conversation_id in candidates {
            let Ok(_guard) = self.request_gate(&conversation_id).try_lock_owned() else {
                skipped_busy = true;
                continue;
            };
            if self.active.contains_key(&conversation_id)
                || self.permissions.has_pending(&conversation_id)
                || self
                    .follow_up_queues
                    .get(&conversation_id)
                    .is_some_and(|queue| queue.holds_items())
            {
                skipped_busy = true;
                continue;
            }
            let Ok(manifest) = self.get_owned(owner_id, &conversation_id).await else {
                continue;
            };
            if manifest.ephemeral || manifest.provider != provider {
                continue;
            }
            driver
                .shutdown_session_with_reason(&conversation_id, "config_changed")
                .await;
            stopped_count += 1;
        }
        Ok(json!({
            "restarted": stopped_count > 0,
            "stoppedCount": stopped_count,
            "skippedBusy": skipped_busy,
        }))
    }

    pub async fn stop_runtime_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Value, AppError> {
        let _guard = self.request_gate(conversation_id).lock_owned().await;
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        // Closing a runtime is distinct from aborting its current model turn.
        // The worker closes pending dialogs and reports any interrupted turn.
        self.registry
            .driver(manifest.provider)?
            .stop_runtime(&manifest.id)
            .await
    }

    /// Stops the background tasks a conversation's session runs while it
    /// waits between turns (`conversation.backgroundTasks.stop`), and
    /// journals them as ended so clients stop waiting on them. Refused
    /// while a turn runs: its Stop (`conversation.cancel`) comes first, so a
    /// late request never stops work the user did not see waiting.
    pub async fn stop_background_tasks_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Value, AppError> {
        let manifest = self.writable_owned(owner_id, conversation_id).await?;
        let driver = self.registry.driver(manifest.provider)?;
        if !driver.supports_background_task_stop() {
            return Err(AppError::Unsupported(
                "This provider cannot stop background tasks.".to_owned(),
            ));
        }
        if self.active.contains_key(&manifest.id) {
            return Err(AppError::Conflict(
                "A turn is running; stop the turn first".to_owned(),
            ));
        }
        let stopped = driver.stop_background_tasks(&manifest.id).await?;
        if !stopped.is_empty() {
            self.journal_lost_work(&manifest.id, manifest.provider, &stopped, "user_stopped")
                .await;
        }
        Ok(json!({ "conversationId": manifest.id, "stoppedTaskIds": stopped }))
    }

    /// Starts the conversation's provider process ahead of its next prompt,
    /// prepared with the settings of its last request (`conversation.warm`).
    /// Best effort: `Ok(Some(reason))` when it was skipped, `Ok(None)` when
    /// it warmed. Only an unknown conversation or another owner's is an
    /// error. Nothing is journalled and the manifest is not touched.
    pub async fn warm_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Option<&'static str>, AppError> {
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        if !self.config.agent.provider_prewarm {
            return Ok(Some("disabled"));
        }
        if self
            .shutting_down
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(Some("busy"));
        }
        if self.active.contains_key(conversation_id) {
            return Ok(Some("running"));
        }
        if manifest
            .schedule
            .as_ref()
            .is_some_and(crate::conversation::ConversationSchedule::is_active)
        {
            return Ok(Some("scheduled"));
        }
        match self.store.ensure_not_legacy(conversation_id).await {
            Ok(()) => {}
            Err(AppError::HistoryReadOnly) => return Ok(Some("read_only")),
            Err(error) => return Err(error),
        }
        let driver = self.registry.driver(manifest.provider)?;
        if !driver.descriptor().available {
            return Ok(Some("unavailable"));
        }
        let Ok(_slot) = self.prewarms.clone().try_acquire_owned() else {
            return Ok(Some("busy"));
        };
        // An install or upgrade of the CLI, or a cleanup, holds a lock
        // exclusively; never wait for it. An admission check only: the guard is dropped before the provider
        // is awaited. Tokio's RwLock is write-preferring, so a queued writer
        // (`cleanup_expired`, a CLI upgrade) would otherwise block every
        // prompt's read behind a slow warm for up to PREWARM_TIMEOUT. The
        // re-check after the warm covers a conversation removed meanwhile.
        if self
            .try_discovery_permits(manifest.provider, manifest.provider_profile.as_deref())
            .is_err()
        {
            return Ok(Some("busy"));
        }
        if let Err(error) = self.validate_workspace(&manifest.workspace) {
            tracing::debug!(conversation_id, error = %error, "prewarm skipped: workspace unavailable");
            return Ok(Some("workspace_unavailable"));
        }
        let provider_state = self.store.provider_state(conversation_id).await?;
        let settings = self.warm_settings(&manifest).await?;
        let agent_mcp = self.turn_agent_mcp(&manifest).await;
        let sink = DriverEventSink::new(
            self.store.clone(),
            self.hub.clone(),
            self.permissions.clone(),
            conversation_id,
        )
        .muted();
        let instructions = self.session_instructions(&manifest).await;
        let context = DriverContext {
            manifest,
            provider_state,
            agent_mcp,
            instructions,
            handles: Default::default(),
        };
        // Registered before the provider is awaited, so a turn submitted
        // during the warm (or after a timeout) still takes its events over.
        // An older prewarm's sink, which a resident process may still use,
        // is handed over to this one.
        if let Some(previous) = self
            .prewarm_sinks
            .insert(conversation_id.to_owned(), sink.clone())
        {
            previous.hand_over(&sink).await;
        }
        let warmed = tokio::time::timeout(
            PREWARM_TIMEOUT,
            driver.prewarm(context, settings, sink.clone()),
        )
        .await;
        // The conversation may have been deleted or expired, or the daemon
        // may have started shutting down, while the provider started: stop
        // what the warm revived instead of leaving it resident.
        let shutting_down = self
            .shutting_down
            .load(std::sync::atomic::Ordering::Acquire);
        let deleted = matches!(
            self.store.get(conversation_id).await,
            Err(AppError::NotFound(_))
        );
        if shutting_down || deleted {
            driver
                .shutdown_session_with_reason(conversation_id, "conversation_deleted")
                .await;
            self.revoke_agent_mcp(conversation_id).await;
            self.prewarm_sinks.remove(conversation_id);
            return if deleted {
                Err(AppError::NotFound(format!(
                    "conversation {conversation_id}"
                )))
            } else {
                Ok(Some("busy"))
            };
        }
        Ok(match warmed {
            Ok(Ok(outcome)) => outcome.reason(),
            Ok(Err(
                error @ (AppError::ClaudeRegionUnverified | AppError::ClaudeRegionUnsupported(_)),
            )) => {
                return Err(error);
            }
            Ok(Err(error)) => {
                tracing::warn!(conversation_id, error = %error, "provider prewarm failed");
                Some("failed")
            }
            Err(_) => Some("timeout"),
        })
    }

    /// The settings of the conversation's last request (model, reasoning
    /// effort, permission and work mode), or the provider defaults when
    /// there is none or they no longer validate.
    pub(super) async fn warm_settings(
        &self,
        manifest: &ConversationManifest,
    ) -> Result<DriverPrompt, AppError> {
        let request = self
            .store
            .last_request(&manifest.id)
            .await?
            .and_then(|snapshot| snapshot.get("request").cloned())
            .unwrap_or_default();
        let field = |name: &str| request.get(name).and_then(Value::as_str).map(str::to_owned);
        let mut settings = DriverPrompt {
            turn_id: format!("prewarm_{}", Uuid::new_v4().simple()),
            text: String::new(),
            content: Vec::new(),
            skills: Vec::new(),
            model: field("model"),
            reasoning_effort: field("reasoningEffort"),
            permission_mode: field("permissionMode"),
            work_mode: field("workMode"),
            permission_profile: field("permissionProfile"),
            sandbox_mode: field("sandboxMode"),
            approval_policy: field("approvalPolicy"),
            after_plan: None,
            replan: None,
        };
        if crate::provider::types::resolve_execution_config(
            manifest.provider,
            settings.permission_mode.as_deref(),
            settings.work_mode.as_deref(),
            settings.permission_profile.as_deref(),
            settings.sandbox_mode.as_deref(),
            settings.approval_policy.as_deref(),
        )
        .is_err()
        {
            settings.permission_mode = None;
            settings.work_mode = None;
            settings.permission_profile = None;
            settings.sandbox_mode = None;
            settings.approval_policy = None;
        }
        Ok(settings)
    }
}
