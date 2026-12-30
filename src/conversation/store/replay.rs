use super::*;

/// Rebuildable replay index of one conversation: a part per journal file.
/// Sealed segments contribute their range and frame table (from `.idx`);
/// plaintext files — the active file (at most one segment size) and sealed
/// files awaiting conversion or migration — keep per-record offsets.
#[derive(Clone)]
pub(super) struct JournalIndex {
    /// Fingerprint of the ordered journal files the parts were built from.
    /// Any append, rotation, conversion, truncation or rewrite changes it,
    /// which is how the cache detects a stale index.
    pub(super) files: Vec<JournalFile>,
    /// Contiguous sequence ranges starting at 1, in journal order.
    pub(super) parts: Vec<IndexPart>,
    /// `false` when built by the cold scan, which parsed only the boundary
    /// records of each plaintext file. Pages still validate every record
    /// they return; one that fails triggers the full validating scan (see
    /// [`ConversationStore::read_indexed_page`]).
    pub(super) fully_validated: bool,
}

#[derive(Clone)]
pub(super) enum IndexPart {
    Sealed(Arc<SealedSegment>),
    /// `file` indexes [`JournalIndex::files`]; `offsets` are the
    /// `(start, end)` bytes of each record (`end` excludes the newline),
    /// the first holding sequence `first`.
    Plain {
        file: usize,
        first: u64,
        offsets: Vec<(u64, u64)>,
    },
}

impl IndexPart {
    pub(super) fn first(&self) -> u64 {
        match self {
            Self::Sealed(segment) => segment.first,
            Self::Plain { first, .. } => *first,
        }
    }

    pub(super) fn count(&self) -> u64 {
        match self {
            Self::Sealed(segment) => segment.count(),
            Self::Plain { offsets, .. } => offsets.len() as u64,
        }
    }
}

impl JournalIndex {
    pub(super) fn total(&self) -> usize {
        self.parts.iter().map(IndexPart::count).sum::<u64>() as usize
    }

    /// Slices of the parts covering records `from..to` (0-based positions,
    /// i.e. sequences `from + 1..=to`), in journal order.
    pub(super) fn slices(&self, from: usize, to: usize) -> Vec<PartSlice> {
        let (from, to) = (from as u64 + 1, to as u64);
        let mut slices = Vec::new();
        for part in &self.parts {
            let lo = part.first().max(from);
            let hi = (part.first() + part.count()).saturating_sub(1).min(to);
            if part.count() == 0 || lo > hi {
                continue;
            }
            slices.push(match part {
                IndexPart::Sealed(segment) => PartSlice::Sealed {
                    segment: segment.clone(),
                    first: lo,
                    last: hi,
                },
                IndexPart::Plain {
                    file,
                    first,
                    offsets,
                } => PartSlice::Plain {
                    name: self.files[*file].name.clone(),
                    first: lo,
                    offsets: offsets[(lo - first) as usize..=(hi - first) as usize].to_vec(),
                },
            });
        }
        slices
    }

    /// Record a durable append to the active file at `file`.
    pub(super) fn push_active(&mut self, file: usize, sequence: u64, start: u64, end: u64) {
        if let Some(IndexPart::Plain {
            file: last_file,
            offsets,
            ..
        }) = self.parts.last_mut()
        {
            if *last_file == file {
                offsets.push((start, end));
                return;
            }
        }
        self.parts.push(IndexPart::Plain {
            file,
            first: sequence,
            offsets: vec![(start, end)],
        });
    }
}

/// The part of a replay window inside one journal file.
pub(super) enum PartSlice {
    Sealed {
        segment: Arc<SealedSegment>,
        first: u64,
        last: u64,
    },
    Plain {
        name: String,
        first: u64,
        offsets: Vec<(u64, u64)>,
    },
}

/// Which ciphertext encrypted records carry in a replay (§5.3): the
/// summary or the full payload. Plaintext payloads are always full.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReplayDetail {
    #[default]
    Full,
    Summary,
}

/// One page read through the replay index.
pub(super) struct IndexedPage {
    /// Window actually read (0-based positions) and the journal length.
    pub(super) from: usize,
    pub(super) to: usize,
    pub(super) total: usize,
    pub(super) events: Vec<ConversationEvent>,
    pub(super) frames: serde_json::Map<String, Value>,
}

/// Which records of a sealed segment a page reads.
pub(super) struct SealedSlice {
    pub(super) segment: Arc<SealedSegment>,
    pub(super) first: u64,
    pub(super) last: u64,
    pub(super) backward: bool,
    pub(super) detail: ReplayDetail,
}

/// Directory inside a fork holding the sealed frames its copied records
/// refer to (`<frame id>.json`, the wire form `{kid, stream, counter, c,
/// ct}`).
pub(super) const COPIED_FRAMES_DIR: &str = "frames";

/// Frame ids are `<segment id hex>-<offset hex>`; anything else is not
/// looked up on disk.
pub(super) fn valid_frame_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

/// Per-page loader for a fork's copied sealed frames (`frames/<id>.json`).
/// Tracks whether the conversation even has a `frames/` directory so regular
/// conversations stay on the fast path, and caches missing ids per page so
/// repeated references do not re-stat disk.
pub(super) struct CopiedFrameLoader {
    pub(super) frames_dir: PathBuf,
    pub(super) enabled: bool,
    pub(super) detail: ReplayDetail,
    pub(super) missing: HashSet<String>,
}

