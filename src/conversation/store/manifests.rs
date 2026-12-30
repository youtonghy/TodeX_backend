use super::*;

/// A conversation directory being written before it is published.
pub(super) struct ConversationDraft {
    pub(super) temporary: PathBuf,
    pub(super) writer: PlainJournalWriter,
    /// The draft's own key, once a record needed it.
    pub(super) seal: Option<DraftSeal>,
    /// The new conversation's owner; see [`ConversationStore::cached_owner`].
    pub(super) owner_id: String,
}

/// See [`ConversationStore::draft_event`].
pub(super) struct DraftSeal {
    pub(super) kid: String,
    pub(super) key: Arc<SegmentKey>,
    pub(super) fingerprint: Arc<FingerprintKey>,
}

/// `$enc` marks stored ciphertext; a provider payload that happens to use
/// the key keeps it under another name.
pub(super) fn rename_reserved_encrypted_field(
    conversation_id: &str,
    event_type: &str,
    payload: &mut Value,
) {
    if let Some(map) = payload.as_object_mut() {
        if let Some(value) = map.remove(ENCRYPTED_FIELD) {
            tracing::warn!(
                conversation_id,
                event_type,
                "renamed a reserved $enc payload key"
            );
            map.insert(format!("_{ENCRYPTED_FIELD}"), value);
        }
    }
}

impl ConversationStore {
    pub async fn create(
        &self,
        manifest: ConversationManifest,
    ) -> Result<ConversationManifest, AppError> {
        self.create_with_history(manifest, Vec::new(), None, None)
            .await
    }

    /// Publish a conversation directory only after history, provider state
    /// and snapshot are complete.
    pub async fn create_with_history(
        &self,
        mut manifest: ConversationManifest,
        events: Vec<ConversationEvent>,
        provider_state: Option<ProviderState>,
        request: Option<Value>,
    ) -> Result<ConversationManifest, AppError> {
        if manifest.ephemeral {
            return self
                .create_ephemeral(manifest, events, provider_state, request)
                .await;
        }
        validate_id(&manifest.id)?;
        for (index, event) in events.iter().enumerate() {
            validate_event(event, &manifest.id, index as u64 + 1)?;
        }
        let mut draft = self.begin_conversation(&manifest).await?;
        let filled = async {
            for event in events {
                manifest.status = status_after_conversation_event(manifest.status, &event);
                manifest.last_sequence = event.sequence;
                let stored = self.draft_event(&mut draft, event, false).await?;
                draft.writer.write(&stored).await?;
            }
            Ok(())
        }
        .await;
        self.publish_conversation(draft, filled, manifest, provider_state, request)
            .await
    }

    /// Create `manifest` with a copy of `source_id`'s journal, streamed page
    /// by page so a history of any size is copied in bounded memory. `copy`
    /// maps each source event to the record at the given new sequence;
    /// `trailer` receives the number copied and returns the events written
    /// after them. Only events present when the copy starts are copied.
    /// Copied ciphertext keeps its `$enc` (the source's keys are copied
    /// along); every plaintext record — new trailer events included — is
    /// encrypted under the new conversation's own key.
    #[cfg(test)]
    pub async fn create_from_journal(
        &self,
        source_id: &str,
        manifest: ConversationManifest,
        provider_state: Option<ProviderState>,
        request: Option<Value>,
        copy: impl FnMut(ConversationEvent, u64) -> ConversationEvent,
        trailer: impl FnOnce(u64) -> Vec<ConversationEvent>,
    ) -> Result<ConversationManifest, AppError> {
        self.create_from_journal_through(
            source_id,
            manifest,
            provider_state,
            request,
            None,
            copy,
            trailer,
        )
        .await
    }

