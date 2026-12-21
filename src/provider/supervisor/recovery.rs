use super::*;

impl ConversationSupervisor {
    pub async fn recover_all(&self) -> Result<(), AppError> {
        let started = std::time::Instant::now();
        let manifests = self.store.list().await?;
        let total = manifests.len();
        tracing::info!(conversations = total, "recovering conversation journals");
        let mut failed = 0usize;
        let mut settled = 0usize;
        for (index, manifest) in manifests.into_iter().enumerate() {
            // `list` already cached the manifest; a settled journal needs no
            // bookkeeping and is validated (and salvaged) on its first read.
            // A single unreadable or exhausted journal must not keep the
            // daemon from starting; recover the rest and report the failures.
            if self.recovery_is_settled(&manifest).await {
                settled += 1;
                self.recover_lost_background_work(&manifest).await;
            } else if let Err(error) = self.recover_conversation(&manifest).await {
                failed += 1;
                tracing::error!(
                    conversation_id = %manifest.id,
                    error = %error,
                    "conversation recovery failed; continuing startup"
                );
            }
            self.import_legacy_follow_ups(&manifest.id).await;
            self.interrupt_schedule(&manifest.id).await;
            if (index + 1) % 25 == 0 || index + 1 == total {
                tracing::info!(
                    recovered = index + 1,
                    total,
                    settled,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "conversation recovery progress"
                );
            }
        }
        if failed > 0 {
            tracing::warn!(
                failed,
                total,
                "conversation recovery finished with failures"
            );
        }
        self.permissions.expire_all();
        Ok(())
    }

    /// Whether startup can skip the full journal scan: the manifest claims no
    /// work in flight and was written after the journal's last event (equal
    /// `last_sequence`; status changes are persisted with the event that
    /// caused them), and either the manifest is `Idle` or the journal ends
    /// cleanly on a turn- or conversation-terminal event (or is empty).
    /// `Idle` alone is enough because `turn.started` persists `Running`
    /// immediately and only a finished turn or operation returns to `Idle`,
    /// so trailing informational events (imported Codex history, a provider's
    /// command catalog after a turn) no longer force a full scan. `Failed`
    /// and `Interrupted` still need the terminal tail: a paused workflow is
    /// `Interrupted` with its turn open. Providers whose profile asks for
    /// `recovery_full_scan` (Pi) are always scanned: their resident runtimes
    /// and session-scoped dialogs outlive turns, so only the whole journal
    /// shows whether one was left open. Any doubt, including an unreadable
    /// tail, falls back to the full path, which reports it.
    pub(super) async fn recovery_is_settled(&self, manifest: &ConversationManifest) -> bool {
        if profile(manifest.provider).recovery_full_scan
            || matches!(
                manifest.status,
                ConversationStatus::Running | ConversationStatus::WaitingPermission
            )
        {
            return false;
        }
        let tail = match self.store.journal_tail(&manifest.id).await {
            Ok((tail, true)) => tail,
            Ok((_, false)) => return false,
            Err(error) => {
                tracing::debug!(conversation_id = %manifest.id, error = %error, "journal tail unreadable; running full recovery");
                return false;
            }
        };
        match tail {
            None => manifest.last_sequence == 0,
            Some(event) => {
                event.sequence == manifest.last_sequence
                    && (manifest.status == ConversationStatus::Idle
                        || TURN_TERMINAL_EVENTS.contains(&event.event_type.as_str())
                        || CONVERSATION_TERMINAL_EVENTS.contains(&event.event_type.as_str()))
            }
        }
    }

    /// A settled journal whose last turn left background tasks waiting:
    /// the provider process went down with the daemon, so they are lost.
    /// Only recent Claude Code and Pi journals can hold such work (their
    /// processes keep work at most 6 h past a turn), which
    /// keeps the digest reads off most conversations.
    pub(super) async fn recover_lost_background_work(&self, manifest: &ConversationManifest) {
        if !matches!(
            manifest.provider,
            ProviderKind::ClaudeCode | ProviderKind::Pi
        ) || manifest.updated_at
            < Timestamp::now() - jiff::SignedDuration::from_hours(BACKGROUND_WORK_HORIZON_HOURS)
        {
            return;
        }
        match self
            .store
            .digest(&manifest.id, |digest| digest.recovery().background_pending)
            .await
        {
            Ok(true) => {
                self.journal_lost_work(&manifest.id, manifest.provider, &[], "daemon_restarted")
                    .await;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::debug!(conversation_id = %manifest.id, %error, "could not check for lost background work");
            }
        }
    }