impl CopiedFrameLoader {
    pub(super) fn new(directory: &Path, enabled: bool, detail: ReplayDetail) -> Self {
        Self {
            frames_dir: directory.join(COPIED_FRAMES_DIR),
            enabled,
            detail,
            missing: HashSet::new(),
        }
    }

    /// Resolves the copied frame an event's `$enc.fr` refers to, if any, when
    /// it is not already present in `frames`. Returns `(id, wire_value, bytes)`
    /// so callers can charge its byte size to the page budget before admitting
    /// the event.
    pub(super) fn resolve(
        &mut self,
        event: &ConversationEvent,
        frames: &serde_json::Map<String, Value>,
    ) -> Result<Option<(String, Value, u64)>, AppError> {
        if !self.enabled {
            return Ok(None);
        }
        let Some(reference) = encrypted_content(&event.payload)
            .and_then(|encrypted| encrypted.get("fr"))
            .and_then(Value::as_object)
        else {
            return Ok(None);
        };
        let keys = match self.detail {
            ReplayDetail::Summary => ["s", "f"],
            ReplayDetail::Full => ["f", "s"],
        };
        for id in keys.iter().filter_map(|key| reference.get(*key)?.as_str()) {
            if frames.contains_key(id) {
                return Ok(None);
            }
            if self.missing.contains(id) {
                continue;
            }
            if !valid_frame_id(id) {
                self.missing.insert(id.to_owned());
                continue;
            }
            let path = self.frames_dir.join(format!("{id}.json"));
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let wire: Value = serde_json::from_slice(&bytes)?;
                    return Ok(Some((id.to_owned(), wire, bytes.len() as u64)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.missing.insert(id.to_owned());
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(None)
    }
}

/// Why a page read failed, so the caller can repair the right file.
pub(super) enum PageError {
    Plain(AppError),
    Sealed(u64, AppError),
}

/// Byte budget of one replay page: every record is admitted until the
/// total would exceed the limit, but the first always is.
pub(in crate::conversation) struct PageBudget {
    pub(super) used: u64,
    pub(super) limit: u64,
    pub(super) admitted: bool,
}

impl PageBudget {
    pub(in crate::conversation) fn new(limit: u64) -> Self {
        Self {
            used: 0,
            limit,
            admitted: false,
        }
    }

    pub(in crate::conversation) fn admit(&mut self, bytes: u64) -> bool {
        let used = self.used.saturating_add(bytes);
        if self.admitted && used > self.limit {
            return false;
        }
        self.used = used;
        self.admitted = true;
        true
    }
}

/// Which end of a replay window the byte budget keeps.
#[derive(Clone, Copy)]
pub(super) enum PageAnchor {
    /// Forward replay: keep the oldest records, drop newer ones.
    Start,
    /// Reverse replay: keep the newest records, drop older ones.
    End,
}

pub(super) fn line_ranges(raw: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    for (index, byte) in raw.iter().enumerate() {
        if *byte == b'\n' {
            ranges.push((start, index));
            start = index + 1;
        }
    }
    if start < raw.len() {
        ranges.push((start, raw.len()));
    }
    ranges
}

pub(super) fn trim_ascii(mut value: &[u8]) -> &[u8] {
    while value.first().is_some_and(u8::is_ascii_whitespace) {
        value = &value[1..];
    }
    while value.last().is_some_and(u8::is_ascii_whitespace) {
        value = &value[..value.len() - 1];
    }
    value
}

/// Reads the contiguous plaintext records at `offsets` (the first holding
/// sequence `first`) with one read and decodes and validates them.
pub(super) fn read_plain_records(
    path: &Path,
    offsets: &[(u64, u64)],
    conversation_id: &str,
    first: u64,
) -> Result<Vec<ConversationEvent>, AppError> {
    use std::io::{Read as _, Seek as _};
    let (Some(&(start, _)), Some(&(_, end))) = (offsets.first(), offsets.last()) else {
        return Ok(Vec::new());
    };
    let mut file = std::fs::File::open(path)?;
    file.seek(std::io::SeekFrom::Start(start))?;
    let mut page = vec![0u8; (end - start) as usize];
    file.read_exact(&mut page)?;
    let mut events = Vec::with_capacity(offsets.len());
    for (index, (start_offset, end_offset)) in offsets.iter().enumerate() {
        let line =
            trim_ascii(&page[(start_offset - start) as usize..(end_offset - start) as usize]);
        let event = decode_journal_record(line, conversation_id)?;
        validate_event(&event, conversation_id, first + index as u64)?;
        events.push(event);
    }
    Ok(events)
}

impl ConversationStore {
    /// Every event, paged through replay into one vector. Only tests use
    /// it; hot paths ask [`Self::digest`] and fork streams
    /// ([`Self::create_from_journal`]).
    #[cfg(test)]
    pub async fn complete_history(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<ConversationEvent>, AppError> {
        {
            let _guard = self.lock_and_flush_pending_delta(conversation_id).await;
            if self.is_ephemeral(conversation_id) {
                return self.ephemeral_events(conversation_id);
            }
            let directory = self.directory(conversation_id)?;
            if self
                .files_locked(conversation_id, &directory)
                .await?
                .is_empty()
            {
                return Ok(Vec::new());
            }
        }
        let mut events = Vec::new();
        let mut after = 0;
        loop {
            let page = self
                .replay(conversation_id, after, MAX_REPLAY_LIMIT)
                .await?;
            after = page.next_sequence;
            events.extend(page.events);
            if !page.has_more {
                return Ok(events);
            }
        }
    }

    /// Point read of the event with `sequence` through the replay index;
    /// `None` when the journal holds no such event. Callers pair it with
    /// [`Self::digest`], which names the sequence, to reach payload content
    /// without loading the history around it.
    pub async fn event_at(
        &self,
        conversation_id: &str,
        sequence: u64,
    ) -> Result<Option<ConversationEvent>, AppError> {
        let Some(after) = sequence.checked_sub(1) else {
            return Ok(None);
        };
        let page = self.replay(conversation_id, after, 1).await?;
        Ok(page
            .events
            .into_iter()
            .next()
            .filter(|event| event.sequence == sequence))
    }

    /// Turn outline page: every user `message.created` sequence (from the
    /// digest, or one paged scan when segments sealed by an older version
    /// cannot list theirs) and, newest first under the replay page byte
    /// budget, at most `limit` of those events with `after_sequence <
    /// sequence <= before_sequence` in `detail`. Point reads only: the
    /// history between prompts is never loaded.
    pub async fn user_messages(
        &self,
        conversation_id: &str,
        after_sequence: u64,
        before_sequence: Option<u64>,
        limit: usize,
        detail: ReplayDetail,
    ) -> Result<UserMessagePage, AppError> {
        let _guard = self.lock_and_flush_pending_delta(conversation_id).await;
        let limit = limit.clamp(1, MAX_USER_MESSAGE_PAGE);
        let ephemeral = self.is_ephemeral(conversation_id);
        let (sequences, events, frames, first_read, floor) = if ephemeral {
            let known = self
                .ensure_digest_locked(conversation_id, |digest| {
                    digest
                        .user_messages()
                        .map(|sequences| Arc::new(sequences.to_vec()))
                })
                .await?;
            let sequences = match known {
                Some(sequences) => sequences,
                None => self.scan_user_messages_locked(conversation_id).await?,
            };
            let end = sequences
                .partition_point(|sequence| *sequence <= before_sequence.unwrap_or(u64::MAX));
            let floor = sequences
                .partition_point(|sequence| *sequence <= after_sequence)
                .min(end);
            let start = end.saturating_sub(limit).max(floor);
            let mut budget = PageBudget::new(MAX_REPLAY_PAGE_BYTES);
            let mut events = Vec::new();
            let mut first_read = end;
            for index in (start..end).rev() {
                let sequence = sequences[index];
                let read = self
                    .ephemeral_replay(conversation_id, sequence - 1, 1)?
                    .events;
                let Some(event) = read.into_iter().find(|event| {
                    event.sequence == sequence
                        && crate::conversation::digest::is_user_message(event)
                }) else {
                    first_read = index;
                    continue;
                };
                let bytes = serde_json::to_vec(&event).map_or(0, |bytes| bytes.len() as u64);
                if !budget.admit(bytes) {
                    break;
                }
                events.push(event);
                first_read = index;
            }
            events.reverse();
            (sequences, events, serde_json::Map::new(), first_read, floor)
        } else {
            let mut sealed_attempts: HashMap<u64, u8> = HashMap::new();
            let mut plain_attempts: u8 = 0;
            loop {
                let known = self
                    .ensure_digest_locked(conversation_id, |digest| {
                        digest
                            .user_messages()
                            .map(|sequences| Arc::new(sequences.to_vec()))
                    })
                    .await?;
                let sequences = match known {
                    Some(sequences) => sequences,
                    None => self.scan_user_messages_locked(conversation_id).await?,
                };
                let end = sequences
                    .partition_point(|sequence| *sequence <= before_sequence.unwrap_or(u64::MAX));
                let floor = sequences
                    .partition_point(|sequence| *sequence <= after_sequence)
                    .min(end);
                let start = end.saturating_sub(limit).max(floor);
                if start == end {
                    break (sequences, Vec::new(), serde_json::Map::new(), end, floor);
                }
                let (directory, index) = self.replay_journal_with_index(conversation_id).await?;
                let (events, frames, rel_first_read, healed) = self
                    .read_user_messages_batch(
                        conversation_id,
                        &directory,
                        index,
                        &sequences[start..end],
                        detail,
                        &mut sealed_attempts,
                        &mut plain_attempts,
                    )
                    .await?;
                if healed {
                    // Salvage or full plain validation rewrote journal files
                    // and invalidated the digest; rebuild `sequences` and
                    // recompute `start`/`end`/`floor` so the returned page
                    // reflects only surviving user messages.
                    continue;
                }
                break (sequences, events, frames, start + rel_first_read, floor);
            }
        };
        let has_more = first_read > floor;
        Ok(UserMessagePage {
            before_sequence: if has_more {
                sequences[first_read] - 1
            } else {
                0
            },
            sequences,
            events,
            frames,
            has_more,
        })
    }

    /// Batched sparse reader for [`Self::user_messages`]: reads `target_sequences`
    /// newest-first in a single blocking pass per attempt under the ~8 MiB
    /// (`MAX_REPLAY_PAGE_BYTES`) byte-budget estimate matching
    /// [`Self::read_plain_slice`] / [`Self::read_sealed_slice`] (on-disk v3 line
    /// bytes plus estimated base64 sealed-frame or copied-frame bytes). Holds an
    /// owned `Arc<JournalIndex>` so concurrent evictions from the global
    /// 64-entry index cache can never turn targets into `OutOfBounds`, and gives
    /// each distinct corrupt segment up to 3 salvage attempts (plus up to 3
    /// plain validations) so a page spanning multiple corrupt segments heals
    /// all of them while terminating cleanly on persistent corruption.
    /// The trailing `bool` reports whether any salvage or plain re-validation
    /// occurred so the caller refreshes its digest and `sequences`.
    #[allow(clippy::too_many_arguments)]
    async fn read_user_messages_batch(
        &self,
        conversation_id: &str,
        directory: &Path,
        mut index: Arc<JournalIndex>,
        target_sequences: &[u64],
        detail: ReplayDetail,
        sealed_attempts: &mut HashMap<u64, u8>,
        plain_attempts: &mut u8,
    ) -> Result<
        (
            Vec<ConversationEvent>,
            serde_json::Map<String, Value>,
            usize,
            bool,
        ),
        AppError,
    > {
        if target_sequences.is_empty() {
            return Ok((Vec::new(), serde_json::Map::new(), 0, false));
        }
        let mut healed = false;
        loop {
            let error = match self
                .read_user_messages_attempt(
                    conversation_id,
                    directory,
                    &index,
                    target_sequences,
                    detail,
                )
                .await
            {
                Ok((events, frames, first_read)) => {
                    return Ok((events, frames, first_read, healed));
                }
                Err(error) => error,
            };
            match error {
                PageError::Sealed(number, error) => {
                    let attempts = sealed_attempts.entry(number).or_insert(0);
                    *attempts += 1;
                    if *attempts <= 3 {
                        tracing::warn!(
                            conversation_id,
                            number,
                            error = %error,
                            "unreadable sealed journal segment; salvaging it"
                        );
                        self.salvage_segment_locked(conversation_id, directory, number)
                            .await?;
                        healed = true;
                        (_, index) = self.replay_journal_with_index(conversation_id).await?;
                    } else {
                        return Err(error);
                    }
                }
                PageError::Plain(error) => {
                    *plain_attempts += 1;
                    if *plain_attempts <= 3 && !index.fully_validated {
                        tracing::warn!(
                            conversation_id,
                            error = %error,
                            "unreadable record behind the fast journal index; running full validation"
                        );
                        index = self.validate_journal_locked(conversation_id).await?;
                        healed = true;
                    } else {
                        return Err(error);
                    }
                }
            }
        }
    }

    async fn read_user_messages_attempt(
        &self,
        conversation_id: &str,
        directory: &Path,
        index: &JournalIndex,
        target_sequences: &[u64],
        detail: ReplayDetail,
    ) -> Result<
        (
            Vec<ConversationEvent>,
            serde_json::Map<String, Value>,
            usize,
        ),
        PageError,
    > {
        enum UserMessageLocation {
            OutOfBounds,
            Sealed { segment: Arc<SealedSegment> },
            Plain { name: String, offset: (u64, u64) },
        }

        // Resolve every target sequence against the owned index BEFORE any
        // `.await` so global index cache evictions cannot drop locations.
        let targets: Vec<(u64, UserMessageLocation)> = target_sequences
            .iter()
            .copied()
            .map(|sequence| {
                let part_pos = index
                    .parts
                    .partition_point(|part| part.first() + part.count() <= sequence);
                let location = match index.parts.get(part_pos) {
                    Some(IndexPart::Sealed(segment))
                        if segment.count() > 0 && sequence >= segment.first =>
                    {
                        UserMessageLocation::Sealed {
                            segment: Arc::clone(segment),
                        }
                    }
                    Some(IndexPart::Plain {
                        file,
                        first,
                        offsets,
                    }) if !offsets.is_empty() && sequence >= *first => UserMessageLocation::Plain {
                        name: index.files[*file].name.clone(),
                        offset: offsets[(sequence - *first) as usize],
                    },
                    _ => UserMessageLocation::OutOfBounds,
                };
                (sequence, location)
            })
            .collect();
        let has_copied_frames = tokio::fs::metadata(directory.join(COPIED_FRAMES_DIR))
            .await
            .is_ok_and(|metadata| metadata.is_dir());

        let directory = directory.to_owned();
        let cache = self.frames.clone();
        let id = conversation_id.to_owned();
        tokio::task::spawn_blocking(move || {
            use std::io::{Read as _, Seek as _};

            let mut budget = PageBudget::new(MAX_REPLAY_PAGE_BYTES);
            let mut events = Vec::new();
            let mut frames = serde_json::Map::new();
            let mut copied_frames = CopiedFrameLoader::new(&directory, has_copied_frames, detail);
            let mut sealed_readers: HashMap<u64, SegmentReader<'_>> = HashMap::new();
            let mut plain_files: HashMap<&str, std::fs::File> = HashMap::new();
            let mut plain_buffer = Vec::new();
            let mut first_read = targets.len();

            for (rel_index, (sequence, location)) in targets.iter().enumerate().rev() {
                match location {
                    UserMessageLocation::OutOfBounds => {
                        first_read = rel_index;
                    }
                    UserMessageLocation::Plain {
                        name,
                        offset: (start, end),
                    } => {
                        let file = match plain_files.entry(name.as_str()) {
                            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                let opened = std::fs::File::open(directory.join(name))
                                    .map_err(|error| PageError::Plain(error.into()))?;
                                entry.insert(opened)
                            }
                        };
                        let record_bytes = end.saturating_sub(*start);
                        plain_buffer.resize(record_bytes as usize, 0);
                        file.seek(std::io::SeekFrom::Start(*start))
                            .map_err(|error| PageError::Plain(error.into()))?;
                        file.read_exact(&mut plain_buffer)
                            .map_err(|error| PageError::Plain(error.into()))?;
                        let line = trim_ascii(&plain_buffer);
                        let event = decode_journal_record(line, &id)
                            .map_err(|error| PageError::Plain(error.into()))?;
                        validate_event(&event, &id, *sequence).map_err(PageError::Plain)?;
                        // A salvaged record may no longer be the prompt the digest named.
                        if !crate::conversation::digest::is_user_message(&event) {
                            first_read = rel_index;
                            continue;
                        }
                        let copied = copied_frames
                            .resolve(&event, &frames)
                            .map_err(PageError::Plain)?;
                        let frame_bytes = copied.as_ref().map_or(0, |(_, _, bytes)| *bytes);
                        if !budget.admit(record_bytes.saturating_add(frame_bytes)) {
                            break;
                        }
                        if let Some((frame_id, wire, _)) = copied {
                            frames.insert(frame_id, wire);
                        }
                        events.push(event);
                        first_read = rel_index;
                    }
                    UserMessageLocation::Sealed { segment } => {
                        let number = segment.number;
                        let reader = match sealed_readers.entry(number) {
                            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                let opened = SegmentReader::open(&directory, segment, &cache, &id)
                                    .map_err(|error| {
                                        PageError::Sealed(number, segment_error(&id, number, error))
                                    })?;
                                entry.insert(opened)
                            }
                        };
                        let record = reader
                            .record(*sequence, detail == ReplayDetail::Summary)
                            .map_err(|error| {
                                PageError::Sealed(number, segment_error(&id, number, error))
                            })?;
                        validate_event(&record.event, &id, *sequence)
                            .map_err(|error| PageError::Sealed(number, error))?;
                        // A salvaged record may no longer be the prompt the digest named.
                        if !crate::conversation::digest::is_user_message(&record.event) {
                            first_read = rel_index;
                            continue;
                        }
                        let new_frame = record
                            .frame
                            .as_ref()
                            .filter(|frame| !frames.contains_key(&frame.id));
                        let copied = if record.frame.is_none() {
                            copied_frames
                                .resolve(&record.event, &frames)
                                .map_err(PageError::Plain)?
                        } else {
                            None
                        };
                        let frame_bytes = new_frame
                            .map_or(0, |frame: &FrameRef| {
                                u64::from(frame.entry.len).div_ceil(3) * 4
                            })
                            .saturating_add(copied.as_ref().map_or(0, |(_, _, bytes)| *bytes));
                        if !budget.admit(record.bytes.saturating_add(frame_bytes)) {
                            break;
                        }
                        if let Some(frame) = new_frame {
                            let wire = reader.wire_frame(&frame.entry).map_err(|error| {
                                PageError::Sealed(number, segment_error(&id, number, error))
                            })?;
                            frames.insert(frame.id.clone(), wire);
                        }
                        if let Some((frame_id, wire, _)) = copied {
                            frames.insert(frame_id, wire);
                        }
                        events.push(record.event);
                        first_read = rel_index;
                    }
                }
            }
            events.reverse();
            Ok::<_, PageError>((events, frames, first_read))
        })
        .await
        .map_err(|error| PageError::Plain(blocking_error(error)))?
    }

    /// User-message sequences of a journal whose digest cannot list them,
    /// by paging through it once per journal file fingerprint. Callers hold
    /// the conversation lock.
    pub(super) async fn scan_user_messages_locked(
        &self,
        conversation_id: &str,
    ) -> Result<Arc<Vec<u64>>, AppError> {
        let (directory, mut index) = self.replay_journal_with_index(conversation_id).await?;
        let files = self.files_locked(conversation_id, &directory).await?;
        if let Some(sequences) = self
            .user_message_scans
            .with(conversation_id, |cached| {
                (cached.files == files).then(|| Arc::clone(&cached.sequences))
            })
            .flatten()
        {
            return Ok(sequences);
        }
        let mut sequences = Vec::new();
        let mut from = 0usize;
        loop {
            let page = self
                .read_indexed_page_with_index(
                    conversation_id,
                    &directory,
                    &mut index,
                    PageAnchor::Start,
                    ReplayDetail::Summary,
                    |total| {
                        (
                            from.min(total),
                            from.saturating_add(MAX_REPLAY_LIMIT).min(total),
                        )
                    },
                )
                .await?;
            sequences.extend(
                page.events
                    .iter()
                    .filter(|event| crate::conversation::digest::is_user_message(event))
                    .map(|event| event.sequence),
            );
            if page.events.is_empty() || page.to >= page.total {
                break;
            }
            from = page.to;
        }
        sequences.sort_unstable();
        sequences.dedup();
        let sequences = Arc::new(sequences);
        // A salvage during the scan rewrote files; the next call scans again.
        if self.files_locked(conversation_id, &directory).await? == files {
            self.user_message_scans.insert(
                conversation_id,
                CachedUserMessages {
                    files,
                    sequences: Arc::clone(&sequences),
                },
            );
        }
        Ok(sequences)
    }

    /// Forward replay of events after `after_sequence`, at most `limit`
    /// records and [`MAX_REPLAY_PAGE_BYTES`] of journal (never fewer than one
    /// record). `has_more` reports whether later events remain; clients
    /// continue from `next_sequence`.
    pub async fn replay(
        &self,
        conversation_id: &str,
        after_sequence: u64,
        limit: usize,
    ) -> Result<ConversationReplay, AppError> {
        self.replay_detail(conversation_id, after_sequence, limit, ReplayDetail::Full)
            .await
    }

    /// [`Self::replay`] with the ciphertext of encrypted records in
    /// `detail`: summary pages carry summary frames and `$enc` objects whose
    /// separate summary ciphertext exists. Plaintext payloads are always
    /// full; callers summarize them.
    pub async fn replay_detail(
        &self,
        conversation_id: &str,
        after_sequence: u64,
        limit: usize,
        detail: ReplayDetail,
    ) -> Result<ConversationReplay, AppError> {
        // Readers see every fragment emitted so far; flush inside a detached
        // task owning the conversation lock so aborting a WS replay never
        // drops a pending delta or releases the lock mid-I/O.
        let _guard = self.lock_and_flush_pending_delta(conversation_id).await;
        if self.is_ephemeral(conversation_id) {
            return self.ephemeral_replay(conversation_id, after_sequence, limit);
        }
        let limit = limit.clamp(1, MAX_REPLAY_LIMIT);
        let (directory, mut index) = self.replay_journal_with_index(conversation_id).await?;
        let page = self
            .read_indexed_page_with_index(
                conversation_id,
                &directory,
                &mut index,
                PageAnchor::Start,
                detail,
                |total| {
                    let from = usize::try_from(after_sequence)
                        .unwrap_or(usize::MAX)
                        .min(total);
                    (from, from.saturating_add(limit).min(total))
                },
            )
            .await?;
        let next_sequence = page
            .events
            .last()
            .map_or(after_sequence, |event| event.sequence);
        Ok(ConversationReplay {
            conversation_id: conversation_id.to_owned(),
            from_sequence: after_sequence,
            next_sequence,
            has_more: page.to < page.total,
            events: page.events,
            frames: page.frames,
        })
    }

    /// Reverse replay for lazy history loading: returns the newest events with
    /// `sequence <= before_sequence` in ascending order. `has_more` reports
    /// whether earlier events remain, so clients page back with
    /// `before_sequence = first_returned_sequence - 1` (`from_sequence`). The
    /// same byte budget as [`Self::replay`] applies, dropping the oldest
    /// records of the window first.
    #[cfg(test)]
    pub async fn replay_before(
        &self,
        conversation_id: &str,
        before_sequence: u64,
        limit: usize,
    ) -> Result<ConversationReplay, AppError> {
        self.replay_before_detail(conversation_id, before_sequence, limit, ReplayDetail::Full)
            .await
    }

    /// [`Self::replay_before`] in `detail`; see [`Self::replay_detail`].
    pub async fn replay_before_detail(
        &self,
        conversation_id: &str,
        before_sequence: u64,
        limit: usize,
        detail: ReplayDetail,
    ) -> Result<ConversationReplay, AppError> {
        // Readers see every fragment emitted so far; flush inside a detached
        // task owning the conversation lock so aborting a WS replay never
        // drops a pending delta or releases the lock mid-I/O.
        let _guard = self.lock_and_flush_pending_delta(conversation_id).await;
        if self.is_ephemeral(conversation_id) {
            return self.ephemeral_replay_before(conversation_id, before_sequence, limit);
        }
        let limit = limit.clamp(1, MAX_REPLAY_LIMIT);
        let (directory, mut index) = self.replay_journal_with_index(conversation_id).await?;
        let page = self
            .read_indexed_page_with_index(
                conversation_id,
                &directory,
                &mut index,
                PageAnchor::End,
                detail,
                |total| {
                    let to = usize::try_from(before_sequence)
                        .unwrap_or(usize::MAX)
                        .min(total);
                    (to.saturating_sub(limit), to)
                },
            )
            .await?;
        let next_sequence = page
            .events
            .last()
            .map_or(before_sequence, |event| event.sequence);
        Ok(ConversationReplay {
            conversation_id: conversation_id.to_owned(),
            from_sequence: page.from as u64,
            next_sequence,
            has_more: page.from > 0,
            events: page.events,
            frames: page.frames,
        })
    }

    /// Read the page `window(total)` selects from the held `index`, cut to
    /// [`MAX_REPLAY_PAGE_BYTES`] from its `anchor` end. Always reads from the
    /// held `Arc<JournalIndex>` without querying the global 64-entry LRU cache.
    /// A record that does not parse or validate is repaired where it lives: a
    /// plaintext file through the full validating scan (when the index was
    /// built fast), a sealed segment by segment salvage; `*index` is refreshed
    /// and the page is read again.
    pub(super) async fn read_indexed_page_with_index(
        &self,
        conversation_id: &str,
        directory: &Path,
        index: &mut Arc<JournalIndex>,
        anchor: PageAnchor,
        detail: ReplayDetail,
        window: impl Fn(usize) -> (usize, usize),
    ) -> Result<IndexedPage, AppError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let total = index.total();
            let (from, to) = window(total);
            let error = match self
                .read_window_with_index(
                    conversation_id,
                    directory,
                    index,
                    from.min(to),
                    to.min(total),
                    anchor,
                    detail,
                )
                .await
            {
                Ok(mut page) => {
                    page.total = total;
                    return Ok(page);
                }
                Err(error) => error,
            };
            match error {
                PageError::Sealed(number, error) if attempt < 3 => {
                    tracing::warn!(conversation_id, number, error = %error, "unreadable sealed journal segment; salvaging it");
                    self.salvage_segment_locked(conversation_id, directory, number)
                        .await?;
                    (_, *index) = self.replay_journal_with_index(conversation_id).await?;
                }
                PageError::Plain(error) if attempt < 3 && !index.fully_validated => {
                    tracing::warn!(conversation_id, error = %error, "unreadable record behind the fast journal index; running full validation");
                    *index = self.validate_journal_locked(conversation_id).await?;
                }
                PageError::Plain(error) | PageError::Sealed(_, error) => return Err(error),
            }
        }
    }