    /// [`Self::create_from_journal`] copying only the source's events up to
    /// sequence `through` (all of them when `None`).
    #[allow(clippy::too_many_arguments)]
    pub async fn create_from_journal_through(
        &self,
        source_id: &str,
        mut manifest: ConversationManifest,
        provider_state: Option<ProviderState>,
        request: Option<Value>,
        through: Option<u64>,
        mut copy: impl FnMut(ConversationEvent, u64) -> ConversationEvent,
        trailer: impl FnOnce(u64) -> Vec<ConversationEvent>,
    ) -> Result<ConversationManifest, AppError> {
        validate_id(&manifest.id)?;
        if manifest.ephemeral || self.is_ephemeral(source_id) {
            return Err(AppError::InvalidRequest(
                "private conversations cannot be forked".to_owned(),
            ));
        }
        let tail = self
            .journal_tail(source_id)
            .await?
            .0
            .map_or(0, |event| event.sequence);
        let end = through.map_or(tail, |through| through.min(tail));
        let mut draft = self.begin_conversation(&manifest).await?;
        let temporary = draft.temporary.clone();
        let filled = async {
            // Only what the copied records use comes along: the frames they
            // refer to and the keys they (and those frames) are sealed
            // under, so history after the fork point stays with the source
            // (a frame that straddles the fork point is the exception: it is
            // copied whole, see docs/history-encryption.md §5.3).
            let mut kids = HashSet::new();
            let mut after = 0u64;
            let mut copied = 0u64;
            while after < end {
                let mut page = self.replay(source_id, after, MAX_REPLAY_LIMIT).await?;
                let mut frames = serde_json::Map::new();
                for event in page.events {
                    if event.sequence > end {
                        break;
                    }
                    after = event.sequence;
                    copied += 1;
                    let next = copy(event, copied);
                    validate_event(&next, &manifest.id, copied)?;
                    if let Some(encrypted) = encrypted_content(&next.payload) {
                        kids.extend(
                            encrypted
                                .get("kid")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        );
                        // Copied sealed records keep referring to their frames.
                        for id in referenced_frames(encrypted) {
                            if let Some(frame) = page.frames.remove(id) {
                                frames.insert(id.to_owned(), frame);
                            }
                        }
                    }
                    manifest.status = status_after_conversation_event(manifest.status, &next);
                    manifest.last_sequence = next.sequence;
                    let stored = self.draft_event(&mut draft, next, true).await?;
                    draft.writer.write(&stored).await?;
                }
                for frame in frames.values() {
                    kids.extend(frame.get("kid").and_then(Value::as_str).map(str::to_owned));
                }
                write_copied_frames(&temporary, &frames).await?;
                if !page.has_more {
                    break;
                }
            }
            // Copied ciphertext stays readable through the fork's own id:
            // its keys are the source's, added beside the draft's own key
            // (see [`Self::draft_event`]).
            if let Some(keys) = &self.history {
                keys.keyrings()
                    .copy_selected_into(source_id, &temporary, kids)
                    .await?;
            }
            for next in trailer(copied) {
                validate_event(&next, &manifest.id, manifest.last_sequence + 1)?;
                manifest.status = status_after_conversation_event(manifest.status, &next);
                manifest.last_sequence = next.sequence;
                let stored = self.draft_event(&mut draft, next, false).await?;
                draft.writer.write(&stored).await?;
            }
            Ok(())
        }
        .await;
        self.publish_conversation(draft, filled, manifest, provider_state, request)
            .await
    }

    /// The stored form of `event` in a draft: sealed under the draft's own
    /// one-off key (created on first use and recorded in the draft's
    /// keyring, which moves into place with the directory). Ciphertext copied
    /// from another conversation (`copied`) keeps its `$enc`. Unchanged in a
    /// keyless test store.
    pub(super) async fn draft_event(
        &self,
        draft: &mut ConversationDraft,
        mut event: ConversationEvent,
        copied: bool,
    ) -> Result<ConversationEvent, AppError> {
        let Some(keys) = &self.history else {
            return Ok(event);
        };
        if copied && encrypted_content(&event.payload).is_some() {
            return Ok(event);
        }
        rename_reserved_encrypted_field(
            &event.conversation_id,
            &event.event_type,
            &mut event.payload,
        );
        if draft.seal.is_none() {
            let (kid, key) = keys
                .deks()
                .draft_key(
                    &event.conversation_id,
                    &draft.temporary,
                    Some(&draft.owner_id),
                )
                .await?;
            draft.seal = Some(DraftSeal {
                kid,
                key: Arc::new(key),
                fingerprint: keys.fingerprint()?,
            });
        }
        let seal = draft.seal.as_ref().expect("the draft key was just set");
        add_history_macs(&event.event_type, &mut event.payload, &seal.fingerprint);
        seal_event(&event, &seal.kid, &seal.key)
    }

