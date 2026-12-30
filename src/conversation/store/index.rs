use super::*;

pub(super) struct CachedDigest {
    /// Fingerprint of the journal files the digest describes in full.
    pub(super) files: Vec<JournalFile>,
    /// Shared so a reader takes a reference under the cache mutex and runs
    /// outside it; appends fold in place (`Arc::make_mut`, no copy once the
    /// readers are done).
    pub(super) digest: Arc<JournalDigest>,
}

pub(super) struct CachedUserMessages {
    pub(super) files: Vec<JournalFile>,
    pub(super) sequences: Arc<Vec<u64>>,
}

/// One turn outline page: every user `message.created` sequence of the
/// conversation, plus the newest of those events at or before the requested
/// bound (ascending) with the sealed frames they refer to.
#[derive(Debug)]
pub struct UserMessagePage {
    pub sequences: Arc<Vec<u64>>,
    pub events: Vec<ConversationEvent>,
    pub frames: serde_json::Map<String, Value>,
    /// Earlier user messages remain; continue with `before_sequence`.
    pub has_more: bool,
    pub before_sequence: u64,
}

pub(super) type FastScan = Option<(
    Vec<IndexPart>,
    Option<(usize, ConversationEvent)>,
    HashMap<u64, JournalDigest>,
)>;

/// Blocking cold index build. Sealed segments contribute their `.idx`
/// (checksummed, never their `.seg` bytes); when `collect_digests` is set,
/// each sealed segment's digest is retained from the same `.idx` read.
/// Plaintext files get a newline scan in which only each file's first and
/// last records are parsed: a file's first record must carry the running
/// sequence and its last must carry `first + lines − 1`. Returns `None`
/// whenever the journal differs from what appends and conversions produce —
/// no records at all, a missing final newline, an unusable `.idx`, or a
/// boundary record that fails to parse or validate. Callers then run the
/// full validating scan, which owns repairs and corruption reporting.
pub(super) fn scan_journal_fast(
    directory: &Path,
    files: &[JournalFile],
    conversation_id: &str,
    collect_digests: bool,
) -> Result<FastScan, AppError> {
    use std::io::{BufRead, Read, Seek, SeekFrom};

    let mut parts = Vec::new();
    let mut sealed_digests = HashMap::new();
    let mut expected = 1u64;
    let mut last = None;
    for (file_index, meta) in files.iter().enumerate() {
        if meta.is_sealed_segment() {
            let loaded = match segment::load_index(directory, meta.number().unwrap_or_default()) {
                Ok(loaded) => loaded,
                Err(SegmentError::Io(error)) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                Err(_) => return Ok(None),
            };
            if loaded.segment.first != expected {
                return Ok(None);
            }
            expected = loaded.segment.last + 1;
            // The tail of a journal ending in a `.seg` is decoded on demand.
            last = None;
            if collect_digests {
                sealed_digests.insert(loaded.segment.number, loaded.body.digest);
            }
            parts.push(IndexPart::Sealed(Arc::new(loaded.segment)));
            continue;
        }
        let path = directory.join(&meta.name);
        let mut file = match std::fs::File::open(&path) {
            Ok(file) => file,
            // A file that vanished since enumeration is not corruption.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let bytes = file.metadata()?.len();
        if bytes == 0 {
            continue;
        }
        let mut final_byte = [0u8; 1];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut final_byte)?;
        if final_byte[0] != b'\n' {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(0))?;
        let mut reader = std::io::BufReader::with_capacity(JOURNAL_SCAN_BUFFER_BYTES, file);
        let mut offsets = Vec::new();
        let mut cursor = 0u64;
        loop {
            let read = reader.skip_until(b'\n')? as u64;
            if read == 0 {
                break;
            }
            // `end` excludes the newline, matching `line_ranges`.
            offsets.push((cursor, cursor + read - 1));
            cursor += read;
        }
        if cursor != bytes {
            return Ok(None);
        }
        let mut file = reader.into_inner();
        let mut read_record =
            |(start, end): (u64, u64)| -> Result<Option<ConversationEvent>, AppError> {
                let mut line = vec![0u8; (end - start) as usize];
                file.seek(SeekFrom::Start(start))?;
                file.read_exact(&mut line)?;
                Ok(decode_journal_record(&line, conversation_id).ok())
            };
        let count = offsets.len() as u64;
        let first_valid = read_record(offsets[0])?
            .is_some_and(|event| validate_event(&event, conversation_id, expected).is_ok());
        if !first_valid {
            return Ok(None);
        }
        let Some(file_last) = read_record(offsets[offsets.len() - 1])?
            .filter(|event| validate_event(event, conversation_id, expected + count - 1).is_ok())
        else {
            return Ok(None);
        };
        parts.push(IndexPart::Plain {
            file: file_index,
            first: expected,
            offsets,
        });
        expected += count;
        last = Some((file_index, file_last));
    }
    if parts.is_empty() {
        return Ok(None);
    }
    Ok(Some((parts, last, sealed_digests)))
}