    /// Records `from..to` (0-based positions) under the page byte budget,
    /// kept from the `anchor` end, with the sealed frames they refer to, using
    /// the caller's held `index` directly without hitting the global LRU cache.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn read_window_with_index(
        &self,
        conversation_id: &str,
        directory: &Path,
        index: &JournalIndex,
        from: usize,
        to: usize,
        anchor: PageAnchor,
        detail: ReplayDetail,
    ) -> Result<IndexedPage, PageError> {
        let mut page = IndexedPage {
            from,
            to: from,
            total: 0,
            events: Vec::new(),
            frames: serde_json::Map::new(),
        };
        if from >= to {
            return Ok(page);
        }
        let mut slices = index.slices(from, to);
        let backward = matches!(anchor, PageAnchor::End);
        if backward {
            slices.reverse();
        }
        let has_copied_frames = tokio::fs::metadata(directory.join(COPIED_FRAMES_DIR))
            .await
            .is_ok_and(|metadata| metadata.is_dir());
        let mut copied_frames = CopiedFrameLoader::new(directory, has_copied_frames, detail);
        let mut budget = PageBudget::new(MAX_REPLAY_PAGE_BYTES);
        let mut chunks: Vec<Vec<ConversationEvent>> = Vec::new();
        let mut read = 0usize;
        for slice in slices {
            let (events, complete) = match slice {
                PartSlice::Plain {
                    name,
                    first,
                    offsets,
                } => self
                    .read_plain_slice(
                        conversation_id,
                        directory,
                        &name,
                        first,
                        &offsets,
                        backward,
                        &mut budget,
                        &mut page.frames,
                        &mut copied_frames,
                    )
                    .await
                    .map_err(PageError::Plain)?,
                PartSlice::Sealed {
                    segment,
                    first,
                    last,
                } => {
                    self.read_sealed_slice(
                        conversation_id,
                        directory,
                        SealedSlice {
                            segment,
                            first,
                            last,
                            backward,
                            detail,
                        },
                        &mut budget,
                        &mut page.frames,
                        &mut copied_frames,
                    )
                    .await?
                }
            };
            read += events.len();
            chunks.push(events);
            if !complete {
                break;
            }
        }
        if backward {
            chunks.reverse();
        }
        page.events = chunks.into_iter().flatten().collect();
        if backward {
            page.from = to - read;
            page.to = to;
        } else {
            page.to = from + read;
        }
        Ok(page)
    }

    /// Read the plaintext records `offsets` (the first holding `first`)
    /// that fit the budget, from the start or (`backward`) the end, as one
    /// contiguous span. Returns the records in order and whether all fit.
    /// When the conversation carries copied fork frames (`frames/`), each
    /// referenced frame is resolved and charged once per page under the same
    /// [`PageBudget`].
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn read_plain_slice(
        &self,
        conversation_id: &str,
        directory: &Path,
        name: &str,
        first: u64,
        offsets: &[(u64, u64)],
        backward: bool,
        budget: &mut PageBudget,
        frames: &mut serde_json::Map<String, Value>,
        copied_frames: &mut CopiedFrameLoader,
    ) -> Result<(Vec<ConversationEvent>, bool), AppError> {
        if !copied_frames.enabled {
            let size = |(start, end): &(u64, u64)| end.saturating_sub(*start);
            let (lo, hi) = if backward {
                let mut lo = offsets.len();
                while lo > 0 && budget.admit(size(&offsets[lo - 1])) {
                    lo -= 1;
                }
                (lo, offsets.len())
            } else {
                let mut hi = 0;
                while hi < offsets.len() && budget.admit(size(&offsets[hi])) {
                    hi += 1;
                }
                (0, hi)
            };
            let complete = lo == 0 && hi == offsets.len();
            if lo == hi {
                return Ok((Vec::new(), complete));
            }
            // Reading and decoding a page (up to the page budget) is blocking
            // work; the caller still holds the conversation lock.
            let path = directory.join(name);
            let offsets = offsets[lo..hi].to_vec();
            let id = conversation_id.to_owned();
            let events = tokio::task::spawn_blocking(move || {
                read_plain_records(&path, &offsets, &id, first + lo as u64)
            })
            .await
            .map_err(blocking_error)??;
            return Ok((events, complete));
        }

        if offsets.is_empty() {
            return Ok((Vec::new(), true));
        }
        let path = directory.join(name);
        let offsets = offsets.to_vec();
        let id = conversation_id.to_owned();
        let mut owned_budget = PageBudget::new(budget.limit);
        owned_budget.used = budget.used;
        owned_budget.admitted = budget.admitted;
        let mut owned_frames = std::mem::take(frames);
        let mut owned_loader = std::mem::replace(
            copied_frames,
            CopiedFrameLoader::new(directory, true, copied_frames.detail),
        );
        let (events, complete, owned_budget, owned_frames, owned_loader) =
            tokio::task::spawn_blocking(move || {
                use std::io::{Read as _, Seek as _};
                let mut file = std::fs::File::open(&path)?;
                let mut events = Vec::new();
                let mut complete = true;
                let mut buffer = Vec::new();
                let indices: Box<dyn Iterator<Item = usize>> = if backward {
                    Box::new((0..offsets.len()).rev())
                } else {
                    Box::new(0..offsets.len())
                };
                for index in indices {
                    let (start, end) = offsets[index];
                    let record_bytes = end.saturating_sub(start);
                    buffer.resize(record_bytes as usize, 0);
                    file.seek(std::io::SeekFrom::Start(start))?;
                    file.read_exact(&mut buffer)?;
                    let line = trim_ascii(&buffer);
                    let event = decode_journal_record(line, &id)?;
                    validate_event(&event, &id, first + index as u64)?;
                    let resolved = owned_loader.resolve(&event, &owned_frames)?;
                    let frame_bytes = resolved.as_ref().map_or(0, |(_, _, bytes)| *bytes);
                    if !owned_budget.admit(record_bytes.saturating_add(frame_bytes)) {
                        complete = false;
                        break;
                    }
                    if let Some((frame_id, wire, _)) = resolved {
                        owned_frames.insert(frame_id, wire);
                    }
                    events.push(event);
                }
                if backward {
                    events.reverse();
                }
                Ok::<_, AppError>((events, complete, owned_budget, owned_frames, owned_loader))
            })
            .await
            .map_err(blocking_error)??;
        *budget = owned_budget;
        *frames = owned_frames;
        *copied_frames = owned_loader;
        Ok((events, complete))
    }

    /// Sealed counterpart of [`Self::read_plain_slice`] for sequences
    /// `first..=last` of `segment`; sizes are known only once a record is
    /// decoded, so the budget is applied as records are read. A sealed
    /// frame (or a fork's copied frame referenced by a passthrough record)
    /// counts once per page, when its first record is admitted, and is added
    /// to `frames`.
    pub(super) async fn read_sealed_slice(
        &self,
        conversation_id: &str,
        directory: &Path,
        slice: SealedSlice,
        budget: &mut PageBudget,
        frames: &mut serde_json::Map<String, Value>,
        copied_frames: &mut CopiedFrameLoader,
    ) -> Result<(Vec<ConversationEvent>, bool), PageError> {
        let directory = directory.to_owned();
        let cache = self.frames.clone();
        let id = conversation_id.to_owned();
        let mut owned_budget = PageBudget::new(budget.limit);
        owned_budget.used = budget.used;
        owned_budget.admitted = budget.admitted;
        let mut owned_frames = std::mem::take(frames);
        let enabled = copied_frames.enabled;
        let detail = copied_frames.detail;
        let mut owned_loader = std::mem::replace(
            copied_frames,
            CopiedFrameLoader::new(&directory, enabled, detail),
        );
        let (events, complete, owned_budget, owned_frames, owned_loader) =
            tokio::task::spawn_blocking(move || {
                let SealedSlice {
                    segment,
                    first,
                    last,
                    backward,
                    detail,
                } = slice;
                let number = segment.number;
                let mut reader =
                    SegmentReader::open(&directory, &segment, &cache, &id).map_err(|error| {
                        PageError::Sealed(number, segment_error(&id, number, error))
                    })?;
                let mut events = Vec::new();
                let mut complete = true;
                let sequences: Box<dyn Iterator<Item = u64>> = if backward {
                    Box::new((first..=last).rev())
                } else {
                    Box::new(first..=last)
                };
                for sequence in sequences {
                    let record = reader
                        .record(sequence, detail == ReplayDetail::Summary)
                        .map_err(|error| {
                            PageError::Sealed(number, segment_error(&id, number, error))
                        })?;
                    let new_frame = record
                        .frame
                        .as_ref()
                        .filter(|frame| !owned_frames.contains_key(&frame.id));
                    let copied = if record.frame.is_none() {
                        owned_loader
                            .resolve(&record.event, &owned_frames)
                            .map_err(PageError::Plain)?
                    } else {
                        None
                    };
                    let frame_bytes = new_frame
                        .map_or(0, |frame: &FrameRef| {
                            u64::from(frame.entry.len).div_ceil(3) * 4
                        })
                        .saturating_add(copied.as_ref().map_or(0, |(_, _, bytes)| *bytes));
                    if !owned_budget.admit(record.bytes.saturating_add(frame_bytes)) {
                        complete = false;
                        break;
                    }
                    if let Some(frame) = new_frame {
                        let wire = reader.wire_frame(&frame.entry).map_err(|error| {
                            PageError::Sealed(number, segment_error(&id, number, error))
                        })?;
                        owned_frames.insert(frame.id.clone(), wire);
                    }
                    if let Some((frame_id, wire, _)) = copied {
                        owned_frames.insert(frame_id, wire);
                    }
                    validate_event(&record.event, &id, sequence)
                        .map_err(|error| PageError::Sealed(number, error))?;
                    events.push(record.event);
                }
                if backward {
                    events.reverse();
                }
                Ok::<_, PageError>((events, complete, owned_budget, owned_frames, owned_loader))
            })
            .await
            .map_err(|error| PageError::Plain(blocking_error(error)))??;
        *budget = owned_budget;
        *frames = owned_frames;
        *copied_frames = owned_loader;
        Ok((events, complete))
    }
}