    /// A private temporary directory with an empty journal writer; see
    /// [`Self::publish_conversation`]. Refused with `HISTORY_KEY_REQUIRED`
    /// when no recipient could read the new conversation.
    pub(super) async fn begin_conversation(
        &self,
        manifest: &ConversationManifest,
    ) -> Result<ConversationDraft, AppError> {
        if let Some(keys) = &self.history {
            keys.deks().ensure_recipients(Some(&manifest.owner_id))?;
        }
        if tokio::fs::try_exists(self.directory(&manifest.id)?).await? {
            return Err(AppError::Conflict(format!(
                "conversation {} already exists",
                manifest.id
            )));
        }
        let temporary = self.root.join(format!(
            ".conversation.{}.{}.tmp",
            manifest.id,
            Uuid::new_v4().simple()
        ));
        tokio::fs::create_dir(&temporary).await?;
        let created = async {
            set_owner_only(&temporary, true).await?;
            PlainJournalWriter::create(&temporary).await
        }
        .await;
        match created {
            Ok(writer) => Ok(ConversationDraft {
                temporary,
                writer,
                seal: None,
                owner_id: manifest.owner_id.clone(),
            }),
            Err(error) => {
                let _ = tokio::fs::remove_dir_all(&temporary).await;
                Err(error)
            }
        }
    }

    /// Finish a draft whose journal `filled` reports on: manifest, snapshot
    /// and provider state are written, then the directory is renamed into
    /// place. Sealed plaintext files the writer rotated are queued for
    /// conversion. Any failure removes the draft.
    pub(super) async fn publish_conversation(
        &self,
        draft: ConversationDraft,
        filled: Result<(), AppError>,
        mut manifest: ConversationManifest,
        provider_state: Option<ProviderState>,
        request: Option<Value>,
    ) -> Result<ConversationManifest, AppError> {
        manifest.storage_version = Some(crate::conversation::model::STORAGE_VERSION);
        // The title is sealed once the conversation directory (and so its
        // keyring) exists; until then no plaintext title is written. Every
        // record of the draft was encrypted ([`Self::draft_event`]), so the
        // conversation is entirely encrypted from its first record.
        let encrypting = self.history_encrypted();
        let title = if encrypting {
            manifest.title.take()
        } else {
            None
        };
        if encrypting {
            manifest.history_encrypted_at = Some(Timestamp::now());
            manifest.legacy_plaintext = false;
        }
        let ConversationDraft {
            temporary, writer, ..
        } = draft;
        let snapshot = ConversationSnapshot::from_manifest(&manifest);
        let create_result = async {
            filled?;
            let sealed = writer.finish().await?;
            write_atomic_json(&temporary.join(MANIFEST_FILE), &manifest).await?;
            write_atomic_json(&temporary.join(SNAPSHOT_FILE), &snapshot).await?;
            write_atomic_json(
                &temporary.join(PROVIDER_STATE_FILE),
                &provider_state.unwrap_or_else(|| ProviderState::new(manifest.provider)),
            )
            .await?;
            if let Some(request) = request {
                write_atomic_json(&temporary.join(LAST_REQUEST_FILE), &request).await?;
            }
            sync_directory(&temporary).await?;
            Ok::<_, AppError>(sealed)
        }
        .await;
        let sealed = match create_result {
            Ok(sealed) => sealed,
            Err(error) => {
                let _ = tokio::fs::remove_dir_all(&temporary).await;
                return Err(error);
            }
        };
        let _guard = self.lock(&manifest.id).await;
        let directory = self.directory(&manifest.id)?;
        let published = async {
            if tokio::fs::try_exists(&directory).await? {
                return Err(AppError::Conflict(format!(
                    "conversation {} already exists",
                    manifest.id
                )));
            }
            tokio::fs::rename(&temporary, &directory).await?;
            sync_directory(&self.root).await
        }
        .await;
        if let Err(error) = published {
            let _ = tokio::fs::remove_dir_all(&temporary).await;
            return Err(error);
        }
        let snapshot_stamp = SnapshotStamp::read(&directory.join(SNAPSHOT_FILE)).await;
        self.manifests.insert(
            manifest.id.clone(),
            CachedManifest {
                manifest: manifest.clone(),
                dirty: false,
                flush_scheduled: false,
                persisted_snapshot: Some(snapshot),
                snapshot_stamp,
                snapshot_dirty: false,
            },
        );
        self.note_manifest_changed(&manifest);
        self.refresh_root_mtime_if_hydrated().await;
        if sealed > 0 {
            self.maintenance.request(&manifest.id);
        }
        if let Some(title) = title {
            // Still under the conversation lock taken for the rename.
            self.apply_title(&mut manifest, Some(title)).await?;
            self.persist_manifest_locked(&manifest).await?;
        }
        self.publish_list_updated(
            "created",
            &manifest.id,
            Some(manifest.status),
            Some(manifest.updated_at),
            false,
        )
        .await;
        Ok(manifest)
    }