    pub(super) async fn recover_conversation(
        &self,
        manifest: &ConversationManifest,
    ) -> Result<(), AppError> {
        let recovered = self.store.recover(&manifest.id).await?;
        // Whether work was in flight comes from the journal, not the manifest:
        // the manifest is written after the journal line, so a crash between
        // the two leaves a stale status in either direction. The journal
        // digest carries the fold, so the history is never loaded whole.
        let facts = self
            .store
            .digest(&manifest.id, |digest| digest.recovery())
            .await?;
        let open_turn = facts.open_turn;
        let was_active = open_turn.is_some()
            || matches!(
                facts.status,
                ConversationStatus::Running | ConversationStatus::WaitingPermission
            );
        // Dialogs requested and never resolved, by permission id; resident
        // runtimes are those whose last record says `ready`, by runtime id.
        for (permission_id, context) in facts.pending_permissions {
            self.emit(&manifest.id, "permission.resolved", json!({
                "permissionId": permission_id, "outcome": "cancelled", "optionId": Value::Null,
                "reason": "daemon_restarted", "scope":context.scope,"runtimeId":context.runtime_id,
            })).await?;
        }
        for runtime_id in facts.resident_runtimes {
            self.emit(
                &manifest.id,
                "provider.runtime",
                json!({
                    "provider":manifest.provider,"runtimeId":runtime_id,"scope":"session",
                    "status":"stopped","reason":"daemon_restarted",
                }),
            )
            .await?;
        }

        if facts.background_pending && !was_active {
            self.journal_lost_work(&manifest.id, manifest.provider, &[], "daemon_restarted")
                .await;
        }
        if was_active {
            let mut payload = json!({
                "reason": "daemon_restarted",
                "message": "The previous in-progress turn was interrupted; it was not replayed.",
            });
            if let Some(turn_id) = open_turn {
                payload["turnId"] = json!(turn_id);
            }
            self.emit(&recovered.id, "conversation.interrupted", payload)
                .await?;
        }
        Ok(())
    }

    pub async fn cleanup_expired(
        &self,
        cutoff: Timestamp,
    ) -> Result<Vec<ConversationManifest>, AppError> {
        let expired = |manifest: &ConversationManifest| {
            // Private conversations leave with the daemon; retention, which
            // is about disk history, never removes them.
            !manifest.ephemeral
                && manifest.updated_at < cutoff
                && !matches!(
                    manifest.status,
                    ConversationStatus::Running | ConversationStatus::WaitingPermission
                )
        };
        // Choose candidates before taking the gate: listing reads every
        // manifest, and the gate blocks turn starts meanwhile.
        let candidates = self
            .store
            .list()
            .await?
            .into_iter()
            .filter(|manifest| expired(manifest))
            .map(|manifest| manifest.id)
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        // No turn/fork reservation starts while candidates are checked
        // against the active set and removed; each is re-checked under its
        // conversation lock, since it may have been used since the listing.
        let _cli_gate = self.cli_execution_gate.write().await;
        let mut removed = Vec::new();
        for conversation_id in candidates {
            if self.active.contains_key(&conversation_id) {
                continue;
            }
            if let Some(manifest) = self.store.delete_if(&conversation_id, expired).await? {
                self.release_removed(&manifest, Some("conversation_expired"))
                    .await;
                removed.push(manifest);
            }
        }
        Ok(removed)
    }

    pub async fn shutdown_all(&self) {
        // Before any turn is cancelled: a turn that completes during shutdown
        // must not start the next queued item. Recovery pauses those queues
        // with `daemon_restarted` on the next start.
        self.shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for entry in self.active.iter() {
            let _ = entry.cancel.send(true);
        }
        self.permissions.expire_all();
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while !self.active.is_empty() && Instant::now() < deadline {
            sleep(Duration::from_millis(25)).await;
        }
        if !self.active.is_empty() {
            tracing::warn!(
                active_turns = self.active.len(),
                "provider turns did not stop before shutdown deadline"
            );
        }
        for driver in self.registry.drivers.values() {
            driver.shutdown().await;
        }
        // Coalesced stream text waits on timers that die with the runtime.
        self.store.flush_pending_deltas().await;
    }
}
