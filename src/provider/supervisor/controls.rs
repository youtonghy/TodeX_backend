use super::*;

impl ConversationSupervisor {
    /// Re-submit the latest prompt with its saved settings. With history
    /// encryption on the saved request holds no prompt text, so the client
    /// sends the decrypted original as `prompt`; it must match the MAC the
    /// request recorded. While encryption is off and the saved request has
    /// its text, `prompt` is ignored.
    pub async fn retry_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        client_request_id: Option<String>,
        prompt_text: Option<String>,
        retry_content: Option<Vec<PromptContentRef>>,
    ) -> Result<String, AppError> {
        self.writable_owned(owner_id, conversation_id).await?;
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        self.ensure_not_scheduled(conversation_id).await?;
        let latest = match self
            .store
            .digest(conversation_id, |digest| digest.last_user_message())
            .await?
        {
            Some(sequence) => self.store.event_at(conversation_id, sequence).await?,
            None => None,
        }
        .ok_or_else(|| {
            AppError::Conflict("conversation has no user message to retry".to_owned())
        })?;
        let snapshot = self.store.last_request(conversation_id).await?
            .ok_or_else(|| AppError::Unsupported("This older request has no complete retry snapshot; submit it explicitly with its attachments and settings.".to_owned()))?;
        if snapshot.get("turnId") != latest.payload.get("turnId") {
            return Err(AppError::Conflict(
                "The latest request snapshot is incomplete; retry was not submitted.".to_owned(),
            ));
        }
        let files: Vec<RequestFileFingerprint> = serde_json::from_value(snapshot["files"].clone())?;
        for file in files {
            if fingerprint_file(&file.path).await? != file.sha256 {
                return Err(AppError::Conflict("An attached file or skill changed since this request. Submit a new request to use its current contents.".to_owned()));
            }
        }
        let saved = &snapshot["request"];
        let mut prompt: ConversationPrompt = serde_json::from_value(saved.clone())?;
        let encrypted = self.store.history_encrypted();
        if let Some(text_mac) = saved.get("textMac").and_then(Value::as_str) {
            let text = prompt_text.ok_or_else(retry_prompt_required)?;
            let key = self.store.fingerprint_key()?.ok_or_else(|| {
                AppError::Conflict(
                    "The saved request is encrypted but no history key is available.".to_owned(),
                )
            })?;
            // The MAC covers the trimmed text, which is what `message.created`
            // shows; snapshots sealed before that covered the raw text.
            if key.mac(text.trim()) != text_mac && key.mac(&text) != text_mac {
                return Err(AppError::Conflict(
                    "prompt is not the text of the request being retried".to_owned(),
                ));
            }
            prompt.text = text;
            prompt.content = retry_content_checked(saved, retry_content, &key)?;
        } else if encrypted {
            let text = prompt_text.ok_or_else(retry_prompt_required)?;
            if text.trim() != prompt.text.trim() {
                return Err(AppError::Conflict(
                    "prompt is not the text of the request being retried".to_owned(),
                ));
            }
        }
        prompt.client_request_id =
            client_request_id.or_else(|| Some(format!("retry_{}", Uuid::new_v4().simple())));
        self.prompt_inner(owner_id, conversation_id, prompt).await
    }

    /// Forks the conversation into a new one, with all of its history or,
    /// with `through_turn_id`, only through that finished turn (the native
    /// session is forked at the same point; see `forkAt`).
    pub async fn fork_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        title: Option<String>,
        through_turn_id: Option<String>,
    ) -> Result<ConversationManifest, AppError> {
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        // A fork of legacy plaintext history would copy plaintext into a
        // writable conversation.
        let source = self.writable_owned(owner_id, conversation_id).await?;
        refuse_private(&source, "forked")?;
        let driver = self.fork_driver(&source, through_turn_id.is_some()).await?;
        let _cli_permit = self
            .start_permits(source.provider, source.provider_profile.as_deref())
            .await;
        let _cleanup = self.reserve(
            &source,
            "fork",
            "Wait for the active turn to finish before forking.",
        )?;
        self.validate_workspace(&source.workspace)?;
        let fork = self
            .fork_reserved(owner_id, &source, driver, title, through_turn_id)
            .await?;
        self.copy_checkpoints(&source, &fork).await;
        Ok(fork)
    }

    /// The driver of `source` when it can fork natively (at a turn, with
    /// `at_turn`).
    pub(super) async fn fork_driver(
        &self,
        source: &ConversationManifest,
        at_turn: bool,
    ) -> Result<Arc<dyn ProviderDriver>, AppError> {
        let driver = self.registry.driver(source.provider)?;
        // ACP-family drivers learn fork support by probing the installed
        // agent; refresh so a direct conversation.fork does not fail on an
        // empty cache when /v2/providers was never fetched.
        driver.refresh_control_capabilities().await;
        if !driver.supports_native_fork() {
            return Err(AppError::Unsupported(
                "Native conversation fork is not supported by this provider.".to_owned(),
            ));
        }
        if at_turn && !driver.supports_fork_at() {
            return Err(AppError::Unsupported(
                "This provider can only fork the whole conversation.".to_owned(),
            ));
        }
        Ok(driver)
    }

    /// Reserves `conversation`'s active slot for an operation other than a
    /// turn (`label`); `CONFLICT` with `busy` while anything runs there.
    pub(super) fn reserve(
        &self,
        conversation: &ConversationManifest,
        label: &str,
        busy: &str,
    ) -> Result<ActiveTurnCleanup, AppError> {
        let (cancel, _) = watch::channel(false);
        match self.active.entry(conversation.id.clone()) {
            Entry::Occupied(_) => return Err(AppError::Conflict(busy.to_owned())),
            Entry::Vacant(entry) => {
                entry.insert(ActiveTurn {
                    turn_id: label.to_owned(),
                    cancel,
                    provider: conversation.provider,
                    provider_profile: conversation.provider_profile.clone(),
                });
            }
        }
        Ok(ActiveTurnCleanup {
            active: self.active.clone(),
            conversation_id: conversation.id.clone(),
            agent_mcp: None,
        })
    }

    /// [`Self::fork_owned`] once the request gate and the active slot of
    /// `source` are held. The fork gets no checkpoints (see
    /// [`Self::copy_checkpoints`]).
    pub(super) async fn fork_reserved(
        &self,
        owner_id: &str,
        source: &ConversationManifest,
        driver: Arc<dyn ProviderDriver>,
        title: Option<String>,
        through_turn_id: Option<String>,
    ) -> Result<ConversationManifest, AppError> {
        let conversation_id = source.id.as_str();
        let through = match through_turn_id {
            Some(turn_id) => Some(self.turn_fork_point(conversation_id, &turn_id).await?),
            None => None,
        };
        let provider_state = self.store.provider_state(conversation_id).await?;
        // The last request belongs to a later turn: a partial fork has
        // nothing to retry until its first prompt.
        let request = match through {
            Some(_) => None,
            None => self.store.last_request(conversation_id).await?,
        };
        let context = DriverContext {
            manifest: source.clone(),
            provider_state,
            agent_mcp: None,
            instructions: None,
            handles: Default::default(),
        };
        let native_fork = match &through {
            Some((_, point)) => driver.fork_session_at(context, point).await?,
            None => driver.fork_session(context).await?,
        };
        let mut fork = ConversationManifest::new(
            source.provider,
            source.workspace.clone(),
            title.or_else(|| source.title.as_ref().map(|value| format!("{value} (fork)"))),
            source.provider_profile.clone(),
        );
        fork.owner_id = owner_id.to_owned();
        fork.workspace_id = source.workspace_id.clone();
        // The history is streamed page by page into the new journal, so a
        // fork of any size copies in bounded memory.
        let fork_id = fork.id.clone();
        let provider = source.provider;
        let source_id = source.id.clone();
        let through_sequence = through.as_ref().map(|(sequence, _)| *sequence);
        self.store
            .create_from_journal_through(
                conversation_id,
                fork,
                Some(native_fork),
                request,
                through_sequence,
                |event, sequence| {
                    let mut next = crate::conversation::ConversationEvent::new(
                        &fork_id,
                        sequence,
                        event.event_type,
                        event.payload,
                    );
                    next.provider = Some(provider);
                    next.time = event.time;
                    next
                },
                |copied| {
                    let mut completed = crate::conversation::ConversationEvent::new(
                        &fork_id,
                        copied + 1,
                        "conversation.forked",
                        json!({ "sourceConversationId": source_id, "sourceSequence": copied }),
                    );
                    completed.provider = Some(provider);
                    vec![completed]
                },
            )
            .await
    }

    /// The sequence of `turn_id`'s terminal event and its native turn id,
    /// read from the plaintext envelope (`turnId`, `nativeTurnId`).
    pub(super) async fn turn_fork_point(
        &self,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<(u64, ForkPoint), AppError> {
        const TERMINAL: [&str; 4] = [
            "turn.completed",
            "turn.failed",
            "turn.cancelled",
            "turn.interrupted",
        ];
        let mut native_turn = None;
        let mut after = 0;
        loop {
            let page = self.store.replay(conversation_id, after, 1000).await?;
            for event in &page.events {
                after = event.sequence;
                if event.payload.get("turnId").and_then(Value::as_str) != Some(turn_id) {
                    continue;
                }
                if native_turn.is_none() {
                    native_turn = event
                        .payload
                        .get("nativeTurnId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(ToOwned::to_owned);
                }
                if TERMINAL.contains(&event.event_type.as_str()) {
                    let through = native_turn.ok_or_else(|| {
                        AppError::Unsupported(
                            "This reply was recorded before forking from a reply was possible; fork the whole conversation instead.".to_owned(),
                        )
                    })?;
                    let next = self
                        .next_native_turn(conversation_id, event.sequence, turn_id)
                        .await?;
                    return Ok((event.sequence, ForkPoint { through, next }));
                }
            }
            if !page.has_more || page.events.is_empty() {
                return Err(AppError::InvalidRequest(format!(
                    "Turn {turn_id} has not finished in this conversation."
                )));
            }
        }
    }

    /// The native id of the first turn after sequence `after` other than
    /// `turn_id` that has one.
    pub(super) async fn next_native_turn(
        &self,
        conversation_id: &str,
        mut after: u64,
        turn_id: &str,
    ) -> Result<Option<String>, AppError> {
        loop {
            let page = self.store.replay(conversation_id, after, 1000).await?;
            for event in &page.events {
                after = event.sequence;
                let native = event.payload.get("nativeTurnId").and_then(Value::as_str);
                let turn = event.payload.get("turnId").and_then(Value::as_str);
                if let (Some(native), Some(turn)) = (native, turn) {
                    if turn != turn_id && !native.is_empty() {
                        return Ok(Some(native.to_owned()));
                    }
                }
            }
            if !page.has_more || page.events.is_empty() {
                return Ok(None);
            }
        }
    }

    pub async fn compact_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        client_request_id: &str,
        instructions: Option<String>,
    ) -> Result<String, AppError> {
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let manifest = self.writable_owned(owner_id, conversation_id).await?;
        // Native compaction reopens the stored native session, which a
        // private conversation does not have.
        refuse_private(&manifest, "compacted")?;
        let driver = self.registry.driver(manifest.provider)?;
        if !driver.supports_native_compact() {
            return Err(AppError::Unsupported(
                "Native compaction is not supported by this provider.".to_owned(),
            ));
        }
        // Blank instructions mean none; the provider's own summary prompt applies.
        let instructions = instructions
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        if instructions.is_some() && !driver.supports_compact_instructions() {
            return Err(AppError::Unsupported(
                "This provider's native compaction takes no instructions.".to_owned(),
            ));
        }
        let _cli_permit = self
            .start_permits(manifest.provider, manifest.provider_profile.as_deref())
            .await;
        let (cancel, cancel_rx) = watch::channel(false);
        let operation_id = format!("compact_{}", Uuid::new_v4().simple());
        match self.active.entry(conversation_id.to_owned()) {
            Entry::Occupied(_) => {
                return Err(AppError::Conflict(
                    "Wait for the active turn to finish before compacting.".to_owned(),
                ))
            }
            Entry::Vacant(entry) => {
                entry.insert(ActiveTurn {
                    turn_id: operation_id.clone(),
                    cancel,
                    provider: manifest.provider,
                    provider_profile: manifest.provider_profile.clone(),
                });
            }
        }
        let cleanup = ActiveTurnCleanup {
            active: self.active.clone(),
            conversation_id: conversation_id.to_owned(),
            agent_mcp: None,
        };
        self.validate_workspace(&manifest.workspace)?;
        let provider_state = self.store.provider_state(conversation_id).await?;
        if provider_state.native_session_id.is_none() {
            return Err(AppError::Unsupported(
                "Conversation has no native session to compact.".to_owned(),
            ));
        }
        self.emit(
            conversation_id,
            "compaction.started",
            json!({ "operationId": operation_id, "clientRequestId": client_request_id }),
        )
        .await?;
        let supervisor = self.clone();
        let conversation_id = conversation_id.to_owned();
        let request_id = client_request_id.to_owned();
        let spawned_id = operation_id.clone();
        tokio::spawn(async move {
            let cleanup = cleanup;
            let result = driver
                .compact_session(
                    DriverContext {
                        manifest,
                        provider_state,
                        agent_mcp: None,
                        instructions: None,
                        handles: Default::default(),
                    },
                    instructions,
                    cancel_rx,
                )
                .await;
            let (event_type, payload) = match result {
                Ok(()) => (
                    "compaction.completed",
                    json!({ "operationId": spawned_id, "clientRequestId": request_id }),
                ),
                Err(AppError::TurnCancelled) => (
                    "compaction.cancelled",
                    json!({ "operationId": spawned_id, "clientRequestId": request_id }),
                ),
                Err(error) => (
                    "compaction.failed",
                    json!({ "operationId": spawned_id, "clientRequestId": request_id, "code": error.code(), "message": error.to_string() }),
                ),
            };
            if let Err(error) = supervisor.emit(&conversation_id, event_type, payload).await {
                tracing::error!(conversation_id, error = %error, "failed to persist native compaction outcome");
            }
            // Prompts queued during compaction continue after it.
            drop(cleanup);
            supervisor.schedule_after_turn(conversation_id, None, "compaction.finished");
        });
        Ok(operation_id)
    }

    /// Persist an intent before sending any non-idempotent control. A lost
    /// acknowledgement is never grounds for submitting an interjection twice.
    pub async fn control_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        expected_turn_id: &str,
        request_id: &str,
        control: ProviderControl,
    ) -> Result<Value, AppError> {
        self.writable_owned(owner_id, conversation_id).await?;
        let guard = self.request_gate(conversation_id).lock_owned().await;
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        self.validate_workspace(&manifest.workspace)?;
        validate_provider_control(request_id, expected_turn_id, &control)?;
        let serialized = serde_json::to_value(&control)?;
        // The digest names the first request and newest outcome recorded
        // under this id; only those two events are read for their payloads.
        let recorded = self
            .store
            .digest(conversation_id, |digest| {
                digest.control(request_id).cloned()
            })
            .await?
            .unwrap_or_default();
        if let Some(prior) = recorded.requested {
            let prior = self.recorded_event(conversation_id, prior).await?;
            // An encrypted record keeps only the MAC of its control object.
            let same_input = if encrypted_content(&prior.payload).is_some() {
                let key = self.store.fingerprint_key()?;
                prior
                    .payload
                    .get("requestFingerprint")
                    .and_then(Value::as_str)
                    .is_some_and(|recorded| {
                        key.as_deref()
                            .is_some_and(|key| control_mac(key, &serialized) == recorded)
                    })
            } else {
                prior.payload.get("control") == Some(&serialized)
            };
            if !same_input
                || prior.payload.get("turnId").and_then(Value::as_str) != Some(expected_turn_id)
            {
                return Err(AppError::Conflict(
                    "Control request ID was already used with different input.".to_owned(),
                ));
            }
            if let Some((outcome, sequence)) = recorded.outcome {
                let done = self.recorded_event(conversation_id, sequence).await?;
                let encrypted = encrypted_content(&done.payload).is_some();
                if outcome == ControlOutcome::Completed {
                    if !encrypted {
                        return Ok(done.payload.get("result").cloned().unwrap_or(Value::Null));
                    }
                    // Encrypted: the result is in the `control.completed`
                    // record only as ciphertext; this process may still
                    // remember it, else `null` (the client can read it).
                    return Ok(self
                        .control_result(conversation_id, request_id)
                        .unwrap_or(Value::Null));
                }
                if outcome == ControlOutcome::Unknown {
                    return Err(AppError::ProviderUnavailable("Control delivery outcome is unknown; it was not sent again. Inspect the effective state before issuing a new request.".to_owned()));
                }
                let message = match done.payload.get("message").and_then(Value::as_str) {
                    Some(message) => message.to_owned(),
                    None => match done.payload.get("code").and_then(Value::as_str) {
                        Some(code) => format!("Control was rejected ({code})."),
                        None => "Control was rejected.".to_owned(),
                    },
                };
                return Err(AppError::Conflict(message));
            }
            return Err(AppError::ProviderUnavailable("Control was already submitted; its outcome is unknown. Inspect the conversation record before trying a new request.".to_owned()));
        }
        let driver = self.registry.driver(manifest.provider)?;
        if !driver.supports_live_controls() {
            return Err(AppError::Unsupported(
                "This provider does not support live controls.".to_owned(),
            ));
        }
        if matches!(
            control,
            ProviderControl::QueueAdd { .. }
                | ProviderControl::QueueRemove { .. }
                | ProviderControl::QueueList
                | ProviderControl::QueueClear
        ) && !driver.supports_native_queue()
        {
            return Err(AppError::Unsupported(
                "This provider does not expose a native follow-up queue.".to_owned(),
            ));
        }
        let matches_active = self
            .active
            .get(conversation_id)
            .is_some_and(|active| active.turn_id == expected_turn_id && !*active.cancel.borrow());
        if !matches_active {
            return Err(AppError::Conflict(
                "The target turn is no longer running; settings were not changed.".to_owned(),
            ));
        }
        self.emit(
            conversation_id,
            "control.requested",
            json!({
                "turnId": expected_turn_id, "requestId": request_id, "control": serialized,
                "status": "pending",
            }),
        )
        .await?;
        let supervisor = self.clone();
        let conversation_id = conversation_id.to_owned();
        let turn_id = expected_turn_id.to_owned();
        let request_id = request_id.to_owned();
        // Continue to record the outcome even if the socket waiting for the ACK
        // disconnects. The detached task never retries the native command.
        tokio::spawn(async move {
            let _guard = guard;
            let result = driver
                .control(&conversation_id, &turn_id, &request_id, control)
                .await;
            if let Ok(value) = &result {
                supervisor.remember_control_result(&conversation_id, &request_id, value);
            }
            let (event_type, payload) = match &result {
                Ok(value) => (
                    "control.completed",
                    json!({ "turnId": turn_id, "requestId": request_id, "result": value }),
                ),
                Err(error) => (
                    control_failure_event(error),
                    json!({ "turnId": turn_id, "requestId": request_id,
                    "message": error.to_string(), "code": error.code() }),
                ),
            };
            supervisor
                .emit(&conversation_id, event_type, payload)
                .await?;
            result
        })
        .await
        .map_err(|error| {
            AppError::Conflict(format!("Control outcome could not be confirmed: {error}"))
        })?
    }

    /// `conversation.goal`: reads or changes the goal the provider pursues on
    /// its own, and returns it (`null` when none is set). Allowed while a
    /// turn runs, so a goal can be paused mid-work; the turns the provider
    /// starts for it are journalled as provider-initiated turns.
    pub async fn goal_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        request: GoalRequest,
    ) -> Result<Value, AppError> {
        let request = match request {
            GoalRequest::Set { objective } if objective.trim().is_empty() => {
                return Err(AppError::InvalidRequest(
                    "A goal needs an objective.".to_owned(),
                ))
            }
            GoalRequest::Set { objective } => GoalRequest::Set {
                objective: objective.trim().to_owned(),
            },
            other => other,
        };
        let manifest = if request == GoalRequest::Get {
            self.get_owned(owner_id, conversation_id).await?
        } else {
            self.writable_owned(owner_id, conversation_id).await?
        };
        let driver = self.registry.driver(manifest.provider)?;
        if !driver.supports_goal() {
            return Err(AppError::Unsupported(
                "This provider has no native goal.".to_owned(),
            ));
        }
        let provider_state = self.store.provider_state(conversation_id).await?;
        // Reading needs no provider: without a native session there is no goal.
        if request == GoalRequest::Get && provider_state.native_session_id.is_none() {
            return Ok(Value::Null);
        }
        self.validate_workspace(&manifest.workspace)?;
        let _cli_permit = self
            .start_permits(manifest.provider, manifest.provider_profile.as_deref())
            .await;
        let settings = self.warm_settings(&manifest).await?;
        let agent_mcp = self.turn_agent_mcp(&manifest).await;
        let instructions = self.session_instructions(&manifest).await;
        let sink = DriverEventSink::new(
            self.store.clone(),
            self.hub.clone(),
            self.permissions.clone(),
            conversation_id,
        );
        let provider_work = self.provider_work_handle(
            owner_id.to_owned(),
            conversation_id.to_owned(),
            manifest.provider,
        );
        driver
            .goal(
                DriverContext {
                    manifest,
                    provider_state,
                    agent_mcp,
                    instructions,
                    handles: TurnHandles {
                        provider_work: Some(provider_work),
                        ..Default::default()
                    },
                },
                settings,
                sink,
                request,
            )
            .await
    }

    #[allow(dead_code)]
    pub async fn resolve_permission(
        &self,
        conversation_id: &str,
        permission_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), AppError> {
        self.resolve_permission_owned("local", "local", conversation_id, permission_id, decision)
            .await
    }

    /// `device_id` is the paired device answering, checked against requests
    /// that name the devices allowed to answer them.
    pub async fn resolve_permission_owned(
        &self,
        owner_id: &str,
        device_id: &str,
        conversation_id: &str,
        permission_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), AppError> {
        self.writable_owned(owner_id, conversation_id).await?;
        self.permissions
            .resolve(conversation_id, permission_id, device_id, decision)
            .await
    }

    pub async fn list_mcp_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<crate::catalog::McpCatalog, AppError> {
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        let mut catalog = self
            .catalog
            .mcp(manifest.provider, manifest.workspace.clone())
            .await?;
        catalog.servers.retain(|server| server.enabled);
        Ok(catalog)
    }

    pub async fn refresh_mcp_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        resource_id: &str,
    ) -> Result<crate::catalog::McpServerDescriptor, AppError> {
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        self.validate_workspace(&manifest.workspace)?;
        let mut target = self
            .catalog
            .mcp_target(manifest.provider, manifest.workspace.clone(), resource_id)
            .await?;
        match mcp::list_tools(&target).await {
            Ok(tools) => {
                target.descriptor.tools = tools;
                target.descriptor.error = None;
                target.descriptor.auth_status = Some("ready".to_owned());
            }
            Err(error) => {
                target.descriptor.error = Some(error.to_string());
                target.descriptor.auth_status = Some("error".to_owned());
            }
        }
        Ok(target.descriptor)
    }

    pub async fn call_mcp_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        resource_id: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, AppError> {
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        self.validate_workspace(&manifest.workspace)?;
        let target = self
            .catalog
            .mcp_target(manifest.provider, manifest.workspace.clone(), resource_id)
            .await?;
        let request_id = format!("mcp_{}", Uuid::new_v4().simple());
        self.emit(
            conversation_id,
            "mcp.requested",
            json!({
                "requestId": request_id,
                "resourceId": resource_id,
                "server": target.descriptor.name,
                "tool": tool_name,
            }),
        )
        .await?;
        let sink = DriverEventSink::new(
            self.store.clone(),
            self.hub.clone(),
            self.permissions.clone(),
            conversation_id,
        );
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let decision = sink
            .request_permission(
                request_id.clone(),
                "mcp_tool",
                format!("Allow MCP tool {}", tool_name),
                json!({
                    "server": target.descriptor.name,
                    "tool": tool_name,
                    "resourceId": resource_id,
                }),
                json!([
                    { "id": "allow_once", "label": "Allow once" },
                    { "id": "reject_once", "label": "Reject" }
                ]),
                &mut cancel_rx,
            )
            .await?;
        if !matches!(
            decision.outcome,
            PermissionOutcome::AllowOnce | PermissionOutcome::AllowAlways
        ) {
            self.emit(
                conversation_id,
                "mcp.failed",
                json!({
                    "requestId": request_id,
                    "code": "PERMISSION_DENIED",
                    "message": "mcp tool call was rejected",
                }),
            )
            .await?;
            return Err(AppError::Unauthorized(
                "mcp tool call was rejected".to_owned(),
            ));
        }
        self.emit(
            conversation_id,
            "mcp.started",
            json!({
                "requestId": request_id,
                "server": target.descriptor.name,
                "tool": tool_name,
            }),
        )
        .await?;
        match mcp::call_tool(&target, tool_name, arguments).await {
            Ok(result) => {
                let event_type = if result.is_error {
                    "mcp.failed"
                } else {
                    "mcp.completed"
                };
                self.emit(
                    conversation_id,
                    event_type,
                    json!({
                        "requestId": request_id,
                        "server": target.descriptor.name,
                        "tool": tool_name,
                        "result": result.content,
                    }),
                )
                .await?;
                if result.is_error {
                    Err(AppError::InvalidRequest(
                        "mcp tool returned an error".to_owned(),
                    ))
                } else {
                    Ok(result.content)
                }
            }
            Err(error) => {
                self.emit(
                    conversation_id,
                    "mcp.failed",
                    json!({
                        "requestId": request_id,
                        "code": error.code(),
                        "message": error.to_string(),
                    }),
                )
                .await?;
                Err(error)
            }
        }
    }
}