    pub async fn get(&self, conversation_id: &str) -> Result<ConversationManifest, AppError> {
        validate_id(conversation_id)?;
        if let Some(cached) = self.manifests.get(conversation_id) {
            return Ok(cached.manifest.clone());
        }
        let _guard = self.lock(conversation_id).await;
        self.get_unlocked(conversation_id).await
    }

    pub async fn update_metadata(
        &self,
        conversation_id: &str,
        title: Option<Option<String>>,
        archived: Option<bool>,
    ) -> Result<ConversationManifest, AppError> {
        let _guard = self.lock(conversation_id).await;
        let mut manifest = self.get_unlocked(conversation_id).await?;
        if title.is_some() && manifest.legacy_plaintext {
            // Archiving stays allowed; a new title would be a write.
            return Err(AppError::HistoryReadOnly);
        }
        if let Some(title) = title {
            let title = title
                .map(|value| value.trim().chars().take(200).collect::<String>())
                .filter(|value| !value.is_empty());
            self.apply_title(&mut manifest, title).await?;
            manifest.title_auto = false;
        }
        if let Some(archived) = archived {
            manifest.archived_at = archived.then(Timestamp::now);
        }
        manifest.updated_at = Timestamp::now();
        self.persist_manifest_locked(&manifest).await?;
        self.publish_list_updated(
            "updated",
            &manifest.id,
            Some(manifest.status),
            Some(manifest.updated_at),
            false,
        )
        .await;
        Ok(manifest)
    }

    /// Replaces the conversation's placeholder title with an automatically
    /// acquired title (`provider`-native or model-generated). Does nothing
    /// when `title_auto` is already `false` (for example after a manual rename
    /// or an earlier automatic update) or when the conversation is read-only.
    pub async fn update_auto_title(
        &self,
        conversation_id: &str,
        title: &str,
    ) -> Result<bool, AppError> {
        let Some(clean) = crate::auto_title::clean_title(title) else {
            return Ok(false);
        };
        let _guard = self.lock(conversation_id).await;
        let mut manifest = self.get_unlocked(conversation_id).await?;
        if !manifest.title_auto || manifest.legacy_plaintext {
            return Ok(false);
        }
        self.apply_title(&mut manifest, Some(clean)).await?;
        manifest.title_auto = false;
        manifest.updated_at = Timestamp::now();
        self.persist_manifest_locked(&manifest).await?;
        self.publish_list_updated(
            "updated",
            &manifest.id,
            Some(manifest.status),
            Some(manifest.updated_at),
            false,
        )
        .await;
        Ok(true)
    }