impl ConversationStore {
    /// Full-scan answer the digest replaced; tests keep it as the reference.
    #[cfg(test)]
    pub async fn last_user_message(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationEvent>, AppError> {
        let events = self.complete_history(conversation_id).await?;
        Ok(events.into_iter().rev().find(|event| {
            event.event_type == "message.created"
                && event.payload.get("role").and_then(Value::as_str) == Some("user")
        }))
    }

    /// Runs `read` against the conversation's journal digest, building the
    /// digest first when none matches the journal on disk. Pending stream
    /// text is journalled first, so the digest covers every emitted event.
    pub async fn digest<R>(
        &self,
        conversation_id: &str,
        read: impl FnOnce(&JournalDigest) -> R,
    ) -> Result<R, AppError> {
        let _guard = self.lock_and_flush_pending_delta(conversation_id).await;
        self.ensure_digest_locked(conversation_id, read).await
    }

    /// Make the cached digest match the journal files on disk. A miss
    /// merges the digest each sealed segment persisted in its `.idx` (no
    /// sealed bytes are read) and pages through the plaintext files with
    /// the replay index — the same validation and salvage fallback as
    /// replay, bounded by one page of events in memory — and restarts when
    /// a repair changed the journal mid-build. An absent journal has the
    /// empty digest and caches nothing. Callers hold the conversation lock.
    pub(super) async fn ensure_digest_locked<R>(
        &self,
        conversation_id: &str,
        read: impl FnOnce(&JournalDigest) -> R,
    ) -> Result<R, AppError> {
        if self.is_ephemeral(conversation_id) {
            let digest = self.ephemeral_digest(conversation_id)?;
            return Ok(read(&digest));
        }
        let directory = self.directory(conversation_id)?;
        let files = self.files_locked(conversation_id, &directory).await?;
        if files.is_empty() {
            self.digests.remove(conversation_id);
            return Ok(read(&JournalDigest::default()));
        }
        // `read` runs on the entry it found or built (the bounded cache may
        // evict it again before a later lookup), outside the cache mutex.
        if let Some(digest) = self
            .digests
            .with(conversation_id, |cached| {
                (cached.files == files).then(|| Arc::clone(&cached.digest))
            })
            .flatten()
        {
            return Ok(read(&digest));
        }
        self.digests.remove(conversation_id);
        // One pass normally suffices; a second follows a salvage rewrite.
        for _ in 0..3 {
            let (directory, mut index, mut sealed_digests) =
                self.replay_journal_inner(conversation_id, true).await?;
            let start_files = index.files.clone();
            let ranges: Vec<(Option<u64>, u64, u64)> = index
                .parts
                .iter()
                .map(|part| match part {
                    IndexPart::Sealed(segment) => {
                        (Some(segment.number), part.first(), part.count())
                    }
                    IndexPart::Plain { .. } => (None, part.first(), part.count()),
                })
                .collect();
            let mut digest = JournalDigest::default();
            let mut complete = true;
            'parts: for (number, first, count) in ranges {
                if let Some(number) = number {
                    if let Some(segment_digest) = sealed_digests.remove(&number) {
                        digest.merge(segment_digest);
                        continue;
                    }
                    #[cfg(test)]
                    self.digest_idx_fallback_reads
                        .fetch_add(1, Ordering::Relaxed);
                    let path = directory.clone();
                    let loaded =
                        tokio::task::spawn_blocking(move || segment::load_index(&path, number))
                            .await
                            .map_err(blocking_error)?;
                    match loaded {
                        Ok(loaded) => digest.merge(loaded.body.digest),
                        Err(error) => {
                            // Unreadable since the index was built: salvage
                            // through the page path, then start over.
                            tracing::warn!(conversation_id, number, error = %error, "sealed segment index unreadable while building the digest");
                            self.salvage_segment_locked(conversation_id, &directory, number)
                                .await?;
                            complete = false;
                            break 'parts;
                        }
                    }
                    continue;
                }
                let mut from = (first - 1) as usize;
                let end = (first - 1 + count) as usize;
                while from < end {
                    let page = self
                        .read_indexed_page_with_index(
                            conversation_id,
                            &directory,
                            &mut index,
                            PageAnchor::Start,
                            ReplayDetail::Full,
                            |_| (from, from.saturating_add(MAX_REPLAY_LIMIT).min(end)),
                        )
                        .await?;
                    #[cfg(test)]
                    if self.evict_index_each_digest_page.load(Ordering::SeqCst) {
                        self.evict_index_cache_for_tests();
                    }
                    let (to, events) = (page.to, page.events);
                    if self.files_locked(conversation_id, &directory).await? != start_files {
                        complete = false;
                        break 'parts;
                    }
                    if events.is_empty() || to <= from {
                        if !index.fully_validated {
                            tracing::warn!(
                                conversation_id,
                                from,
                                end,
                                "digest page ended prematurely; re-validating journal"
                            );
                            self.validate_journal_locked(conversation_id).await?;
                            complete = false;
                            break 'parts;
                        }
                        return Err(AppError::InvalidRequest(format!(
                            "conversation {conversation_id} journal digest read ended early at offset {from} of {end}"
                        )));
                    }
                    for event in &events {
                        digest.apply(event);
                    }
                    from = to;
                }
            }
            if complete && self.files_locked(conversation_id, &directory).await? == start_files {
                let result = read(&digest);
                self.digests.insert(
                    conversation_id,
                    CachedDigest {
                        files: start_files,
                        digest: Arc::new(digest),
                    },
                );
                return Ok(result);
            }
        }
        Err(AppError::Conflict(format!(
            "conversation {conversation_id} journal kept changing while its digest was built"
        )))
    }