pub(super) fn validate_provider_control(
    request_id: &str,
    turn_id: &str,
    control: &ProviderControl,
) -> Result<(), AppError> {
    let valid_id = |value: &str| !value.trim().is_empty() && value.len() <= 200;
    if !valid_id(request_id) || !valid_id(turn_id) {
        return Err(AppError::InvalidRequest(
            "Control requires a request ID and expectedTurnId (1–200 bytes).".to_owned(),
        ));
    }
    match control {
        ProviderControl::Steer { text } | ProviderControl::QueueAdd { text, .. }
            if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES =>
        {
            return Err(AppError::InvalidRequest(
                "Control text must be nonempty and at most 512 KiB.".to_owned(),
            ));
        }
        ProviderControl::Configure {
            model,
            reasoning_effort,
        } => {
            if model.is_none() && reasoning_effort.is_none() {
                return Err(AppError::InvalidRequest(
                    "Configure requires model or reasoningEffort.".to_owned(),
                ));
            }
            if model
                .iter()
                .chain(reasoning_effort.iter())
                .any(|value| value.trim().is_empty() || value.len() > 200)
            {
                return Err(AppError::InvalidRequest(
                    "Configuration values must contain 1–200 bytes.".to_owned(),
                ));
            }
        }
        _ => {}
    }
    if let ProviderControl::QueueAdd { item_id, .. } | ProviderControl::QueueRemove { item_id } =
        control
    {
        if !valid_id(item_id) {
            return Err(AppError::InvalidRequest(
                "Queue itemId must contain 1–200 bytes.".to_owned(),
            ));
        }
    }
    Ok(())
}