    /// Force the stored status without a journal event. Only for the case
    /// where the journal itself refused the terminal event: the manifest stops
    /// claiming a turn that is no longer running, and restart recovery still
    /// closes the turn in the journal.
    pub async fn set_status(
        &self,
        conversation_id: &str,
        status: super::ConversationStatus,
    ) -> Result<ConversationManifest, AppError> {
        let _guard = self.lock(conversation_id).await;
        let mut manifest = self.get_unlocked(conversation_id).await?;
        if manifest.status == status {
            return Ok(manifest);
        }
        manifest.status = status;
        manifest.updated_at = Timestamp::now();
        self.persist_manifest_locked(&manifest).await?;
        self.publish_list_updated(
            "status",
            &manifest.id,
            Some(manifest.status),
            Some(manifest.updated_at),
            false,
        )
        .await;
        Ok(manifest)
    }

    /// Replaces `manifest.schedule`. `updatedAt` stays: a schedule is not
    /// conversation activity and must not reorder the list.
    pub async fn set_schedule(
        &self,
        conversation_id: &str,
        schedule: Option<crate::conversation::ConversationSchedule>,
    ) -> Result<ConversationManifest, AppError> {
        let _guard = self.lock(conversation_id).await;
        let mut manifest = self.get_unlocked(conversation_id).await?;
        if manifest.schedule == schedule {
            return Ok(manifest);
        }
        manifest.schedule = schedule;
        self.persist_manifest_locked(&manifest).await?;
        self.publish_list_updated(
            "scheduled",
            &manifest.id,
            Some(manifest.status),
            Some(manifest.updated_at),
            false,
        )
        .await;
        Ok(manifest)
    }

    /// Moves `manifest.readSequence` forward to `sequence`, capped at
    /// `lastSequence` (`conversation.read`). `updatedAt` stays: reading is
    /// not conversation activity and must not reorder the list. Returns the
    /// read position now in effect and whether this call moved it; a
    /// position at or behind the stored one writes nothing.
    pub async fn advance_read(
        &self,
        conversation_id: &str,
        sequence: u64,
    ) -> Result<(u64, bool), AppError> {
        let _guard = self.lock(conversation_id).await;
        let mut manifest = self.get_unlocked(conversation_id).await?;
        let target = sequence.min(manifest.last_sequence);
        match manifest.read_sequence {
            Some(current) if current >= target => return Ok((current, false)),
            _ => {}
        }
        manifest.read_sequence = Some(target);
        self.persist_manifest_locked(&manifest).await?;
        Ok((target, true))
    }

    /// Initializes `manifest.readSequence` to `lastSequence` when it is still
    /// `None`, without advancing an already-recorded position. Called before a
    /// turn appends events so internal/automated turn starts (kanban,
    /// schedules, agent calls, external API, provider-triggered turns) never
    /// leave `readSequence` unset (which `readSync` clients treat as already
    /// read). Private (ephemeral) conversations stay local-only.
    pub async fn ensure_read_initialized(
        &self,
        conversation_id: &str,
    ) -> Result<Option<u64>, AppError> {
        let initialized = {
            let _guard = self.lock(conversation_id).await;
            let mut manifest = self.get_unlocked(conversation_id).await?;
            if manifest.ephemeral || manifest.read_sequence.is_some() {
                return Ok(None);
            }
            let sequence = manifest.last_sequence;
            manifest.read_sequence = Some(sequence);
            self.persist_manifest_locked(&manifest).await?;
            sequence
        };
        if let Some(events) = &self.events {
            events
                .publish(crate::event::EventRecord::new(
                    "conversation.read",
                    None,
                    None,
                    None,
                    serde_json::json!({
                        "conversationId": conversation_id,
                        "readSequence": initialized,
                    }),
                ))
                .await;
        }
        Ok(Some(initialized))
    }

    pub async fn delete(&self, conversation_id: &str) -> Result<(), AppError> {
        let _guard = self.lock(conversation_id).await;
        if self.remove_ephemeral_locked(conversation_id) {
            self.forget_locked(conversation_id);
            self.publish_list_updated("deleted", conversation_id, None, None, true)
                .await;
            return Ok(());
        }
        let directory = self.directory(conversation_id)?;
        if !tokio::fs::try_exists(&directory).await? {
            return Err(AppError::NotFound(format!(
                "conversation {conversation_id}"
            )));
        }
        tokio::fs::remove_dir_all(directory).await?;
        self.forget_locked(conversation_id);
        self.refresh_root_mtime_if_hydrated().await;
        self.publish_list_updated("deleted", conversation_id, None, None, true)
            .await;
        Ok(())
    }