    /// The conversation's ordered journal files, after crash
    /// reconciliation of its directory once per process. Callers hold the
    /// conversation lock.
    pub(in crate::conversation) async fn files_locked(
        &self,
        conversation_id: &str,
        directory: &Path,
    ) -> Result<Vec<JournalFile>, AppError> {
        if !self.reconciled.contains_key(conversation_id) {
            let building = self.sealing.contains_key(conversation_id);
            let path = directory.to_owned();
            let outcome =
                tokio::task::spawn_blocking(move || segment::reconcile_directory(&path, building))
                    .await
                    .map_err(blocking_error)??;
            if outcome.changed {
                tracing::warn!(
                    conversation_id,
                    "reconciled journal segments after an interrupted conversion"
                );
                self.index_remove(conversation_id);
                self.digests.remove(conversation_id);
                self.tails.remove(conversation_id);
            }
            self.reconciled.insert(conversation_id.to_owned(), ());
        }
        if let Some(cached) = self.file_lists.with(conversation_id, |files| files.clone()) {
            if active_file_matches(directory, &cached).await {
                return Ok(cached);
            }
        }
        let files = journal_files(directory).await?;
        // An empty listing is not kept: a conversation published later may
        // start with sealed files only.
        if !files.is_empty() {
            self.file_lists.insert(conversation_id, files.clone());
        }
        Ok(files)
    }

