use super::*;

/// Append the newline an interrupted write left off the final record.
pub(super) async fn terminate_journal(path: &Path) -> Result<(), AppError> {
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .await?;
    file.write_all(b"\n").await?;
    file.flush().await?;
    file.sync_data().await?;
    Ok(())
}

/// Quarantine the journal tail starting at `start` bytes into
/// `files[segment]` and covering every later plaintext file. The copy is
/// written as one concatenated stream so a tail spanning several files
/// lands in a single backup.
pub(super) async fn quarantine_tail(
    directory: &Path,
    files: &[JournalFile],
    segment: usize,
    start: u64,
) -> Result<(), AppError> {
    let copy_path = corrupt_copy_path(&directory.join(EVENTS_FILE), "jsonl");
    let copy = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&copy_path)
        .await?;
    set_owner_only(&copy_path, false).await?;
    let mut writer = tokio::io::BufWriter::with_capacity(JOURNAL_SCAN_BUFFER_BYTES, copy);
    for (index, file) in files.iter().enumerate().skip(segment) {
        if file.is_sealed_segment() {
            continue;
        }
        match tokio::fs::read(directory.join(&file.name)).await {
            Ok(bytes) => {
                let offset = if index == segment { start as usize } else { 0 };
                writer.write_all(&bytes[offset.min(bytes.len())..]).await?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    writer.flush().await?;
    writer.into_inner().sync_all().await?;
    Ok(())
}

/// `events.corrupt.<UTC timestamp>.<extension>` next to the journal: where
/// damaged journal bytes are kept before recovery cuts or rewrites them.
pub(super) fn corrupt_copy_path(path: &Path, extension: &str) -> PathBuf {
    path.with_file_name(format!(
        "events.corrupt.{}.{extension}",
        Timestamp::now().strftime("%Y%m%dT%H%M%S%.6fZ")
    ))
}

/// One entry of a salvaged plaintext run, in sequence order.
pub(super) enum SalvagedEntry {
    /// A valid record and its line range inside `file` — `end` excludes
    /// the newline, matching `line_ranges`.
    Record {
        file: usize,
        sequence: u64,
        start: u64,
        end: u64,
    },
    /// Sequences `run_start..run_start + run_length` that no valid line
    /// holds, placed in `file` (where the corrupt lines began) and stamped
    /// with the previous valid record's time and provider.
    Lost {
        file: usize,
        run_start: u64,
        run_length: u64,
        time: Option<Timestamp>,
        provider: Option<crate::conversation::ProviderKind>,
    },
}

impl SalvagedEntry {
    pub(super) fn file(&self) -> usize {
        match self {
            Self::Record { file, .. } | Self::Lost { file, .. } => *file,
        }
    }
}

/// Corrupt lines since the last valid record.
pub(super) struct PendingCorrupt {
    /// File and byte offset of the run's first line.
    pub(super) file: usize,
    pub(super) start: u64,
    pub(super) lines: u64,
    pub(super) bytes: u64,
    pub(super) files: BTreeSet<usize>,
}

/// Result of [`scan_plain_run`]: the run's index parts when it is clean,
/// otherwise everything [`ConversationStore::repair_plain_run`] needs.
pub(super) struct PlainRunScan {
    pub(super) parts: Vec<IndexPart>,
    /// Next sequence after the run.
    pub(super) expected: u64,
    /// The run's newest record and the file holding it.
    pub(super) last: Option<(usize, ConversationEvent)>,
    pub(super) entries: Vec<SalvagedEntry>,
    /// Files that must be rewritten: they hold interior corrupt lines or
    /// receive placeholders.
    pub(super) damaged: BTreeSet<usize>,
    /// `(file, byte offset)` where corrupt lines no valid record follows
    /// begin; everything from there to the journal end is a tail.
    pub(super) corrupt_tail: Option<(usize, u64)>,
    /// The last non-empty file lacks its final newline.
    pub(super) unterminated: Option<usize>,
}

impl PlainRunScan {
    pub(super) fn needs_repair(&self) -> bool {
        !self.damaged.is_empty() || self.corrupt_tail.is_some() || self.unterminated.is_some()
    }
}

/// Validate a run of plaintext journal files line by line, file by file, so
/// a journal of any size is checked without concatenating its files. A line
/// is corrupt when it does not parse as one record of this conversation
/// (garbage, a torn write, two records glued onto one line) or its sequence
/// does not continue the previous valid record. Each corrupt run is bounded
/// by the valid records around it: after valid sequence `p`, the next valid
/// record `q > p` resumes the journal and `p + 1..q` are lost. `q` is only
/// accepted while the lost count fits in the corrupt lines seen (one record
/// per line plus one per [`MIN_JOURNAL_RECORD_BYTES`]); otherwise the record
/// is itself treated as corrupt, so a damaged sequence number cannot swallow
/// the rest of the journal. A sealed segment after the run (`barrier`, its
/// first sequence) ends the run like a valid record would; without one,
/// corrupt lines no valid record follows are a tail. Blocking.
pub(super) fn scan_plain_run(
    directory: &Path,
    run: &[(usize, JournalFile)],
    conversation_id: &str,
    expected_first: u64,
    barrier: Option<u64>,
) -> Result<PlainRunScan, AppError> {
    let mut expected = expected_first;
    let mut entries = Vec::new();
    let mut damaged = BTreeSet::new();
    let mut pending: Option<PendingCorrupt> = None;
    let mut last: Option<(usize, ConversationEvent)> = None;
    let mut unterminated = None;
    let mut present = Vec::new();
    for (file, meta) in run {
        let bytes = match std::fs::read(directory.join(&meta.name)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        present.push(*file);
        if !bytes.is_empty() {
            unterminated = (bytes.last() != Some(&b'\n')).then_some(*file);
        }
        for (start, end) in line_ranges(&bytes) {
            let line = trim_ascii(&bytes[start..end]);
            if line.is_empty() {
                continue;
            }
            let record = decode_journal_record(line, conversation_id)
                .ok()
                .filter(|event| {
                    event.sequence >= expected
                        && barrier.is_none_or(|barrier| event.sequence < barrier)
                        && validate_event(event, conversation_id, event.sequence).is_ok()
                });
            if let Some(event) = record {
                let lost = event.sequence - expected;
                let capacity = pending.as_ref().map_or(0, |pending| {
                    pending
                        .lines
                        .saturating_add(pending.bytes / MIN_JOURNAL_RECORD_BYTES as u64)
                });
                if lost <= capacity {
                    if let Some(corrupt) = pending.take() {
                        damaged.extend(corrupt.files);
                        if lost > 0 {
                            entries.push(SalvagedEntry::Lost {
                                file: corrupt.file,
                                run_start: expected,
                                run_length: lost,
                                time: last.as_ref().map(|(_, event)| event.time),
                                provider: last.as_ref().and_then(|(_, event)| event.provider),
                            });
                        }
                    }
                    expected = event.sequence + 1;
                    entries.push(SalvagedEntry::Record {
                        file: *file,
                        sequence: event.sequence,
                        start: start as u64,
                        end: end as u64,
                    });
                    last = Some((*file, event));
                    continue;
                }
            }
            let corrupt = pending.get_or_insert(PendingCorrupt {
                file: *file,
                start: start as u64,
                lines: 0,
                bytes: 0,
                files: BTreeSet::new(),
            });
            corrupt.lines += 1;
            corrupt.bytes += (end - start + 1) as u64;
            corrupt.files.insert(*file);
        }
    }
    let mut corrupt_tail = None;
    match barrier {
        Some(barrier) => {
            if expected > barrier {
                return Err(AppError::InvalidRequest(format!(
                    "conversation {conversation_id} journal overlaps its sealed segment at sequence {barrier}"
                )));
            }
            // The sealed segment fixes where the run must end; anything
            // missing before it is lost interior history.
            if expected < barrier || pending.is_some() {
                let place = pending
                    .as_ref()
                    .map(|corrupt| corrupt.file)
                    .or(present.last().copied());
                if let Some(corrupt) = pending.take() {
                    damaged.extend(corrupt.files);
                }
                if let (Some(file), true) = (place, expected < barrier) {
                    damaged.insert(file);
                    entries.push(SalvagedEntry::Lost {
                        file,
                        run_start: expected,
                        run_length: barrier - expected,
                        time: last.as_ref().map(|(_, event)| event.time),
                        provider: last.as_ref().and_then(|(_, event)| event.provider),
                    });
                    expected = barrier;
                }
            }
        }
        None => corrupt_tail = pending.map(|corrupt| (corrupt.file, corrupt.start)),
    }
    let mut parts = Vec::new();
    for entry in &entries {
        if let SalvagedEntry::Record {
            file,
            sequence,
            start,
            end,
        } = entry
        {
            match parts.last_mut() {
                Some(IndexPart::Plain {
                    file: part_file,
                    offsets,
                    ..
                }) if part_file == file => offsets.push((*start, *end)),
                _ => parts.push(IndexPart::Plain {
                    file: *file,
                    first: *sequence,
                    offsets: vec![(*start, *end)],
                }),
            }
        }
    }
    Ok(PlainRunScan {
        parts,
        expected,
        last,
        entries,
        damaged,
        corrupt_tail,
        unterminated,
    })
}

/// First (or, with `last`, newest) sequence a journal file holds; `None`
/// when it holds no readable boundary record. Blocking.
pub(super) fn boundary_sequence(
    directory: &Path,
    file: &JournalFile,
    conversation_id: &str,
    last: bool,
) -> Result<Option<u64>, AppError> {
    if file.is_sealed_segment() {
        let number = file.number().unwrap_or_default();
        return Ok(
            segment::segment_sequence_range(directory, number).map(|(first, last_seq)| {
                if last {
                    last_seq
                } else {
                    first
                }
            }),
        );
    }
    let bytes = match std::fs::read(directory.join(&file.name)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let ranges = line_ranges(&bytes);
    let decode = |(start, end): &(usize, usize)| {
        decode_journal_record(trim_ascii(&bytes[*start..*end]), conversation_id)
            .ok()
            .map(|event| event.sequence)
    };
    Ok(if last {
        ranges.iter().rev().find_map(decode)
    } else {
        ranges.iter().find_map(decode)
    })
}

/// Atomically replace the journal at `path` with `lines` (records without
/// their newline): temp file, fsync, rename, directory fsync. Returns the
/// replay index offsets of the new file.
pub(super) async fn replace_journal<L: AsRef<[u8]>>(
    path: &Path,
    lines: &[L],
) -> Result<Vec<(u64, u64)>, AppError> {
    let directory = path
        .parent()
        .ok_or_else(|| AppError::InvalidRequest("journal has no parent directory".to_owned()))?;
    let temporary = directory.join(format!(".events.{}.tmp", Uuid::new_v4().simple()));
    let file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)
        .await?;
    let written = async {
        set_owner_only(&temporary, false).await?;
        let mut writer = tokio::io::BufWriter::with_capacity(JOURNAL_SCAN_BUFFER_BYTES, file);
        let mut offsets = Vec::with_capacity(lines.len());
        let mut cursor = 0u64;
        for line in lines {
            let line = line.as_ref();
            writer.write_all(line).await?;
            writer.write_all(b"\n").await?;
            offsets.push((cursor, cursor + line.len() as u64));
            cursor += line.len() as u64 + 1;
        }
        writer.flush().await?;
        writer.into_inner().sync_all().await?;
        crate::secure_fs::replace_file_async(&temporary, path).await?;
        Ok::<_, AppError>(offsets)
    }
    .await;
    let offsets = match written {
        Ok(offsets) => offsets,
        Err(error) => {
            let _ = tokio::fs::remove_file(&temporary).await;
            return Err(error);
        }
    };
    set_owner_only(path, false).await?;
    sync_directory(directory).await?;
    Ok(offsets)
}

impl ConversationStore {
    /// Rebuild sealed segment `number` from what still reads (see
    /// [`segment::salvage_segment`]), keeping the damaged files as
    /// `events.corrupt.<ts>.seg`/`.idx`. Callers hold the conversation lock.
    pub(super) async fn salvage_segment_locked(
        &self,
        conversation_id: &str,
        directory: &Path,
        number: u64,
    ) -> Result<(), AppError> {
        // The range comes from the index when it still knows the segment,
        // else from its neighbours.
        let known = self
            .index_get(conversation_id, |index| {
                index.parts.iter().find_map(|part| match part {
                    IndexPart::Sealed(segment) if segment.number == number => {
                        Some((segment.first, Some(segment.last)))
                    }
                    _ => None,
                })
            })
            .flatten();
        let (first, last) = match known {
            Some(range) => range,
            None => {
                self.neighbour_range(conversation_id, directory, number)
                    .await?
            }
        };
        let backup = corrupt_copy_path(&directory.join(EVENTS_FILE), "seg");
        let backup_name = backup
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let path = directory.to_owned();
        let id = conversation_id.to_owned();
        let lost = tokio::task::spawn_blocking(move || {
            let salvaged = segment::salvage_segment(&path, &id, number, first, last, &backup_name)?;
            let salvaged_first = salvaged.prepared.body.first_sequence;
            let salvaged_last = salvaged.prepared.body.last_sequence;
            if let Err(error) =
                segment::replace_with_salvaged(&path, &salvaged.prepared, &backup_name)
            {
                salvaged.prepared.discard();
                return Err(error);
            }
            // Only remove leftover plain shards AFTER verifying the rebuilt
            // segment is durably readable and passes whole-segment hashing.
            let verified = segment::load_index(&path, number)
                .ok()
                .is_some_and(|loaded| {
                    loaded.segment.first == salvaged_first
                        && loaded.segment.last == salvaged_last
                        && segment::verify_segment_file(
                            &path.join(segment::segment_name(number)),
                            &loaded.body,
                        )
                        .unwrap_or(false)
                });
            if verified {
                let _ = segment::remove_recovered_plain_leftovers(
                    &path,
                    salvaged_first,
                    salvaged_last,
                    &salvaged.lost_ranges,
                );
            }
            Ok(salvaged.lost)
        })
        .await
        .map_err(blocking_error)?
        .map_err(|error| segment_error(conversation_id, number, error))?;
        tracing::warn!(
            conversation_id,
            number,
            lost_records = lost,
            "salvaged corrupt sealed journal segment; lost records replaced with placeholders"
        );
        self.file_lists.remove(conversation_id);
        self.index_remove(conversation_id);
        self.digests.remove(conversation_id);
        self.user_message_scans.remove(conversation_id);
        self.tails.remove(conversation_id);
        Ok(())
    }

    /// Sequence range of segment `number` from the files around it, for a
    /// segment whose own index is unusable: it starts after the previous
    /// file's last record and ends before the next file's first.
    pub(super) async fn neighbour_range(
        &self,
        conversation_id: &str,
        directory: &Path,
        number: u64,
    ) -> Result<(u64, Option<u64>), AppError> {
        let files = journal_files(directory).await?;
        let position = files
            .iter()
            .position(|file| file.is_sealed_segment() && file.number() == Some(number))
            .ok_or_else(|| {
                AppError::NotFound(format!("conversation {conversation_id} segment {number}"))
            })?;
        let path = directory.to_owned();
        let id = conversation_id.to_owned();
        let before = files[..position].to_vec();
        let after = files[position + 1..].to_vec();
        tokio::task::spawn_blocking(move || {
            let seg_walked = segment::segment_sequence_range(&path, number);
            let first = match before.last() {
                None => 1,
                Some(file) => boundary_sequence(&path, file, &id, true)?
                    .map(|last| last + 1)
                    .ok_or_else(|| {
                        AppError::InvalidRequest(format!(
                            "conversation {id} journal has no readable record before segment {number}"
                        ))
                    })?,
            };
            // Skip any leftover plaintext shard whose sequences fall inside
            // this segment's own range so salvage does not truncate to `last < first`.
            let min_next = seg_walked.map_or(first, |(_, walked_last)| walked_last.max(first));
            let mut last = None;
            for file in &after {
                if file.bytes == 0 {
                    continue;
                }
                if let Some(next) = boundary_sequence(&path, file, &id, false)? {
                    if next > min_next {
                        last = Some(next - 1);
                        break;
                    }
                }
            }
            Ok::<_, AppError>((first, last))
        })
        .await
        .map_err(blocking_error)?
    }

    /// The journal's newest record, read from the end of the file only, and
    /// whether the journal ends with a newline (`false`: an interrupted write
    /// left the final record unterminated). Startup uses it to skip the full
    /// scan of settled conversations; it neither validates nor repairs the
    /// rest of the journal, which the first full read does.
    pub async fn journal_tail(
        &self,
        conversation_id: &str,
    ) -> Result<(Option<ConversationEvent>, bool), AppError> {
        let _guard = self.lock_and_flush_pending_delta(conversation_id).await;
        if self.is_ephemeral(conversation_id) {
            return Ok((self.ephemeral_last_event(conversation_id)?, true));
        }
        self.read_last_event(conversation_id).await
    }

    /// Full-scan recovery the digest replaced, plus the history tests check.
    #[cfg(test)]
    pub async fn recover_with_history(
        &self,
        conversation_id: &str,
    ) -> Result<(ConversationManifest, Vec<ConversationEvent>), AppError> {
        {
            let _guard = self.lock(conversation_id).await;
            self.validate_journal_locked(conversation_id).await?;
        }
        let manifest = self.recover(conversation_id).await?;
        let history = self.complete_history(conversation_id).await?;
        Ok((manifest, history))
    }

    /// Bring the manifest in line with the journal after a restart: its
    /// sequence, time and status (an unfinished turn becomes `Interrupted`)
    /// come from the digest, so the journal is never loaded whole.
    pub async fn recover(&self, conversation_id: &str) -> Result<ConversationManifest, AppError> {
        let _guard = self.lock_and_flush_pending_delta(conversation_id).await;
        let mut manifest = self.get_unlocked(conversation_id).await?;
        if manifest.ephemeral {
            return self.ephemeral_recover_locked(conversation_id, manifest);
        }
        let (last_sequence, last_time, mut status) = self
            .ensure_digest_locked(conversation_id, |digest| {
                (
                    digest.last_sequence(),
                    digest.last_time(),
                    digest.status_from(super::ConversationStatus::Idle),
                )
            })
            .await?;
        if status == super::ConversationStatus::Running
            || status == super::ConversationStatus::WaitingPermission
        {
            status = super::ConversationStatus::Interrupted;
        }
        let updated_at = last_time.unwrap_or(manifest.updated_at);
        // Most journals already match their manifest. Rewriting it anyway cost
        // two atomic writes with full syncs per conversation on every start.
        let unchanged = manifest.last_sequence == last_sequence
            && manifest.status == status
            && manifest.updated_at == updated_at;
        manifest.last_sequence = last_sequence;
        manifest.status = status;
        manifest.updated_at = updated_at;
        if !unchanged {
            self.persist_manifest_locked(&manifest).await?;
        }
        Ok(manifest)
    }

    /// Validate every record of the journal and repair what is damaged,
    /// then cache a fully validated index. Sealed segments are checked
    /// through their `.idx` (an unusable one triggers segment salvage);
    /// each run of plaintext files is scanned line by line: interior
    /// corruption is rewritten in the damaged files only, with a
    /// `journal.recordLost` placeholder per lost sequence and the damaged
    /// files backed up to `events.corrupt.<ts>.jsonl`; a corrupt tail is
    /// quarantined and cut; a missing final newline is added. Memory is
    /// bounded by offsets, not events. Callers hold the conversation lock.
    pub(super) async fn validate_journal_locked(
        &self,
        conversation_id: &str,
    ) -> Result<Arc<JournalIndex>, AppError> {
        let directory = self.directory(conversation_id)?;
        for _ in 0..4 {
            let files = self.files_locked(conversation_id, &directory).await?;
            let mut parts = Vec::new();
            let mut expected = 1u64;
            let mut tail: Option<(usize, ConversationEvent)> = None;
            let mut repaired = false;
            let mut position = 0usize;
            while position < files.len() {
                if files[position].is_sealed_segment() {
                    let number = files[position].number().unwrap_or_default();
                    let path = directory.clone();
                    let loaded = tokio::task::spawn_blocking(move || {
                        let loaded = segment::load_index(&path, number)?;
                        if !segment::verify_segment_file(
                            &path.join(segment::segment_name(number)),
                            &loaded.body,
                        )? {
                            return Err(SegmentError::Invalid(
                                "segment checksum does not match its index".to_owned(),
                            ));
                        }
                        Ok(loaded)
                    })
                    .await
                    .map_err(blocking_error)?;
                    match loaded {
                        Ok(loaded) if loaded.segment.first == expected => {
                            expected = loaded.segment.last + 1;
                            tail = None;
                            parts.push(IndexPart::Sealed(Arc::new(loaded.segment)));
                            position += 1;
                            continue;
                        }
                        Ok(loaded) => {
                            return Err(AppError::InvalidRequest(format!(
                                "conversation {conversation_id} journal segment {number} starts at \
                                 sequence {} where {expected} belongs",
                                loaded.segment.first
                            )));
                        }
                        Err(SegmentError::Io(error))
                            if error.kind() != std::io::ErrorKind::NotFound =>
                        {
                            return Err(error.into());
                        }
                        Err(reason) => {
                            // A missing `.idx` is as unusable as a damaged one.
                            let reason = reason.to_string();
                            tracing::warn!(
                                conversation_id,
                                number,
                                reason,
                                "sealed journal segment index unusable"
                            );
                            self.salvage_segment_locked(conversation_id, &directory, number)
                                .await?;
                            repaired = true;
                            break;
                        }
                    }
                }
                // A run of plaintext files up to the next sealed segment,
                // whose first sequence bounds any loss inside the run.
                let end = files[position..]
                    .iter()
                    .position(JournalFile::is_sealed_segment)
                    .map_or(files.len(), |offset| position + offset);
                let barrier = if end < files.len() {
                    let path = directory.clone();
                    let id = conversation_id.to_owned();
                    let file = files[end].clone();
                    let next = tokio::task::spawn_blocking(move || {
                        boundary_sequence(&path, &file, &id, false)
                    })
                    .await
                    .map_err(blocking_error)??;
                    Some(next.ok_or_else(|| {
                        AppError::InvalidRequest(format!(
                            "conversation {conversation_id} sealed segment after plaintext journal is unreadable"
                        ))
                    })?)
                } else {
                    None
                };
                let path = directory.clone();
                let id = conversation_id.to_owned();
                let run: Vec<(usize, JournalFile)> = (position..end)
                    .map(|index| (index, files[index].clone()))
                    .collect();
                let scan = tokio::task::spawn_blocking(move || {
                    scan_plain_run(&path, &run, &id, expected, barrier)
                })
                .await
                .map_err(blocking_error)??;
                if scan.needs_repair() {
                    self.repair_plain_run(conversation_id, &directory, &files, scan)
                        .await?;
                    repaired = true;
                    break;
                }
                expected = scan.expected;
                if let Some(last) = scan.last {
                    tail = Some(last);
                }
                parts.extend(scan.parts);
                position = end;
            }
            if repaired {
                self.file_lists.remove(conversation_id);
                self.index_remove(conversation_id);
                self.digests.remove(conversation_id);
                self.tails.remove(conversation_id);
                self.follow_repaired_journal_locked(conversation_id).await?;
                continue;
            }
            match tail {
                Some((file, event)) => {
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
                None => {
                    self.tails.remove(conversation_id);
                }
            }
            let index = self.index_put(
                conversation_id,
                JournalIndex {
                    files,
                    parts,
                    fully_validated: true,
                },
            );
            return Ok(index);
        }
        Err(AppError::Conflict(format!(
            "conversation {conversation_id} journal kept changing while it was repaired"
        )))
    }

    /// Apply the repairs a [`PlainRunScan`] found. Callers hold the
    /// conversation lock.
    pub(super) async fn repair_plain_run(
        &self,
        conversation_id: &str,
        directory: &Path,
        files: &[JournalFile],
        mut scan: PlainRunScan,
    ) -> Result<(), AppError> {
        if scan.corrupt_tail.is_some() {
            // The cut records' sequences are written again by the next
            // appends while the cut bytes survive in the quarantine copy:
            // the key that may have sealed them is spent.
            self.abandon_record_key(conversation_id).await;
        }
        if let Some((segment, _)) = scan.corrupt_tail {
            if scan.damaged.is_empty() {
                // Quarantine first: the tail copy must hold the original
                // bytes.
                let (segment, start) = scan.corrupt_tail.expect("tail is present");
                quarantine_tail(directory, files, segment, start).await?;
            } else {
                // The interior backup covers the tail as well: its files
                // are rewritten with their valid records only.
                scan.damaged.extend(
                    (segment..files.len()).filter(|index| !files[*index].is_sealed_segment()),
                );
            }
        }
        let mut rewritten = BTreeSet::new();
        if !scan.damaged.is_empty() {
            let backup = corrupt_copy_path(&directory.join(EVENTS_FILE), "jsonl");
            let backup_name = backup
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            // The damaged files, concatenated in journal order, must be
            // durable before any of them is rewritten.
            {
                let copy = tokio::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&backup)
                    .await?;
                set_owner_only(&backup, false).await?;
                let mut writer =
                    tokio::io::BufWriter::with_capacity(JOURNAL_SCAN_BUFFER_BYTES, copy);
                for file in &scan.damaged {
                    writer
                        .write_all(&tokio::fs::read(directory.join(&files[*file].name)).await?)
                        .await?;
                }
                writer.flush().await?;
                writer.into_inner().sync_all().await?;
            }
            sync_directory(directory).await?;
            let mut lost_records = 0u64;
            for file in &scan.damaged {
                let bytes = tokio::fs::read(directory.join(&files[*file].name)).await?;
                let mut lines: Vec<Vec<u8>> = Vec::new();
                for entry in scan.entries.iter().filter(|entry| entry.file() == *file) {
                    match entry {
                        SalvagedEntry::Record { start, end, .. } => {
                            lines.push(trim_ascii(&bytes[*start as usize..*end as usize]).to_vec());
                        }
                        SalvagedEntry::Lost {
                            run_start,
                            run_length,
                            time,
                            provider,
                            ..
                        } => {
                            for sequence in *run_start..run_start + run_length {
                                let mut placeholder = ConversationEvent::new(
                                    conversation_id,
                                    sequence,
                                    JOURNAL_RECORD_LOST_EVENT,
                                    serde_json::json!({
                                        "reason": "corrupt",
                                        "runStart": run_start,
                                        "runLength": run_length,
                                        "backup": backup_name,
                                    }),
                                );
                                placeholder.time =
                                    time.unwrap_or_else(|| truncate_to_micros(Timestamp::now()));
                                placeholder.provider = *provider;
                                lines.push(encode_record(&placeholder)?);
                            }
                            lost_records += run_length;
                        }
                    }
                }
                replace_journal(&directory.join(&files[*file].name), &lines).await?;
                rewritten.insert(*file);
            }
            tracing::warn!(
                conversation_id,
                lost_records,
                backup = %backup_name,
                "salvaged corrupt conversation journal; lost records replaced with placeholders"
            );
        }
        if let Some((segment, start)) = scan.corrupt_tail {
            // Nothing valid follows these lines, so they are an interrupted
            // write rather than lost history: cut the journal back to its
            // last valid record. A corrupt tail is a suffix, so it may span
            // several trailing files; wholly corrupt sealed ones are
            // deleted, the one containing `start` is truncated (unless the
            // interior rewrite already dropped its tail lines), and an
            // empty active file is kept so the journal still ends in
            // `events.jsonl`.
            for (index, entry) in files.iter().enumerate().skip(segment) {
                if rewritten.contains(&index) || entry.is_sealed_segment() {
                    continue;
                }
                let path = directory.join(&entry.name);
                if index > segment && entry.name != EVENTS_FILE {
                    tokio::fs::remove_file(&path).await?;
                    continue;
                }
                let file = tokio::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .await?;
                file.set_len(if index == segment { start } else { 0 })
                    .await?;
                file.sync_all().await?;
            }
            sync_directory(directory).await?;
            let quarantined: u64 = files[segment..]
                .iter()
                .map(|file| file.bytes)
                .sum::<u64>()
                .saturating_sub(start);
            tracing::warn!(
                conversation_id,
                quarantined_bytes = quarantined,
                "recovered invalid conversation journal tail"
            );
        } else if let Some(last) = scan.unterminated {
            // A complete record whose trailing newline never reached the
            // disk parses fine, but the next O_APPEND write would glue its
            // record onto it and a later scan would quarantine both.
            terminate_journal(&directory.join(&files[last].name)).await?;
            tracing::warn!(
                conversation_id,
                "terminated conversation journal missing its final newline"
            );
        }
        Ok(())
    }

    /// A repair can leave the journal ending below the cached manifest, which
    /// would make subscribers wait for sequences that no longer exist. Pull
    /// `last_sequence` back to the journal; a manifest that is merely behind
    /// is left to [`Self::append_locked`], which also replays the status.
    /// Callers hold the conversation lock.
    pub(super) async fn follow_repaired_journal_locked(
        &self,
        conversation_id: &str,
    ) -> Result<(), AppError> {
        let journal_sequence = self
            .read_last_event(conversation_id)
            .await?
            .0
            .map_or(0, |event| event.sequence);
        let mut manifest = self.get_unlocked(conversation_id).await?;
        if manifest.last_sequence > journal_sequence {
            manifest.last_sequence = journal_sequence;
            self.mark_manifest_dirty_locked(manifest);
        }
        Ok(())
    }

    /// The newest journal record plus whether the last non-empty journal
    /// file ends with a newline. `false` means an interrupted write left
    /// the final record unterminated, so the next append must close that
    /// record first — with an in-line separator when the torn file is the
    /// active one, or by terminating a sealed plaintext file in place. A
    /// journal ending in a sealed `.seg` decodes its last frames.
    pub(super) async fn read_last_event(
        &self,
        conversation_id: &str,
    ) -> Result<(Option<ConversationEvent>, bool), AppError> {
        let directory = self.directory(conversation_id)?;
        let files = self.files_locked(conversation_id, &directory).await?;
        self.read_last_event_in(conversation_id, &directory, &files)
            .await
    }

    /// [`Self::read_last_event`] for a file listing the caller just took
    /// under the conversation lock.
    pub(super) async fn read_last_event_in(
        &self,
        conversation_id: &str,
        directory: &Path,
        files: &[JournalFile],
    ) -> Result<(Option<ConversationEvent>, bool), AppError> {
        let Some(last) = files.iter().rev().find(|file| file.bytes > 0) else {
            return Ok((None, true));
        };
        // Every writer that fills the tail cache leaves its file
        // newline-terminated (appends, recovery, the cold scan).
        let cached = self.tails.with(conversation_id, |tail| {
            (tail.name == last.name && tail.bytes == last.bytes && tail.modified == last.modified)
                .then(|| Arc::clone(&tail.event))
        });
        if let Some(event) = cached.flatten() {
            return Ok((Some(ConversationEvent::clone(&event)), true));
        }
        if last.is_sealed_segment() {
            let number = last.number().unwrap_or_default();
            let path = directory.to_owned();
            let cache = self.frames.clone();
            let id = conversation_id.to_owned();
            let event = tokio::task::spawn_blocking(move || {
                let loaded = segment::load_index(&path, number)?;
                let mut reader = SegmentReader::open(&path, &loaded.segment, &cache, &id)?;
                reader.event(loaded.segment.last).map(|(event, _)| event)
            })
            .await
            .map_err(blocking_error)?
            .map_err(|error| segment_error(conversation_id, number, error))?;
            self.tails.insert(
                conversation_id,
                JournalTail {
                    name: last.name.clone(),
                    bytes: last.bytes,
                    modified: last.modified,
                    event: Arc::new(event.clone()),
                },
            );
            return Ok((Some(event), true));
        }
        const INITIAL_TAIL_WINDOW: u64 = 64 * 1024;
        let path = directory.join(&last.name);
        // Allow +2 bytes over MAX_RECORD_LINE_BYTES so a final record filling
        // MAX_RECORD_LINE_BYTES still fits together with its preceding '\n'
        // delimiter and optional trailing '\n'.
        let max_window = (MAX_RECORD_LINE_BYTES as u64 + 2).min(last.bytes);
        let mut window = INITIAL_TAIL_WINDOW.min(max_window);
        let mut file = tokio::fs::File::open(&path).await?;
        let mut raw = Vec::new();
        let (line_range, terminated) = loop {
            file.seek(std::io::SeekFrom::End(-(window as i64))).await?;
            raw.clear();
            file.read_to_end(&mut raw).await?;
            let terminated = raw.last().is_none_or(|byte| *byte == b'\n');
            let search_start = if window < last.bytes {
                match raw.iter().position(|byte| *byte == b'\n') {
                    Some(first_newline) => first_newline + 1,
                    None => {
                        if window < max_window {
                            window = window.saturating_mul(4).min(max_window);
                            continue;
                        }
                        return Err(AppError::InvalidRequest(
                            "conversation journal event exceeds the payload limit".to_owned(),
                        ));
                    }
                }
            } else {
                0
            };
            let line_range = raw[search_start..]
                .split(|byte| *byte == b'\n')
                .rev()
                .find(|line| !trim_ascii(line).is_empty())
                .map(|line| {
                    let trimmed = trim_ascii(line);
                    let start = trimmed.as_ptr() as usize - raw.as_ptr() as usize;
                    (start, start + trimmed.len())
                });
            if line_range.is_none() {
                if window < max_window {
                    window = window.saturating_mul(4).min(max_window);
                    continue;
                }
                if window < last.bytes {
                    // We did not scan the full file and discarding the partial
                    // leading line left no non-empty record: fall back via Err
                    // instead of treating a non-empty journal as empty.
                    return Err(AppError::InvalidRequest(
                        "conversation journal event exceeds the payload limit".to_owned(),
                    ));
                }
            }
            break (line_range, terminated);
        };
        let Some((start, end)) = line_range else {
            return Ok((None, terminated));
        };
        if end - start > MAX_RECORD_LINE_BYTES {
            return Err(AppError::InvalidRequest(
                "conversation journal event exceeds the payload limit".to_owned(),
            ));
        }
        let line = &raw[start..end];
        let event = decode_journal_record(line, conversation_id).map_err(|error| {
            AppError::InvalidRequest(format!(
                "conversation {conversation_id} journal tail is invalid: {error}"
            ))
        })?;
        if event.schema_version != CONVERSATION_SCHEMA_VERSION
            || event.conversation_id != conversation_id
        {
            return Err(AppError::InvalidRequest(format!(
                "conversation {conversation_id} journal tail does not match its manifest"
            )));
        }
        Ok((Some(event), terminated))
    }

    /// Convert the oldest sealed plaintext files of a conversation (one
    /// file, or several consecutive ones up to [`journal_segment_bytes`]
    /// when migrating 8 MiB v2 files) into one compressed segment named
    /// after the first (or a fresh unused segment number when a same-numbered
    /// `.seg`/`.idx` already exists on disk). The build runs without the
    /// conversation lock — the sources are immutable once sealed — and is
    /// committed under it only if they are unchanged. Returns `false` when
    /// nothing was waiting.
    pub(in crate::conversation) async fn seal_next(
        &self,
        conversation_id: &str,
    ) -> Result<bool, AppError> {
        let directory = self.directory(conversation_id)?;
        let (group, expected_first, number) = {
            let _guard = self.lock(conversation_id).await;
            if !tokio::fs::try_exists(directory.join(MANIFEST_FILE)).await? {
                return Ok(false);
            }
            let files = self.files_locked(conversation_id, &directory).await?;
            let Some(start) = files
                .iter()
                .position(|file| !file.is_sealed_segment() && file.name != EVENTS_FILE)
            else {
                return Ok(false);
            };
            let mut group = vec![files[start].clone()];
            let mut bytes = files[start].bytes;
            for file in &files[start + 1..] {
                if file.is_sealed_segment()
                    || file.name == EVENTS_FILE
                    || bytes + file.bytes > journal_segment_bytes()
                {
                    break;
                }
                bytes += file.bytes;
                group.push(file.clone());
            }
            self.replay_journal(conversation_id).await?;
            let first = self
                .index_get(conversation_id, |index| {
                    index.parts.iter().find_map(|part| match part {
                        IndexPart::Plain { file, first, .. } if index.files[*file] == group[0] => {
                            Some(*first)
                        }
                        _ => None,
                    })
                })
                .flatten();
            match first {
                Some(first) => {
                    let number = allocate_seal_target_number(
                        &directory,
                        &files,
                        start,
                        &group,
                        conversation_id,
                    )
                    .await?;
                    (group, first, number)
                }
                // An empty sealed file holds nothing to convert.
                None => {
                    self.file_lists.remove(conversation_id);
                    for file in &group {
                        if file.bytes == 0 {
                            remove_if_exists(&directory.join(&file.name)).await?;
                        }
                    }
                    if group.iter().any(|file| file.bytes > 0) {
                        return Err(AppError::InvalidRequest(format!(
                            "conversation {conversation_id} sealed journal file is not indexed"
                        )));
                    }
                    sync_directory(&directory).await?;
                    return Ok(true);
                }
            }
        };
        let sources: Vec<String> = group.iter().map(|file| file.name.clone()).collect();
        self.sealing.insert(conversation_id.to_owned(), ());
        let path = directory.clone();
        let id = conversation_id.to_owned();
        let policy = self.seal_policy(conversation_id).await;
        let built = tokio::task::spawn_blocking(move || {
            segment::build_from_plain(&path, &id, number, &sources, expected_first, &policy)
        })
        .await;
        let prepared = match built {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(error)) => {
                self.sealing.remove(conversation_id);
                if let SegmentError::Invalid(reason) = &error {
                    // Damage in a sealed plaintext file: repair it through
                    // the validating scan so the next attempt can convert.
                    tracing::warn!(
                        conversation_id,
                        reason,
                        "sealed journal file failed to convert; validating the journal"
                    );
                    let _guard = self.lock(conversation_id).await;
                    self.validate_journal_locked(conversation_id).await?;
                }
                return Err(segment_error(conversation_id, number, error));
            }
            Err(error) => {
                self.sealing.remove(conversation_id);
                return Err(blocking_error(error));
            }
        };
        let committed = self
            .commit_segment(conversation_id, &directory, &group, &prepared)
            .await;
        self.sealing.remove(conversation_id);
        if !matches!(committed, Ok(true)) {
            prepared.discard();
        }
        if committed.is_ok() && self.commit_stop().is_some() {
            // A simulated crash ends the caller like a killed process.
            return Err(AppError::Conflict(
                "simulated crash during segment commit".to_owned(),
            ));
        }
        committed.map(|_| true)
    }

    /// The keys a segment build of `conversation_id` may use: every DEK
    /// still in memory (their records are repacked into sealed frames).
    /// Plaintext records (legacy history, keyless test stores) stay
    /// plaintext.
    pub(super) async fn seal_policy(&self, conversation_id: &str) -> SealPolicy {
        let Some(keys) = &self.history else {
            return SealPolicy::default();
        };
        SealPolicy {
            keys: keys.deks().keys_snapshot(conversation_id).await,
        }
    }
}

/// Choose the output segment number for sealing `group` starting at `start`
/// in `files`. Normally reuses `group[0]`'s number; when a `.seg` or `.idx`
/// with that number already exists on disk (same-number collision with newer
/// events), allocates an unused number that preserves sequence ordering
/// instead of overwriting the existing segment.
async fn allocate_seal_target_number(
    directory: &Path,
    files: &[JournalFile],
    start: usize,
    group: &[JournalFile],
    conversation_id: &str,
) -> Result<u64, AppError> {
    let preferred = group[0].number().unwrap_or_default();
    let seg_exists =
        tokio::fs::try_exists(directory.join(segment::segment_name(preferred))).await?;
    let idx_exists = tokio::fs::try_exists(directory.join(segment::index_name(preferred))).await?;
    if !seg_exists && !idx_exists {
        return Ok(preferred);
    }
    let prev_numbered = files[..start].iter().rev().find_map(JournalFile::number);
    // Bound the target number by the first numbered file (`.seg` OR `.jsonl`)
    // following `group` so sealing a colliding shard never jumps past a later
    // unsealed plaintext shard and scrambles physical file order.
    let next_numbered = files[start + group.len()..]
        .iter()
        .find_map(JournalFile::number);
    let dir = directory.to_owned();
    let (used_numbers, max_number) = tokio::task::spawn_blocking(move || {
        let mut used = HashSet::new();
        let mut max_num = 0u64;
        let mut segs = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(number) = segment::numbered(&name, ".seg") {
                used.insert(number);
                max_num = max_num.max(number);
                segs.push(number);
            } else if let Some(number) = segment::numbered(&name, ".idx") {
                used.insert(number);
                max_num = max_num.max(number);
            } else if let Some(number) = segment::numbered(&name, ".jsonl") {
                used.insert(number);
                max_num = max_num.max(number);
            }
        }
        for number in segs {
            if let Some(source_max) = segment::index_max_source_number(&dir, number) {
                max_num = max_num.max(source_max);
            }
        }
        Ok::<_, std::io::Error>((used, max_num))
    })
    .await
    .map_err(blocking_error)??;
    if let Some(hi) = next_numbered {
        let lo = prev_numbered.unwrap_or(0);
        if let Some(candidate) = (lo + 1..hi).find(|number| !used_numbers.contains(number)) {
            return Ok(candidate);
        }
        return Err(AppError::Conflict(format!(
            "conversation {conversation_id} has no free order-preserving segment number before file {hi:06}"
        )));
    }
    Ok(max_number + 1)
}