    /// Bytes on disk of one conversation directory: the sum of the regular
    /// files under it. Symbolic links are neither followed nor counted, and
    /// entries that vanish during the walk (a concurrent rewrite) are
    /// skipped. Runs on the blocking pool.
    pub async fn disk_usage(&self, conversation_id: &str) -> Result<u64, AppError> {
        if self.is_ephemeral(conversation_id) {
            return Ok(0);
        }
        let directory = self.directory(conversation_id)?;
        Ok(
            tokio::task::spawn_blocking(move || directory_bytes(&directory))
                .await
                .map_err(blocking_error)??,
        )
    }

    /// Removes a conversation if `still_eligible` accepts its current
    /// manifest and no turn is running in it, checked under the conversation
    /// lock. `Ok(None)` when it no longer exists or was refused.
    pub async fn delete_if(
        &self,
        conversation_id: &str,
        still_eligible: impl FnOnce(&ConversationManifest) -> bool,
    ) -> Result<Option<ConversationManifest>, AppError> {
        let _guard = self.lock(conversation_id).await;
        let current = match self.get_unlocked(conversation_id).await {
            Ok(value) => value,
            Err(AppError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        if matches!(
            current.status,
            super::ConversationStatus::Running | super::ConversationStatus::WaitingPermission
        ) || !still_eligible(&current)
        {
            return Ok(None);
        }
        if !self.remove_ephemeral_locked(conversation_id) {
            tokio::fs::remove_dir_all(self.directory(conversation_id)?).await?;
        }
        self.forget_locked(conversation_id);
        self.publish_list_updated("deleted", conversation_id, None, None, true)
            .await;
        Ok(Some(current))
    }

    /// Drop every cache entry of a removed conversation, its DEKs included
    /// (its keyring went with its directory). Callers hold the
    /// conversation lock.
    pub(super) fn forget_locked(&self, conversation_id: &str) {
        self.taps.remove(conversation_id);
        if let Some(keys) = &self.history {
            keys.deks().forget(conversation_id);
        }
        self.index_remove(conversation_id);
        self.tails.remove(conversation_id);
        self.last_appends.remove(conversation_id);
        self.pending_deltas.remove(conversation_id);
        self.manifests.remove(conversation_id);
        self.note_manifest_removed(conversation_id);
        self.digests.remove(conversation_id);
        self.user_message_scans.remove(conversation_id);
        self.reconciled.remove(conversation_id);
    }

    pub async fn provider_state(&self, conversation_id: &str) -> Result<ProviderState, AppError> {
        if self.is_ephemeral(conversation_id) {
            return self.ephemeral_provider_state(conversation_id);
        }
        let directory = self.directory(conversation_id)?;
        read_json(&directory.join(PROVIDER_STATE_FILE), "provider state").await
    }

    pub async fn save_provider_state(
        &self,
        conversation_id: &str,
        mut state: ProviderState,
    ) -> Result<(), AppError> {
        let _guard = self.lock(conversation_id).await;
        let manifest = self.get_unlocked(conversation_id).await?;
        if manifest.provider != state.provider {
            return Err(AppError::InvalidRequest(
                "provider state does not match conversation provider".to_owned(),
            ));
        }
        state.updated_at = Timestamp::now();
        if manifest.ephemeral {
            return self.ephemeral_save_provider_state(conversation_id, state);
        }
        let directory = self.directory(conversation_id)?;
        write_atomic_json(&directory.join(PROVIDER_STATE_FILE), &state).await
    }

    /// Cached manifest, loaded from disk on a miss. Callers hold the
    /// conversation lock.
    pub(in crate::conversation) async fn get_unlocked(
        &self,
        conversation_id: &str,
    ) -> Result<ConversationManifest, AppError> {
        if let Some(cached) = self.manifests.get(conversation_id) {
            return Ok(cached.manifest.clone());
        }
        let directory = self.directory(conversation_id)?;
        let manifest: ConversationManifest =
            read_json(&directory.join(MANIFEST_FILE), "conversation manifest").await?;
        validate_manifest(&manifest, conversation_id)?;
        self.manifests.insert(
            conversation_id.to_owned(),
            CachedManifest {
                manifest: manifest.clone(),
                dirty: false,
                flush_scheduled: false,
                persisted_snapshot: None,
                snapshot_stamp: None,
                snapshot_dirty: false,
            },
        );
        self.note_manifest_changed(&manifest);
        Ok(manifest)
    }

    /// Write the manifest and, when its snapshot changed, is dirty, was not yet
    /// verified in this process, or its on-disk `stat` stamp no longer matches
    /// (external delete/modification), its snapshot. A failed write leaves the
    /// cache authoritative and dirty so the debounce timer retries it.
    /// Callers hold the conversation lock.
    pub(in crate::conversation) async fn persist_manifest_locked(
        &self,
        manifest: &ConversationManifest,
    ) -> Result<(), AppError> {
        if manifest.ephemeral {
            self.cache_ephemeral_manifest(manifest);
            return Ok(());
        }
        let directory = self.directory(&manifest.id)?;
        let snapshot = ConversationSnapshot::from_manifest(manifest);
        let (persisted_snapshot, snapshot_stamp, snapshot_dirty) = self
            .manifests
            .get(&manifest.id)
            .map(|cached| {
                (
                    cached.persisted_snapshot.clone(),
                    cached.snapshot_stamp.clone(),
                    cached.snapshot_dirty,
                )
            })
            .unwrap_or((None, None, false));
        let manifest_written = async {
            #[cfg(test)]
            if self.manifest_write_fault.swap(false, Ordering::SeqCst) {
                return Err(AppError::from(std::io::Error::other(
                    "injected manifest write failure",
                )));
            }
            write_atomic_json(&directory.join(MANIFEST_FILE), manifest).await
        }
        .await;
        if let Err(error) = manifest_written {
            // The snapshot stamp check below was not reached, so force the
            // subsequent dirty flush to verify/repair `snapshot.json` in case
            // it was also deleted or modified externally.
            self.mark_manifest_dirty_with_snapshot_locked(manifest.clone(), true);
            return Err(error);
        }

        let snapshot_path = directory.join(SNAPSHOT_FILE);
        let unchanged_in_cache = !snapshot_dirty && persisted_snapshot.as_ref() == Some(&snapshot);
        let stamp_matches = if unchanged_in_cache {
            let current = SnapshotStamp::read(&snapshot_path).await;
            current.is_some() && current == snapshot_stamp
        } else {
            false
        };

        let next_stamp = if unchanged_in_cache && stamp_matches {
            snapshot_stamp
        } else {
            #[cfg(test)]
            self.snapshot_write_attempts.fetch_add(1, Ordering::SeqCst);
            let snapshot_written = async {
                #[cfg(test)]
                if self.snapshot_write_fault.swap(false, Ordering::SeqCst) {
                    return Err(AppError::from(std::io::Error::other(
                        "injected snapshot write failure",
                    )));
                }
                if persisted_snapshot.is_none() || persisted_snapshot.as_ref() == Some(&snapshot) {
                    write_atomic_json_if_changed(&snapshot_path, &snapshot)
                        .await
                        .map(|_| ())
                } else {
                    write_atomic_json(&snapshot_path, &snapshot).await
                }
            }
            .await;
            if let Err(error) = snapshot_written {
                // Keep `persisted_snapshot` unchanged, mark `snapshot_dirty`
                // so the dirty retry repairs `snapshot.json`, and propagate.
                self.mark_manifest_dirty_with_snapshot_locked(manifest.clone(), true);
                return Err(error);
            }
            SnapshotStamp::read(&snapshot_path).await
        };

        let mut cached = self
            .manifests
            .entry(manifest.id.clone())
            .or_insert_with(|| CachedManifest {
                manifest: manifest.clone(),
                dirty: false,
                flush_scheduled: false,
                persisted_snapshot: None,
                snapshot_stamp: None,
                snapshot_dirty: false,
            });
        cached.manifest = manifest.clone();
        cached.dirty = false;
        cached.persisted_snapshot = Some(snapshot);
        cached.snapshot_stamp = next_stamp;
        cached.snapshot_dirty = false;
        drop(cached);
        self.note_manifest_changed(manifest);
        Ok(())
    }

    /// Cache a manifest newer than `manifest.json` and make sure a flush is
    /// pending. Callers hold the conversation lock.
    pub(super) fn mark_manifest_dirty_locked(&self, manifest: ConversationManifest) {
        self.mark_manifest_dirty_with_snapshot_locked(manifest, false);
    }

    /// [`Self::mark_manifest_dirty_locked`] that optionally marks
    /// `snapshot_dirty` so [`Self::flush_manifest_locked`] repairs
    /// `snapshot.json` as well.
    pub(super) fn mark_manifest_dirty_with_snapshot_locked(
        &self,
        manifest: ConversationManifest,
        mark_snapshot_dirty: bool,
    ) {
        if manifest.ephemeral {
            self.cache_ephemeral_manifest(&manifest);
            return;
        }
        let conversation_id = manifest.id.clone();
        let mut cached = self
            .manifests
            .entry(conversation_id.clone())
            .or_insert_with(|| CachedManifest {
                manifest: manifest.clone(),
                dirty: true,
                flush_scheduled: false,
                persisted_snapshot: None,
                snapshot_stamp: None,
                snapshot_dirty: mark_snapshot_dirty,
            });
        cached.manifest = manifest.clone();
        cached.dirty = true;
        if mark_snapshot_dirty {
            cached.snapshot_dirty = true;
        }
        let already_scheduled = cached.flush_scheduled;
        if !already_scheduled {
            cached.flush_scheduled = true;
        }
        // Release the shard lock before updating index or spawning.
        drop(cached);
        self.note_manifest_changed(&manifest);
        if already_scheduled {
            return;
        }
        let store = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(MANIFEST_FLUSH_INTERVAL).await;
            let _guard = store.lock(&conversation_id).await;
            if let Some(mut cached) = store.manifests.get_mut(&conversation_id) {
                cached.flush_scheduled = false;
            }
            store.flush_manifest_logged(&conversation_id).await;
        });
    }