    /// Shared replay prelude: the manifest must exist and the index — a
    /// rebuildable cache — must match the journal files on disk. Returns
    /// the conversation directory replay pages read segments from.
    /// Callers hold the conversation lock.
    pub(super) async fn replay_journal(&self, conversation_id: &str) -> Result<PathBuf, AppError> {
        let (directory, _, _) = self.replay_journal_inner(conversation_id, false).await?;
        Ok(directory)
    }

    /// [`Self::replay_journal`] returning the owned `Arc<JournalIndex>` so
    /// callers stay immune to concurrent evictions from the global LRU cache.
    pub(super) async fn replay_journal_with_index(
        &self,
        conversation_id: &str,
    ) -> Result<(PathBuf, Arc<JournalIndex>), AppError> {
        let (directory, index, _) = self.replay_journal_inner(conversation_id, false).await?;
        Ok((directory, index))
    }

    /// [`Self::replay_journal`] that optionally returns the sealed-segment
    /// digests already parsed during a cold fast-index scan, so a simultaneous
    /// digest cold build reads each `.idx` file only once.
    pub(super) async fn replay_journal_inner(
        &self,
        conversation_id: &str,
        collect_digests: bool,
    ) -> Result<(PathBuf, Arc<JournalIndex>, HashMap<u64, JournalDigest>), AppError> {
        let directory = self.directory(conversation_id)?;
        if !tokio::fs::try_exists(directory.join(MANIFEST_FILE)).await? {
            return Err(AppError::NotFound(format!(
                "conversation {conversation_id}"
            )));
        }
        let files = self.files_locked(conversation_id, &directory).await?;
        if files.is_empty() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
        }
        if let Some(index) = self
            .index_arc(conversation_id)
            .filter(|index| index.files == files)
        {
            return Ok((directory, index, HashMap::new()));
        }
        match self
            .index_journal_fast(conversation_id, &directory, files, collect_digests)
            .await?
        {
            Some((index, digests)) => Ok((directory, index, digests)),
            None => {
                // Validate and repair once; the index is only a rebuildable cache.
                let index = self.validate_journal_locked(conversation_id).await?;
                Ok((directory, index, HashMap::new()))
            }
        }
    }

    /// Cold index build without deserializing every record: each sealed
    /// segment contributes its `.idx` (no `.seg` bytes are read) and each
    /// plaintext file a newline scan plus validation of its boundary
    /// records. Returns `None` when the journal is not in the clean shape
    /// appends and conversions leave behind so the caller runs the full
    /// validating scan with its repairs.
    pub(super) async fn index_journal_fast(
        &self,
        conversation_id: &str,
        directory: &Path,
        files: Vec<JournalFile>,
        collect_digests: bool,
    ) -> Result<Option<(Arc<JournalIndex>, HashMap<u64, JournalDigest>)>, AppError> {
        let path = directory.to_owned();
        let id = conversation_id.to_owned();
        let scan_files = files.clone();
        let scanned = tokio::task::spawn_blocking(move || {
            scan_journal_fast(&path, &scan_files, &id, collect_digests)
        })
        .await
        .map_err(blocking_error)??;
        let Some((parts, last, sealed_digests)) = scanned else {
            tracing::debug!(
                conversation_id,
                "journal needs a full scan to build its replay index"
            );
            return Ok(None);
        };
        if let Some((file, event)) = last {
            self.tails.insert(
                conversation_id,
                JournalTail {
                    name: files[file].name.clone(),
                    bytes: files[file].bytes,
                    modified: files[file].modified,
                    event: Arc::new(event),
                },
            );
        }
        let index = self.index_put(
            conversation_id,
            JournalIndex {
                files,
                parts,
                fully_validated: false,
            },
        );
        Ok(Some((index, sealed_digests)))
    }
}