    /// For flushes without a caller to report to (timer, shutdown). The
    /// entry stays dirty, so the next status change or flush retries.
    pub(super) async fn flush_manifest_logged(&self, conversation_id: &str) {
        if let Err(error) = self.flush_manifest_locked(conversation_id).await {
            tracing::error!(conversation_id, error = %error, "failed to persist conversation manifest");
        }
    }

    /// Write a dirty cached manifest (and repair `snapshot.json` when
    /// `snapshot_dirty` is set). Callers hold the conversation lock.
    pub(super) async fn flush_manifest_locked(
        &self,
        conversation_id: &str,
    ) -> Result<(), AppError> {
        let (manifest, dirty, snapshot_dirty) = match self.manifests.get(conversation_id) {
            Some(cached) if cached.dirty || cached.snapshot_dirty => {
                (cached.manifest.clone(), cached.dirty, cached.snapshot_dirty)
            }
            _ => return Ok(()),
        };
        let directory = self.directory(conversation_id)?;
        if dirty {
            write_atomic_json(&directory.join(MANIFEST_FILE), &manifest).await?;
        }
        if snapshot_dirty {
            let snapshot = ConversationSnapshot::from_manifest(&manifest);
            let snapshot_path = directory.join(SNAPSHOT_FILE);
            write_atomic_json(&snapshot_path, &snapshot).await?;
            let stamp = SnapshotStamp::read(&snapshot_path).await;
            if let Some(mut cached) = self.manifests.get_mut(conversation_id) {
                cached.dirty = false;
                cached.persisted_snapshot = Some(snapshot);
                cached.snapshot_stamp = stamp;
                cached.snapshot_dirty = false;
            }
        } else if let Some(mut cached) = self.manifests.get_mut(conversation_id) {
            cached.dirty = false;
        }
        Ok(())
    }
}
