use super::*;

/// History encryption for a `last-request.json` `request` (a serialized
/// prompt): the text and the inline content items (`text`, `image`) are
/// replaced by `textMac` / `contentMac` — enough to recognize the same
/// request again and to check the text a retry supplies — and only file
/// references stay. Idempotent.
///
/// `textMac` covers the trimmed text: prompts are trimmed before they run
/// and `message.created` journals that form, so it is the text a client can
/// decrypt and send back with `conversation.retry`.
pub fn seal_request_snapshot(request: &mut Value, key: &FingerprintKey) {
    let Some(map) = request.as_object_mut() else {
        return;
    };
    if map.contains_key("textMac") {
        return;
    }
    let text = map
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    map.insert("textMac".to_owned(), Value::String(key.mac(&text)));
    map.insert("text".to_owned(), Value::String(String::new()));
    let items = match map.remove("content") {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    let (inline, kept): (Vec<Value>, Vec<Value>) = items.into_iter().partition(|item| {
        matches!(
            item.get("type").and_then(Value::as_str),
            Some("text" | "image")
        )
    });
    if !inline.is_empty() {
        let mac = key.mac(&Value::Array(inline).to_string());
        map.insert("contentMac".to_owned(), Value::String(mac));
    }
    map.insert("content".to_owned(), Value::Array(kept));
}

/// Writes v3 records into a new conversation's temporary directory,
/// rotating plaintext files at [`journal_segment_bytes`] like appends do.
pub(in crate::conversation) struct PlainJournalWriter {
    pub(super) directory: PathBuf,
    pub(super) writer: tokio::io::BufWriter<tokio::fs::File>,
    pub(super) bytes: u64,
    pub(super) sealed: u64,
}

impl PlainJournalWriter {
    pub(super) async fn create(directory: &Path) -> Result<Self, AppError> {
        let path = directory.join(EVENTS_FILE);
        let file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await?;
        set_owner_only(&path, false).await?;
        Ok(Self {
            directory: directory.to_owned(),
            writer: tokio::io::BufWriter::with_capacity(JOURNAL_SCAN_BUFFER_BYTES, file),
            bytes: 0,
            sealed: 0,
        })
    }

    pub(super) async fn write(&mut self, event: &ConversationEvent) -> Result<(), AppError> {
        if self.bytes >= journal_segment_bytes() {
            self.seal().await?;
        }
        let mut line = encode_record(event)?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.bytes += line.len() as u64;
        Ok(())
    }

    pub(super) async fn sync(&mut self) -> Result<(), AppError> {
        self.writer.flush().await?;
        self.writer.get_mut().sync_all().await?;
        Ok(())
    }

    pub(super) async fn seal(&mut self) -> Result<(), AppError> {
        self.sync().await?;
        self.sealed += 1;
        let active = self.directory.join(EVENTS_FILE);
        tokio::fs::rename(
            &active,
            self.directory
                .join(format!("events.{:06}.jsonl", self.sealed)),
        )
        .await?;
        let file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&active)
            .await?;
        set_owner_only(&active, false).await?;
        self.writer = tokio::io::BufWriter::with_capacity(JOURNAL_SCAN_BUFFER_BYTES, file);
        self.bytes = 0;
        Ok(())
    }

    /// Make everything durable; returns how many files were sealed.
    pub(super) async fn finish(mut self) -> Result<u64, AppError> {
        self.sync().await?;
        Ok(self.sealed)
    }
}

/// `tool.completed` output longer than this (UTF-8 bytes, summed over the
/// output strings) keeps only its head and tail; see [`cap_tool_output`].
pub(super) const TOOL_OUTPUT_CAP_BYTES: usize = 256 * 1024;
pub(super) const TOOL_OUTPUT_HEAD_BYTES: usize = 192 * 1024;
pub(super) const TOOL_OUTPUT_TAIL_BYTES: usize = 32 * 1024;
/// Output strings shorter than this (content-item types, MIME types, ids)
/// are kept whole and not counted.
pub(super) const TOOL_OUTPUT_MIN_LEAF_BYTES: usize = 256;
/// Payload keys whose subtree is tool output, across providers: Codex
/// `item.aggregatedOutput` / `item.result` / `item.contentItems` /
/// `item.output`, Claude Code, Pi and Antigravity `result` (Pi also
/// `partialResult`), MCP `content` / `structuredContent`, ACP `rawOutput`.
pub(super) const TOOL_OUTPUT_KEYS: &[&str] = &[
    "aggregatedOutput",
    "output",
    "formattedOutput",
    "stdout",
    "stderr",
    "result",
    "partialResult",
    "content",
    "contentItems",
    "structuredContent",
    "rawOutput",
];
/// Subtrees never searched for output: tool input (a file write's
/// `arguments.content`) and the block descriptor.
pub(super) const TOOL_INPUT_KEYS: &[&str] = &["arguments", "input", "rawInput", "block"];
/// Keys whose subtree is encoded media, never text output: Codex
/// `contentItems[].imageUrl`, Claude `source.data`, MCP `data` / `blob`.
/// Cutting inside them would corrupt the image or file, so the output cap
/// neither cuts nor counts them (only [`bound_event_payload`] applies).
pub(super) const TOOL_BINARY_KEYS: &[&str] = &["data", "imageUrl", "image_url", "blob"];
/// Content-item `type`s whose whole object is encoded media; see
/// [`TOOL_BINARY_KEYS`].
pub(super) const TOOL_BINARY_TYPES: &[&str] = &[
    "image",
    "inputImage",
    "input_image",
    "audio",
    "resource",
    "blob",
];

/// Cap the output of a `tool.completed` payload: when its output strings
/// (see [`TOOL_OUTPUT_KEYS`]) hold more than [`TOOL_OUTPUT_CAP_BYTES`],
/// read in document order as one text, only the first
/// [`TOOL_OUTPUT_HEAD_BYTES`] and the last [`TOOL_OUTPUT_TAIL_BYTES`] stay
/// (cut on character boundaries; strings wholly in between become empty)
/// with an elision line where the head ends, and the payload records the
/// original output size as `truncated: {"originalBytes": N}`
/// (`_truncated` when `truncated` is taken). Returns that size when the
/// payload changed; smaller outputs are left untouched. Runs before the
/// payload is sealed, so the summary, the full ciphertext and the live
/// push all carry the same capped output. Encoded media (`data:` URLs,
/// [`TOOL_BINARY_KEYS`], [`TOOL_BINARY_TYPES`] items) is kept whole and
/// left out of the count.
pub(super) fn cap_tool_output(event_type: &str, payload: &mut Value) -> Option<usize> {
    if event_type != "tool.completed" {
        return None;
    }
    let mut leaves = Vec::new();
    collect_output_leaves(payload, &mut String::new(), false, &mut leaves);
    let total: usize = leaves.iter().map(|(_, bytes)| bytes).sum();
    if total <= TOOL_OUTPUT_CAP_BYTES {
        return None;
    }
    let tail_start = total - TOOL_OUTPUT_TAIL_BYTES;
    let elided = tail_start - TOOL_OUTPUT_HEAD_BYTES;
    let mut marked = false;
    let mut offset = 0usize;
    for (pointer, bytes) in &leaves {
        let start = offset;
        offset += bytes;
        let Some(Value::String(text)) = payload.pointer_mut(pointer) else {
            continue;
        };
        // Leaf-local bounds of the kept head and tail.
        let head = TOOL_OUTPUT_HEAD_BYTES.saturating_sub(start).min(text.len());
        let tail = tail_start.saturating_sub(start).min(text.len());
        if head >= tail {
            continue;
        }
        let mut head = head;
        while !text.is_char_boundary(head) {
            head -= 1;
        }
        let mut tail = tail;
        while !text.is_char_boundary(tail) {
            tail += 1;
        }
        let mut kept = String::with_capacity(head + text.len() - tail + 64);
        kept.push_str(&text[..head]);
        if !marked {
            kept.push_str(&format!("\n…[{elided} bytes of tool output truncated]…\n"));
            marked = true;
        }
        kept.push_str(&text[tail..]);
        *text = kept;
    }
    if let Value::Object(map) = payload {
        if let Some(key) = ["truncated", "_truncated"]
            .into_iter()
            .find(|key| !map.contains_key(*key))
        {
            map.insert(
                key.to_owned(),
                serde_json::json!({ "originalBytes": total }),
            );
        }
    }
    Some(total)
}

/// `(JSON pointer, UTF-8 bytes)` of the output strings of a tool payload,
/// in document order; see [`cap_tool_output`].
pub(super) fn collect_output_leaves(
    value: &Value,
    pointer: &mut String,
    in_output: bool,
    leaves: &mut Vec<(String, usize)>,
) {
    let parent = pointer.len();
    match value {
        Value::String(text)
            if in_output
                && text.len() >= TOOL_OUTPUT_MIN_LEAF_BYTES
                && !text.starts_with("data:") =>
        {
            leaves.push((pointer.clone(), text.len()));
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                pointer.push('/');
                pointer.push_str(&index.to_string());
                collect_output_leaves(item, pointer, in_output, leaves);
                pointer.truncate(parent);
            }
        }
        Value::Object(map) => {
            if in_output
                && map
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| TOOL_BINARY_TYPES.contains(&kind))
            {
                return;
            }
            for (key, item) in map {
                if !in_output && TOOL_INPUT_KEYS.contains(&key.as_str()) {
                    continue;
                }
                if in_output && TOOL_BINARY_KEYS.contains(&key.as_str()) {
                    continue;
                }
                pointer.push('/');
                pointer.push_str(&key.replace('~', "~0").replace('/', "~1"));
                let output = in_output || TOOL_OUTPUT_KEYS.contains(&key.as_str());
                collect_output_leaves(item, pointer, output, leaves);
                pointer.truncate(parent);
            }
        }
        _ => {}
    }
}

/// Serialized size an oversized payload is cut down to. The headroom below
/// `MAX_EVENT_PAYLOAD_BYTES` absorbs the truncation bookkeeping, so the hard
/// limit only rejects payloads that could not be bounded at all.
pub(super) const EVENT_PAYLOAD_BUDGET_BYTES: usize = MAX_EVENT_PAYLOAD_BYTES - 16 * 1024;
/// Strings at or below this serialized size are never cut; trimming them
/// frees too little to be worth losing their content.
pub(super) const BOUND_STRING_MIN_BYTES: usize = 512;
/// Every cut string keeps at least this much serialized prefix.
pub(super) const BOUND_STRING_KEEP_BYTES: usize = 256;
/// Short top-level scalars (ids such as `turnId`) survive a payload that has
/// to be replaced wholesale, up to this many serialized bytes in total.
pub(super) const BOUND_PRESERVED_SCALAR_BYTES: usize = 4 * 1024;

pub(super) struct BoundedPayload {
    /// Serialized size after bounding.
    pub(super) bytes: usize,
    /// Serialized size before bounding, when the payload had to change.
    pub(super) original_bytes: Option<usize>,
}

/// Fit an oversized payload under [`EVENT_PAYLOAD_BUDGET_BYTES`] instead of
/// rejecting the event: the largest strings are cut at a character boundary
/// and end with `…[truncated N bytes]`, and the original byte length of each
/// cut string is recorded by JSON pointer under a top-level `truncated` map
/// (`_truncated` when the payload already uses that key; no map when the
/// payload is not an object). When strings alone cannot make it fit (bulk
/// made of many small values) the payload is replaced by
/// `{"truncated": true, "originalBytes": N}` plus its short top-level scalars.
/// Payloads within the budget are left byte-for-byte untouched.
pub(super) fn bound_event_payload(payload: &mut Value) -> Result<BoundedPayload, AppError> {
    let original = serde_json::to_vec(payload)?.len();
    if original <= EVENT_PAYLOAD_BUDGET_BYTES {
        return Ok(BoundedPayload {
            bytes: original,
            original_bytes: None,
        });
    }
    let record_key = payload.as_object().and_then(|map| {
        ["truncated", "_truncated"]
            .into_iter()
            .find(|key| !map.contains_key(*key))
    });
    let mut leaves = Vec::new();
    collect_string_leaves(payload, &mut String::new(), &mut leaves);
    leaves.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
    let mut leaves = leaves.into_iter().peekable();
    let mut records = serde_json::Map::new();
    let mut size = original;
    while size > EVENT_PAYLOAD_BUDGET_BYTES {
        let mut excess = size - EVENT_PAYLOAD_BUDGET_BYTES;
        let mut progressed = false;
        while excess > 0 {
            let Some((pointer, serialized)) =
                leaves.next_if(|(_, bytes)| *bytes > BOUND_STRING_MIN_BYTES)
            else {
                break;
            };
            let Some(Value::String(text)) = payload.pointer_mut(&pointer) else {
                continue;
            };
            // `"<pointer>":<bytes>,` in the record map plus the marker.
            let overhead = if record_key.is_some() {
                serialized_string_bytes(&pointer) + 24
            } else {
                0
            } + 48;
            let keep = serialized
                .saturating_sub(excess + overhead)
                .max(BOUND_STRING_KEEP_BYTES);
            let original_bytes = text.len();
            let cut = serialized_prefix_len(text, keep - 2);
            text.truncate(cut);
            text.push_str(&format!("…[truncated {} bytes]", original_bytes - cut));
            let freed = serialized.saturating_sub(serialized_string_bytes(text) + overhead);
            excess = excess.saturating_sub(freed);
            records.insert(pointer, Value::from(original_bytes));
            progressed = true;
        }
        if !progressed {
            *payload = replacement_payload(payload, original);
            return Ok(BoundedPayload {
                bytes: serde_json::to_vec(payload)?.len(),
                original_bytes: Some(original),
            });
        }
        if let (Some(key), Value::Object(map)) = (record_key, &mut *payload) {
            map.insert(key.to_owned(), Value::Object(records.clone()));
        }
        size = serde_json::to_vec(payload)?.len();
    }
    Ok(BoundedPayload {
        bytes: size,
        original_bytes: Some(original),
    })
}

/// `(JSON pointer, serialized bytes)` of every string in `value`.
pub(super) fn collect_string_leaves(
    value: &Value,
    pointer: &mut String,
    leaves: &mut Vec<(String, usize)>,
) {
    let parent = pointer.len();
    match value {
        Value::String(text) => leaves.push((pointer.clone(), serialized_string_bytes(text))),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                pointer.push('/');
                pointer.push_str(&index.to_string());
                collect_string_leaves(item, pointer, leaves);
                pointer.truncate(parent);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                pointer.push('/');
                pointer.push_str(&key.replace('~', "~0").replace('/', "~1"));
                collect_string_leaves(item, pointer, leaves);
                pointer.truncate(parent);
            }
        }
        _ => {}
    }
}

pub(super) fn replacement_payload(payload: &Value, original_bytes: usize) -> Value {
    let mut replacement = serde_json::Map::new();
    if let Value::Object(map) = payload {
        let mut preserved = 0usize;
        for (key, value) in map {
            let bytes = match value {
                Value::String(text) => serialized_string_bytes(text),
                Value::Number(_) | Value::Bool(_) | Value::Null => 24,
                Value::Array(_) | Value::Object(_) => continue,
            };
            preserved += bytes + serialized_string_bytes(key) + 2;
            if bytes > BOUND_STRING_KEEP_BYTES || preserved > BOUND_PRESERVED_SCALAR_BYTES {
                continue;
            }
            replacement.insert(key.clone(), value.clone());
        }
    }
    replacement.insert("truncated".to_owned(), Value::Bool(true));
    replacement.insert("originalBytes".to_owned(), Value::from(original_bytes));
    Value::Object(replacement)
}

/// Bytes serde_json writes for one character inside a string literal.
pub(super) fn escaped_char_bytes(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
        '\u{00}'..='\u{1f}' => 6,
        _ => ch.len_utf8(),
    }
}

/// Serialized size of `text` as a JSON string literal, quotes included.
pub(super) fn serialized_string_bytes(text: &str) -> usize {
    2 + text.chars().map(escaped_char_bytes).sum::<usize>()
}

/// Longest prefix of `text`, ending on a character boundary, whose escaped
/// form fits in `limit` bytes. Returns its byte length.
pub(super) fn serialized_prefix_len(text: &str, limit: usize) -> usize {
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        used += escaped_char_bytes(ch);
        if used > limit {
            return index;
        }
    }
    text.len()
}

/// The stored form of a new record and its journal line: with a record key
/// the payload gets its MACs and is sealed. CPU only; large payloads run it
/// on the blocking pool.
pub(super) fn stored_record(
    mut event: ConversationEvent,
    key: Option<(String, Arc<SegmentKey>, Arc<FingerprintKey>)>,
) -> Result<(ConversationEvent, Vec<u8>), AppError> {
    let event = match key {
        Some((kid, key, fingerprint)) => {
            add_history_macs(&event.event_type, &mut event.payload, &fingerprint);
            seal_event(&event, &kid, &key)?
        }
        None => event,
    };
    let record = encode_record(&event)?;
    Ok((event, record))
}

/// Outcome of a failed [`append_journal_line`] call.
pub(super) enum JournalWriteError {
    /// No bytes of the new line remain in the journal (the failure occurred
    /// before writing, or truncation cleanly restored the pre-append length).
    RolledBack(std::io::Error),
    /// The write or post-sync step failed and the on-disk journal state is
    /// uncertain (e.g. rollback truncation itself failed).
    Uncertain(std::io::Error),
}

impl JournalWriteError {
    fn into_io(self) -> std::io::Error {
        match self {
            Self::RolledBack(error) | Self::Uncertain(error) => error,
        }
    }
}

/// Appends `line` to the active journal file and syncs it, in one blocking
/// call. A file this append creates is made owner-only and its directory
/// entry synced before the record is written. Returns the file's metadata
/// after the write.
///
/// A write or sync that fails (`ENOSPC`, `EIO`) may still have left part or
/// all of the line in the file, so the file is cut back to its length before
/// the write; the caller retires the key the line was sealed under either
/// way. `fault` is a test hook: `Some(n)` stores `n` bytes of the line and
/// then fails as such a write would. Production passes `None`.
pub(super) fn append_journal_line(
    directory: &Path,
    path: &Path,
    created: bool,
    line: &[u8],
    fault: Option<usize>,
) -> Result<std::fs::Metadata, JournalWriteError> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(JournalWriteError::RolledBack)?;
    if created {
        crate::secure_fs::set_owner_only(path, false).map_err(JournalWriteError::RolledBack)?;
        #[cfg(unix)]
        std::fs::File::open(directory)
            .and_then(|dir| dir.sync_all())
            .map_err(JournalWriteError::RolledBack)?;
    }
    #[cfg(not(unix))]
    let _ = directory;
    let length = file
        .metadata()
        .map_err(JournalWriteError::RolledBack)?
        .len();
    let mut write = || {
        if let Some(stored) = fault {
            file.write_all(&line[..stored.min(line.len())])?;
            return Err(std::io::Error::other("injected journal write failure"));
        }
        file.write_all(line)?;
        file.sync_data()
    };
    if let Err(error) = write() {
        // A handle of its own: Windows does not let an append-only handle
        // change the file's length.
        let cut = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|file| {
                file.set_len(length)?;
                file.sync_data()
            });
        return match cut {
            Ok(()) => Err(JournalWriteError::RolledBack(error)),
            Err(cut) => {
                tracing::error!(
                    path = %path.display(),
                    error = %cut,
                    "could not cut a failed conversation journal write back off; recovery quarantines it"
                );
                Err(JournalWriteError::Uncertain(error))
            }
        };
    }
    // `sync_data()` already succeeded; if reading metadata fails now, the
    // committed state on disk is uncertain.
    file.metadata().map_err(JournalWriteError::Uncertain)
}

/// Hub assignment for [`ConversationStore::append_batch_locked`].
pub(in crate::conversation) enum BatchHubs<'a> {
    /// Every event in the batch publishes to this hub (if any).
    Uniform(Option<&'a ConversationEventHub>),
    /// Entry 0 (a merged pending delta) publishes to `first`; all subsequent
    /// entries publish to `rest`.
    Split {
        first: Option<&'a ConversationEventHub>,
        rest: Option<&'a ConversationEventHub>,
    },
}

impl<'a> BatchHubs<'a> {
    pub(in crate::conversation) fn for_index(
        &self,
        index: usize,
    ) -> Option<&'a ConversationEventHub> {
        match self {
            Self::Uniform(hub) => *hub,
            Self::Split { first, rest } => {
                if index == 0 {
                    *first
                } else {
                    *rest
                }
            }
        }
    }
}

/// Whether an event of `event_type` can change [`ConversationStatus`].
/// Crash recovery replays only the newest record onto a stale manifest status,
/// so a pending delta is only merged ahead of later events when it cannot
/// change status itself.
fn may_change_status(event_type: &str) -> bool {
    matches!(
        crate::conversation::model::normalized_event_type(event_type).as_str(),
        "turn.started"
            | "tool.awaitingApproval"
            | "permission.resolved"
            | "turn.completed"
            | "turn.cancelled"
            | "conversation.forked"
            | "conversation.interrupted"
            | "turn.failed"
            | "conversation.failed"
            | "workflow.started"
            | "workflow.resumed"
            | "workflow.paused"
            | "workflow.completed"
            | "workflow.cancelled"
            | "workflow.failed"
            | "compaction.started"
            | "compaction.completed"
            | "compaction.cancelled"
            | "compaction.failed"
    )
}

/// Result of a batch append that reached the journal commit point.
///
/// Callers that must distinguish "journal never committed" (`Err`) from
/// "journal committed and published to hubs, while the manifest mirror write
/// failed and was queued for dirty healing" (`Ok` with `manifest_error: Some`)
/// use [`ConversationStore::append_many_and_publish_outcome`].
pub struct CommittedBatch {
    pub events: Vec<ConversationEvent>,
    pub manifest_error: Option<AppError>,
}

/// Bounded retry budget for timed pending-delta flushes whose journal write
/// rolled back cleanly and restored the delta.
const MAX_TIMED_DELTA_RETRY_ATTEMPTS: u32 = 3;
const TIMED_DELTA_RETRY_BASE_MS: u64 = 200;

impl ConversationStore {
    pub async fn append(
        &self,
        conversation_id: &str,
        event_type: impl Into<String>,
        payload: Value,
    ) -> Result<ConversationEvent, AppError> {
        self.append_inner(conversation_id, event_type.into(), payload, None)
            .await
    }

    /// Serialize durable writes and publication with the same conversation lock.
    pub async fn append_and_publish(
        &self,
        conversation_id: &str,
        event_type: impl Into<String>,
        payload: Value,
        hub: &ConversationEventHub,
    ) -> Result<ConversationEvent, AppError> {
        self.append_inner(conversation_id, event_type.into(), payload, Some(hub))
            .await
    }

    /// [`Self::append_and_publish`] for consecutive events that belong
    /// together: they get consecutive sequences, are written with one journal
    /// write and one sync, and are published in order. Only the last event
    /// may change the conversation status (crash recovery replays just the
    /// newest record onto a stale manifest status).
    #[cfg(test)]
    pub async fn append_many_and_publish(
        &self,
        conversation_id: &str,
        events: Vec<(String, Value)>,
        hub: &ConversationEventHub,
    ) -> Result<Vec<ConversationEvent>, AppError> {
        let committed = self
            .append_many_and_publish_outcome(conversation_id, events, hub)
            .await?;
        if let Some(error) = committed.manifest_error {
            return Err(error);
        }
        Ok(committed.events)
    }

    /// [`Self::append_many_and_publish`] returning [`CommittedBatch`] so callers
    /// (such as turn startup) can distinguish a pre-commit journal failure
    /// (`Err`) from a committed & published batch whose manifest mirror write
    /// failed (`Ok(CommittedBatch { manifest_error: Some(_), .. })`).
    pub async fn append_many_and_publish_outcome(
        &self,
        conversation_id: &str,
        events: Vec<(String, Value)>,
        hub: &ConversationEventHub,
    ) -> Result<CommittedBatch, AppError> {
        if events.is_empty() {
            return Ok(CommittedBatch {
                events: Vec::new(),
                manifest_error: None,
            });
        }
        for (event_type, _) in &events {
            validate_event_type(event_type)?;
        }
        let store = self.clone();
        let conversation_id = conversation_id.to_owned();
        let hub = hub.clone();
        Self::detached(async move {
            let _guard = store.lock(&conversation_id).await;
            match store
                .take_or_flush_pending_delta_locked(&conversation_id)
                .await?
            {
                Some(pending) => {
                    let backup = pending.clone();
                    let (delta_hub, delta_type, delta_payload) = pending.delta.into_parts();
                    let mut batch = Vec::with_capacity(events.len() + 1);
                    batch.push((delta_type, delta_payload));
                    batch.extend(events);
                    let mut committed = store
                        .append_batch_locked_outcome(
                            &conversation_id,
                            batch,
                            BatchHubs::Split {
                                first: delta_hub.as_ref(),
                                rest: Some(&hub),
                            },
                            Some(backup),
                        )
                        .await?;
                    committed.events.remove(0);
                    Ok(committed)
                }
                None => {
                    store
                        .append_batch_locked_outcome(
                            &conversation_id,
                            events,
                            BatchHubs::Uniform(Some(&hub)),
                            None,
                        )
                        .await
                }
            }
        })
        .await
    }

    /// Streaming text fragment: merged with the open window of the same stream
    /// (see [`super::coalesce`]) and journalled when the window expires, fills,
    /// or any other event of this conversation is written or read. The merged
    /// event is published like any other append, so live latency grows by at
    /// most the coalescing window.
    pub async fn append_delta_and_publish(
        &self,
        conversation_id: &str,
        event_type: impl Into<String>,
        payload: Value,
        fragment: DeltaFragment,
        hub: &ConversationEventHub,
    ) -> Result<(), AppError> {
        let event_type = event_type.into();
        validate_event_type(&event_type)?;
        // Reject an unknown conversation now instead of from the flush timer.
        self.directory(conversation_id)?;
        // Fast path: a fragment that joins the open window touches neither
        // the journal nor the conversation lock. The map entry's own lock
        // orders it against flushes, which take the window out of the map
        // under the conversation lock: the fragment either joins the window
        // before it is flushed or finds none and takes the locked path.
        let payload = match self.pending_deltas.get_mut(conversation_id) {
            Some(mut pending) => match pending.delta.try_append(&event_type, &fragment, payload) {
                Ok(()) => return Ok(()),
                Err(payload) => payload,
            },
            None => payload,
        };
        let store = self.clone();
        let conversation_id = conversation_id.to_owned();
        let hub = hub.clone();
        // Detached like `append_inner`: the merge may flush a journal write.
        Self::detached(async move {
            store
                .buffer_delta(&conversation_id, event_type, payload, fragment, hub)
                .await
        })
        .await
    }

    pub(super) async fn buffer_delta(
        &self,
        conversation_id: &str,
        event_type: String,
        payload: Value,
        fragment: DeltaFragment,
        hub: ConversationEventHub,
    ) -> Result<(), AppError> {
        let _guard = self.lock(conversation_id).await;
        let payload = match self.pending_deltas.get_mut(conversation_id) {
            Some(mut pending) => match pending.delta.try_append(&event_type, &fragment, payload) {
                Ok(()) => return Ok(()),
                Err(payload) => payload,
            },
            None => payload,
        };
        self.flush_pending_delta_locked(conversation_id).await?;
        let generation = self.delta_generation.fetch_add(1, Ordering::Relaxed);
        let delta = PendingDelta::new(Some(hub), event_type, fragment, payload);
        let deadline = delta.deadline();
        self.pending_deltas
            .insert(conversation_id.to_owned(), StoreDelta { generation, delta });
        let store = self.clone();
        let conversation_id = conversation_id.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            store
                .flush_expired_delta(&conversation_id, generation)
                .await;
        });
        Ok(())
    }

    /// Journals every open merge window, then writes every dirty cached
    /// manifest; called on shutdown so nothing waiting on a flush timer is
    /// lost with the runtime.
    pub async fn flush_pending_deltas(&self) {
        let conversation_ids: Vec<String> = self
            .pending_deltas
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for conversation_id in conversation_ids {
            let _guard = self.lock(&conversation_id).await;
            self.flush_pending_delta_logged(&conversation_id).await;
        }
        let dirty: Vec<String> = self
            .manifests
            .iter()
            .filter(|entry| entry.dirty || entry.snapshot_dirty)
            .map(|entry| entry.key().clone())
            .collect();
        for conversation_id in dirty {
            let _guard = self.lock(&conversation_id).await;
            self.flush_manifest_logged(&conversation_id).await;
        }
    }

    pub(super) async fn flush_expired_delta(&self, conversation_id: &str, generation: u64) {
        for attempt in 0..=MAX_TIMED_DELTA_RETRY_ATTEMPTS {
            let retry_delay = {
                let _guard = self.lock(conversation_id).await;
                let current = self
                    .pending_deltas
                    .get(conversation_id)
                    .is_some_and(|pending| pending.generation == generation);
                if !current {
                    return;
                }
                self.flush_pending_delta_logged(conversation_id).await;
                let still_pending = self
                    .pending_deltas
                    .get(conversation_id)
                    .is_some_and(|pending| pending.generation == generation);
                if still_pending && attempt < MAX_TIMED_DELTA_RETRY_ATTEMPTS {
                    Some(std::time::Duration::from_millis(
                        TIMED_DELTA_RETRY_BASE_MS << attempt,
                    ))
                } else {
                    None
                }
            };
            let Some(delay) = retry_delay else {
                return;
            };
            tracing::warn!(
                conversation_id,
                attempt = attempt + 1,
                retry_in_ms = delay.as_millis() as u64,
                "timed pending-delta flush rolled back; retrying with backoff"
            );
            tokio::time::sleep(delay).await;
        }
    }

    /// Acquires the conversation lock and flushes any pending coalesced stream
    /// delta inside a detached task that owns the lock guard for the entire
    /// write/sync/rollback transaction. Aborting the caller (e.g. a WebSocket
    /// replay task) mid-flush therefore never drops the pending delta or
    /// releases the conversation lock while blocking journal I/O is in flight.
    pub(super) async fn lock_and_flush_pending_delta(
        &self,
        conversation_id: &str,
    ) -> OwnedMutexGuard<()> {
        let guard = self.lock(conversation_id).await;
        if !self.pending_deltas.contains_key(conversation_id) {
            return guard;
        }
        let store = self.clone();
        let id = conversation_id.to_owned();
        match tokio::spawn(async move {
            store.flush_pending_delta_logged(&id).await;
            guard
        })
        .await
        {
            Ok(guard) => guard,
            Err(error) => {
                tracing::error!(
                    conversation_id,
                    error = %error,
                    "detached pending-delta flush task panicked"
                );
                self.lock(conversation_id).await
            }
        }
    }

    /// For flushes without a caller to report to (timer, shutdown, reads):
    /// the fragment is lost, so the failure is logged loudly.
    pub(super) async fn flush_pending_delta_logged(&self, conversation_id: &str) {
        if let Err(error) = self.flush_pending_delta_locked(conversation_id).await {
            tracing::error!(conversation_id, error = %error, "failed to journal coalesced stream text");
        }
    }

    /// Restores a previously accepted pending delta when its journal write was
    /// cleanly rolled back before commit (unless a newer delta already replaced
    /// it). Callers hold the conversation lock.
    pub(super) fn restore_pending_delta_locked(&self, conversation_id: &str, pending: StoreDelta) {
        self.pending_deltas
            .entry(conversation_id.to_owned())
            .or_insert(pending);
    }

    /// Callers hold the conversation lock.
    pub(super) async fn flush_pending_delta_locked(
        &self,
        conversation_id: &str,
    ) -> Result<(), AppError> {
        let Some((_, pending)) = self.pending_deltas.remove(conversation_id) else {
            return Ok(());
        };
        let backup = pending.clone();
        let (hub, event_type, payload) = pending.delta.into_parts();
        self.append_batch_locked(
            conversation_id,
            vec![(event_type, payload)],
            BatchHubs::Uniform(hub.as_ref()),
            Some(backup),
        )
        .await
        .map(|_| ())
    }

    /// Takes a pending delta so it can be batched ahead of the caller's
    /// immediate event(s) in one journal write and sync. If the delta's type
    /// could change conversation status, flushes it separately first so
    /// crash recovery never misses a status transition. Callers hold the
    /// conversation lock.
    pub(super) async fn take_or_flush_pending_delta_locked(
        &self,
        conversation_id: &str,
    ) -> Result<Option<StoreDelta>, AppError> {
        let Some((_, pending)) = self.pending_deltas.remove(conversation_id) else {
            return Ok(None);
        };
        if may_change_status(pending.delta.event_type()) {
            let backup = pending.clone();
            let (delta_hub, delta_type, delta_payload) = pending.delta.into_parts();
            self.append_batch_locked(
                conversation_id,
                vec![(delta_type, delta_payload)],
                BatchHubs::Uniform(delta_hub.as_ref()),
                Some(backup),
            )
            .await?;
            return Ok(None);
        }
        Ok(Some(pending))
    }

    pub(super) async fn append_inner(
        &self,
        conversation_id: &str,
        event_type: String,
        payload: Value,
        hub: Option<&ConversationEventHub>,
    ) -> Result<ConversationEvent, AppError> {
        validate_event_type(&event_type)?;
        let store = self.clone();
        let conversation_id = conversation_id.to_owned();
        let hub = hub.cloned();
        Self::detached(async move {
            let _guard = store.lock(&conversation_id).await;
            // Buffered stream text precedes this event in emission order; batch
            // it into the same durable write when it cannot change status.
            match store
                .take_or_flush_pending_delta_locked(&conversation_id)
                .await?
            {
                Some(pending) => {
                    let backup = pending.clone();
                    let (delta_hub, delta_type, delta_payload) = pending.delta.into_parts();
                    let mut events = store
                        .append_batch_locked(
                            &conversation_id,
                            vec![(delta_type, delta_payload), (event_type, payload)],
                            BatchHubs::Split {
                                first: delta_hub.as_ref(),
                                rest: hub.as_ref(),
                            },
                            Some(backup),
                        )
                        .await?;
                    Ok(events.pop().expect("caller event was appended"))
                }
                None => {
                    store
                        .append_locked(&conversation_id, event_type, payload, hub.as_ref())
                        .await
                }
            }
        })
        .await
    }

    /// Runs a write that takes the conversation lock on its own task and
    /// waits for it. Dropping the caller then cannot release the lock while
    /// a blocking journal write it started is still running (the next
    /// writer would read the old tail and reuse its sequence); the write
    /// always finishes, and only its result is lost.
    pub(super) async fn detached<T: Send + 'static>(
        work: impl std::future::Future<Output = Result<T, AppError>> + Send + 'static,
    ) -> Result<T, AppError> {
        tokio::spawn(work).await.map_err(blocking_error)?
    }

    /// Callers hold the conversation lock.
    pub(super) async fn append_locked(
        &self,
        conversation_id: &str,
        event_type: String,
        payload: Value,
        hub: Option<&ConversationEventHub>,
    ) -> Result<ConversationEvent, AppError> {
        let mut events = self
            .append_batch_locked(
                conversation_id,
                vec![(event_type, payload)],
                BatchHubs::Uniform(hub),
                None,
            )
            .await?;
        Ok(events.pop().expect("one event was appended"))
    }

    /// Appends `entries` as consecutive records in one journal write and
    /// sync. Callers hold the conversation lock and pass at least one entry.
    ///
    /// Outcomes are strictly separated:
    /// 1. Failure BEFORE journal commit (or a failed write cleanly rolled back
    ///    to the pre-append length): no hub publish; if `restorable_delta` was
    ///    merged, it is restored to `self.pending_deltas` (not restored when
    ///    rollback itself failed so disk state is uncertain).
    /// 2. Journal write/sync SUCCEEDED and `persist_manifest_locked` FAILED:
    ///    manifest is marked dirty, all committed events are published to their
    ///    respective `hubs` in strict sequence order while still holding the
    ///    conversation lock, and the manifest error is returned.
    /// 3. Full success: publish all events and return `Ok(events)`.
    pub(super) async fn append_batch_locked(
        &self,
        conversation_id: &str,
        entries: Vec<(String, Value)>,
        hubs: BatchHubs<'_>,
        restorable_delta: Option<StoreDelta>,
    ) -> Result<Vec<ConversationEvent>, AppError> {
        let committed = self
            .append_batch_locked_outcome(conversation_id, entries, hubs, restorable_delta)
            .await?;
        if let Some(error) = committed.manifest_error {
            return Err(error);
        }
        Ok(committed.events)
    }

    pub(super) async fn append_batch_locked_outcome(
        &self,
        conversation_id: &str,
        entries: Vec<(String, Value)>,
        hubs: BatchHubs<'_>,
        restorable_delta: Option<StoreDelta>,
    ) -> Result<CommittedBatch, AppError> {
        debug_assert!(!entries.is_empty());
        // Outcome 1 helper: any error before `append_journal_line` never
        // modified the journal, so a merged pending delta can be restored.
        let prepared_result: Result<(Vec<(String, Value)>, bool), AppError> = (|| {
            let mut prepared = Vec::with_capacity(entries.len());
            let mut encode_blocking = false;
            for (event_type, mut payload) in entries {
                redact_secrets(&mut payload);
                rename_reserved_encrypted_field(conversation_id, &event_type, &mut payload);
                if let Some(original_bytes) = cap_tool_output(&event_type, &mut payload) {
                    tracing::debug!(
                        conversation_id,
                        original_bytes,
                        "tool output truncated to its head and tail"
                    );
                }
                let bounded = bound_event_payload(&mut payload)?;
                if let Some(original_bytes) = bounded.original_bytes {
                    tracing::warn!(
                        conversation_id,
                        event_type,
                        original_bytes,
                        bounded_bytes = bounded.bytes,
                        "oversized conversation event payload truncated"
                    );
                }
                // Safety net: bounding always lands under the budget, so this only
                // trips if that invariant is ever broken.
                if bounded.bytes > MAX_EVENT_PAYLOAD_BYTES {
                    return Err(AppError::InvalidRequest(format!(
                        "conversation event payload exceeds {MAX_EVENT_PAYLOAD_BYTES} bytes"
                    )));
                }
                encode_blocking |= bounded.bytes >= BLOCKING_ENCODE_BYTES;
                prepared.push((event_type, payload));
            }
            Ok((prepared, encode_blocking))
        })();
        let (prepared, encode_blocking) = match prepared_result {
            Ok(value) => value,
            Err(error) => {
                if let Some(pending) = restorable_delta {
                    self.restore_pending_delta_locked(conversation_id, pending);
                }
                return Err(error);
            }
        };
        if self.is_ephemeral(conversation_id) {
            return match self
                .append_ephemeral_locked(conversation_id, prepared, hubs)
                .await
            {
                Ok(events) => Ok(CommittedBatch {
                    events,
                    manifest_error: None,
                }),
                Err(error) => {
                    if let Some(pending) = restorable_delta {
                        self.restore_pending_delta_locked(conversation_id, pending);
                    }
                    Err(error)
                }
            };
        }
        let pre_write = async {
            let directory = self.directory(conversation_id)?;
            let mut manifest = self.get_unlocked(conversation_id).await?;
            if manifest.legacy_plaintext {
                // Legacy plaintext history is read-only (§8); every writer that
                // reaches the journal is refused here as a last line of defence.
                return Err(AppError::HistoryReadOnly);
            }
            let persisted_status = manifest.status;
            // One directory listing serves the tail check and the write below;
            // nothing else changes the journal while the lock is held.
            let mut files = self.files_locked(conversation_id, &directory).await?;
            let (last_event, mut terminated) = self
                .read_last_event_in(conversation_id, &directory, &files)
                .await?;
            let journal_sequence = last_event.as_ref().map_or(0, |event| event.sequence);
            if manifest.last_sequence != journal_sequence {
                // The journal is the commit point, so it wins in both directions.
                // Behind: appends that keep the status only reach manifest.json
                // through the debounced flush, so a crash can leave it any number
                // of events behind. Its status is still right, because every
                // status change is written before its append returns; only the
                // newest event can have lost that write to a crash, so it alone
                // is replayed onto the status. Ahead: tail recovery cut records
                // off the journal.
                tracing::warn!(
                    conversation_id,
                    manifest_sequence = manifest.last_sequence,
                    journal_sequence,
                    "conversation manifest disagrees with its journal; following the journal"
                );
                if let Some(last_event) = last_event
                    .as_ref()
                    .filter(|_| journal_sequence > manifest.last_sequence)
                {
                    manifest.status = status_after_conversation_event(manifest.status, last_event);
                    manifest.updated_at = last_event.time;
                }
                if journal_sequence < manifest.last_sequence {
                    // The sequences about to be reused were sealed under the
                    // current key and may persist (a quarantine copy, freed
                    // blocks); they must not get a second ciphertext under it.
                    self.abandon_record_key(conversation_id).await;
                }
                manifest.last_sequence = journal_sequence;
            }
            let events = prepared
                .into_iter()
                .zip(1_u64..)
                .map(|((event_type, payload), offset)| {
                    let mut event = ConversationEvent::new(
                        conversation_id,
                        manifest.last_sequence.saturating_add(offset),
                        event_type,
                        payload,
                    );
                    event.provider = Some(manifest.provider);
                    // v3 records store microseconds; the published event matches
                    // what a later replay decodes.
                    event.time = truncate_to_micros(event.time);
                    event
                })
                .collect::<Vec<_>>();
            let event_path = directory.join(EVENTS_FILE);
            // A torn final record (a write interrupted before its newline) must
            // be closed before anything else is appended. When it is the active
            // file's tail the separator is prepended to the new line below; when
            // a sealed plaintext file owns it (the active file is missing or
            // empty) it is terminated in place so the records never glue across
            // the file boundary. Sealed `.seg` files are always complete.
            if !terminated {
                match files.iter().rev().find(|file| file.bytes > 0) {
                    Some(file) if file.name == EVENTS_FILE || file.is_sealed_segment() => {
                        // Handled by the separator prepended to `line` below.
                    }
                    Some(file) => {
                        terminate_journal(&directory.join(&file.name)).await?;
                        // The sealed file grew by its newline; list it again.
                        self.file_lists.remove(conversation_id);
                        files = self.files_locked(conversation_id, &directory).await?;
                        terminated = true;
                    }
                    None => terminated = true,
                }
            }
            // A DEK about to be replaced for its age is sealed out together with
            // its records (when the active file is worth a segment): the
            // segment is built while the key is still in memory, instead of
            // ending up passthrough if the daemon restarts first.
            let key_expiring = match (&self.history, self.proactive_seal_min_bytes()) {
                (Some(keys), Some(min_bytes))
                    if files.last().is_some_and(|file| {
                        file.name == EVENTS_FILE && file.bytes >= min_bytes
                    }) =>
                {
                    keys.deks().active_key_expired(conversation_id).await
                }
                _ => false,
            };
            // Nothing may change on disk for a record that cannot be encrypted
            // (no recipient and no key left in memory): check before rotating.
            // An expiring key is replaced here, so the key below is already the
            // fresh file's.
            let mut key = self.record_key(conversation_id).await?;
            // Seal the active file once it passed its target size and start a
            // fresh `events.jsonl`. Sealing only renames the active file, so a
            // matching cached index survives by retagging its file list: the
            // sealed file holds exactly the bytes the active file held and the
            // fresh file starts empty. Conversion to a compressed segment runs
            // in the background.
            if key_expiring
                || files.last().is_some_and(|file| {
                    file.name == EVENTS_FILE && file.bytes >= journal_segment_bytes()
                })
            {
                let previous = files.clone();
                match rotate_journal(&directory, &files, terminated).await {
                    Ok((sealed, fresh)) => {
                        *files.last_mut().expect("active segment is present") = sealed;
                        // Without the fresh file the append below creates it.
                        files.extend(fresh);
                        self.index_update(conversation_id, |index| {
                            if index.files == previous {
                                index.files = files.clone();
                            }
                        });
                        self.digests.with(conversation_id, |cached| {
                            if cached.files == previous {
                                cached.files = files.clone();
                            }
                        });
                        terminated = true;
                        self.maintenance.request(conversation_id);
                        // Each DEK's records normally stay inside one sealed
                        // file, which is what lets the seal converter repack
                        // them and then drop the key. A key that expired was
                        // just replaced by one that has sealed nothing yet. When
                        // no new key can be had (every recipient revoked), the
                        // running turn continues under the previous key in the
                        // fresh file; the converter keeps that key until the
                        // fresh file is sealed too (`release_repacked_locked`).
                        if let Some(keys) = self.history.as_ref().filter(|_| !key_expiring) {
                            keys.deks().rotate(conversation_id).await;
                            key = self.record_key(conversation_id).await?;
                        }
                    }
                    Err(error) => {
                        // The active file has no size limit, so a failed seal
                        // (the file locked by a scanner, say) must not cost a
                        // running turn its event: keep appending to it, under
                        // its key, and try again on the next append.
                        tracing::warn!(
                            conversation_id,
                            error = %error,
                            "could not seal the active conversation journal; appending to it"
                        );
                        if !terminated {
                            // The attempt may have closed the torn record
                            // already; the separator below must match the file.
                            files = self.files_locked(conversation_id, &directory).await?;
                            terminated = self
                                .read_last_event_in(conversation_id, &directory, &files)
                                .await?
                                .1;
                        }
                    }
                }
            }
            // With history encryption on, the record is sealed now — after any
            // rotation, so it uses the new file's key — and the stored form
            // (envelope plus `$enc`) is what is journalled, published and
            // folded into the digest.
            // Large payloads are sealed and encoded on the blocking pool; the
            // conversation lock is still held, so journal order is unchanged.
            // A tap gets its projection of the plaintext, delivered once the
            // records are committed; it never reaches the journal or the hub.
            let tapped = self.taps.project(conversation_id, &events);
            let encode = move || {
                events
                    .into_iter()
                    .map(|event| stored_record(event, key.clone()))
                    .collect::<Result<Vec<_>, AppError>>()
            };
            let stored = if encode_blocking {
                tokio::task::spawn_blocking(encode)
                    .await
                    .map_err(blocking_error)??
            } else {
                encode()?
            };
            Ok::<_, AppError>((
                directory,
                manifest,
                persisted_status,
                files,
                terminated,
                event_path,
                tapped,
                stored,
            ))
        }
        .await;
        let (
            directory,
            mut manifest,
            persisted_status,
            mut files,
            terminated,
            event_path,
            tapped,
            stored,
        ) = match pre_write {
            Ok(ready) => ready,
            Err(error) => {
                if let Some(pending) = restorable_delta {
                    self.restore_pending_delta_locked(conversation_id, pending);
                }
                return Err(error);
            }
        };
        // `create` normally made the journal and rotation always creates the
        // fresh active file; only here does a missing one get created, and
        // only then do its permissions and directory entry need work.
        let created = files.last().is_none_or(|file| file.name != EVENTS_FILE);
        if created {
            files.push(JournalFile {
                name: EVENTS_FILE.to_owned(),
                bytes: 0,
                modified: None,
            });
        }
        let active_index = files.len() - 1;
        let active_bytes = files[active_index].bytes;
        // A torn sealed `.seg` cannot exist, and an unterminated active
        // file gets the separator.
        let separator = u64::from(!terminated && active_bytes > 0);
        let mut line = Vec::with_capacity(
            stored
                .iter()
                .map(|(_, record)| record.len() + 1)
                .sum::<usize>()
                + 1,
        );
        if separator == 1 {
            line.push(b'\n');
        }
        // Each record's byte range in the active file, newline excluded.
        let mut ranges = Vec::with_capacity(stored.len());
        let mut events = Vec::with_capacity(stored.len());
        for (event, record) in stored {
            let start = active_bytes + line.len() as u64;
            line.extend_from_slice(&record);
            ranges.push((event.sequence, start, active_bytes + line.len() as u64));
            line.push(b'\n');
            events.push(event);
        }
        let pre_write_files = files.clone();
        let write_directory = directory.clone();
        #[cfg(test)]
        let hold = (
            self.journal_write_hold.clone(),
            self.journal_writes_started.clone(),
            self.journal_write_fault.clone(),
        );
        let written = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            let fault = {
                hold.1.fetch_add(1, Ordering::SeqCst);
                drop(
                    hold.0
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                );
                hold.2
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
            };
            #[cfg(not(test))]
            let fault = None;
            append_journal_line(&write_directory, &event_path, created, &line, fault)
        })
        .await;
        let metadata = match written {
            Ok(Ok(written)) => {
                // Committed: never restore the merged pending delta.
                drop(restorable_delta);
                written
            }
            Ok(Err(write_error)) => {
                let rolled_back = matches!(write_error, JournalWriteError::RolledBack(_));
                self.abandon_failed_append(conversation_id).await;
                if rolled_back {
                    if let Some(pending) = restorable_delta {
                        self.restore_pending_delta_locked(conversation_id, pending);
                    }
                }
                return Err(AppError::from(write_error.into_io()));
            }
            Err(join_error) => {
                self.abandon_failed_append(conversation_id).await;
                return Err(blocking_error(join_error));
            }
        };
        let last = files.last_mut().expect("active segment is present");
        last.bytes = metadata.len();
        last.modified = metadata.modified().ok();
        self.file_lists.insert(conversation_id, files.clone());
        self.last_appends
            .insert(conversation_id.to_owned(), tokio::time::Instant::now());
        self.index_update(conversation_id, |index| {
            if index.files == pre_write_files {
                for &(sequence, start, end) in &ranges {
                    index.push_active(active_index, sequence, start, end);
                }
                index.files = files.clone();
            }
        });
        // A digest that described the journal up to this record stays exact
        // by folding the record in; any other is stale and dropped, so the
        // next query rebuilds it.
        let digest_current = self
            .digests
            .with(conversation_id, |cached| {
                if cached.files != pre_write_files {
                    return false;
                }
                let digest = Arc::make_mut(&mut cached.digest);
                for event in &events {
                    digest.apply(event);
                }
                cached.files = files;
                true
            })
            .unwrap_or(true);
        if !digest_current {
            self.digests.remove(conversation_id);
        }
        let last_event = events.last().expect("a batch holds at least one event");
        self.tails.insert(
            conversation_id,
            JournalTail {
                name: EVENTS_FILE.to_owned(),
                bytes: metadata.len(),
                modified: metadata.modified().ok(),
                event: Arc::new(last_event.clone()),
            },
        );

        // Committed: taps get their projection now, before the fallible
        // manifest write below, so a reader waiting for a terminal event
        // never misses one that is in the journal.
        if let Some(tapped) = tapped {
            self.taps.deliver(conversation_id, tapped);
        }

        // The synced journal line above is the commit point. The manifest only
        // mirrors it: status changes are written now (recovery and clients
        // key off them), everything else is flushed by the debounce timer.
        manifest.last_sequence = last_event.sequence;
        for event in &events {
            manifest.status = status_after_conversation_event(manifest.status, event);
        }
        manifest.updated_at = last_event.time;
        let status_changed = manifest.status != persisted_status;
        let next_status = manifest.status;
        let next_updated_at = manifest.updated_at;
        let manifest_result = if !status_changed {
            self.mark_manifest_dirty_locked(manifest);
            Ok(())
        } else {
            self.persist_manifest_locked(&manifest).await
        };
        // Outcome 2 & 3: the journal commit already succeeded, so publish every
        // committed event to its hub in strict sequence order while still
        // holding the conversation lock — and emit `conversation.list.updated`
        // on status change — even if the manifest mirror write failed, so live
        // subscribers and the global list stay consistent with committed history.
        for (index, event) in events.iter().enumerate() {
            if let Some(hub) = hubs.for_index(index) {
                hub.publish(event.clone());
            }
        }
        if status_changed {
            self.publish_list_updated(
                "status",
                conversation_id,
                Some(next_status),
                Some(next_updated_at),
                false,
            )
            .await;
        }
        Ok(CommittedBatch {
            events,
            manifest_error: manifest_result.err(),
        })
    }

    /// Taps `conversation_id`'s committed events in plaintext, reduced by
    /// `project`; see [`super::tap`]. `CONFLICT` while another tap of it is
    /// live.
    pub fn live_tap(
        &self,
        conversation_id: &str,
        project: crate::conversation::tap::TapProjection,
    ) -> Result<crate::conversation::tap::LiveTap, AppError> {
        self.taps.register(conversation_id, project)
    }

    pub async fn save_request(
        &self,
        conversation_id: &str,
        request: &Value,
    ) -> Result<(), AppError> {
        if self.is_ephemeral(conversation_id) {
            let _guard = self.lock(conversation_id).await;
            return self.ephemeral_save_request(conversation_id, request);
        }
        // Legacy plaintext history is refused before the lock: classifying
        // it takes the lock itself, and the answer never flips back.
        self.ensure_not_legacy(conversation_id).await?;
        let _guard = self.lock(conversation_id).await;
        let directory = self.directory(conversation_id)?;
        self.get_unlocked(conversation_id).await?;
        // Every prompt saves its request before the turn starts, so this is
        // where a nearly full disk refuses new turns. Running turns are
        // unaffected — appends never refuse on size. Likewise a turn whose
        // history could not be encrypted (no recipient left) never starts.
        self.ensure_free_space(&directory).await?;
        self.ensure_history_key_locked(conversation_id).await?;
        write_atomic_json(&directory.join(LAST_REQUEST_FILE), request).await
    }

    /// `STORAGE_LOW` when the data directory's filesystem has less than
    /// [`STORAGE_LOW_BYTES`] available.
    pub(super) async fn ensure_free_space(&self, directory: &Path) -> Result<(), AppError> {
        let available = match self.free_space_override.load(Ordering::Relaxed) {
            u64::MAX => {
                let directory = directory.to_owned();
                match tokio::task::spawn_blocking(move || available_space(&directory))
                    .await
                    .map_err(blocking_error)?
                {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        // An unanswerable probe must not block prompts.
                        tracing::warn!(error = %error, "free disk space unavailable; not enforcing the storage floor");
                        return Ok(());
                    }
                }
            }
            bytes => bytes,
        };
        if available >= STORAGE_LOW_BYTES {
            return Ok(());
        }
        Err(AppError::StorageLow(format!(
            "only {available} bytes are free on the disk holding TodeX data, below the \
             {STORAGE_LOW_BYTES} byte floor for new turns; free disk space and retry"
        )))
    }

    /// Pretend the data directory's filesystem has `bytes` free.
    #[cfg(test)]
    pub fn set_free_space_for_tests(&self, bytes: Option<u64>) {
        self.free_space_override
            .store(bytes.unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    pub async fn last_request(&self, conversation_id: &str) -> Result<Option<Value>, AppError> {
        let _guard = self.lock(conversation_id).await;
        if self.is_ephemeral(conversation_id) {
            return self.ephemeral_last_request(conversation_id);
        }
        let path = self.directory(conversation_id)?.join(LAST_REQUEST_FILE);
        if !tokio::fs::try_exists(&path).await? {
            return Ok(None);
        }
        Ok(Some(
            read_json(&path, "conversation request snapshot").await?,
        ))
    }

    /// The `queue.json` an older daemon persisted; follow-up queues now live
    /// in memory, so this only feeds the one-time import at startup.
    pub async fn legacy_follow_up_queue(
        &self,
        conversation_id: &str,
    ) -> Result<Option<Value>, AppError> {
        let _guard = self.lock(conversation_id).await;
        let path = self.directory(conversation_id)?.join(FOLLOW_UP_QUEUE_FILE);
        if !tokio::fs::try_exists(&path).await? {
            return Ok(None);
        }
        Ok(Some(
            read_json(&path, "conversation follow-up queue").await?,
        ))
    }

    pub async fn remove_legacy_follow_up_queue(
        &self,
        conversation_id: &str,
    ) -> Result<(), AppError> {
        let _guard = self.lock(conversation_id).await;
        let path = self.directory(conversation_id)?.join(FOLLOW_UP_QUEUE_FILE);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Publish a built segment if its sources are unchanged and update the
    /// caches in place. Returns whether it was committed.
    pub(super) async fn commit_segment(
        &self,
        conversation_id: &str,
        directory: &Path,
        group: &[JournalFile],
        prepared: &PreparedSegment,
    ) -> Result<bool, AppError> {
        let _guard = self.lock(conversation_id).await;
        let files = self.files_locked(conversation_id, directory).await?;
        if !group.iter().all(|source| files.contains(source)) {
            tracing::debug!(
                conversation_id,
                "journal changed during segment build; discarding it"
            );
            return Ok(false);
        }
        // Under the conversation lock, refuse to overwrite an already-existing
        // target `.seg` or `.idx` on normal sealing (`commit_prepared` also
        // enforces this invariant at the filesystem level).
        if tokio::fs::try_exists(directory.join(segment::segment_name(prepared.number))).await?
            || tokio::fs::try_exists(directory.join(segment::index_name(prepared.number))).await?
        {
            return Err(AppError::Conflict(format!(
                "conversation {conversation_id} refusing to overwrite existing segment {:06}",
                prepared.number
            )));
        }
        let stop = self.commit_stop();
        let path = directory.to_owned();
        let body_sources = prepared.body.sources.clone();
        let (temp_seg, temp_idx, number) = (
            prepared.temp_seg.clone(),
            prepared.temp_idx.clone(),
            prepared.number,
        );
        let body = prepared.body.clone();
        let committed = tokio::task::spawn_blocking(move || {
            let prepared = PreparedSegment {
                number,
                temp_seg,
                temp_idx,
                body,
                repacked: Vec::new(),
            };
            segment::commit_prepared(&path, &prepared, stop)
        })
        .await
        .map_err(blocking_error)?;
        // Committed or not, the sources may be gone: list the files again.
        self.file_lists.remove(conversation_id);
        committed.map_err(|error| segment_error(conversation_id, number, error))?;
        if stop.is_some() {
            // A simulated crash: leave the directory as it is and forget
            // everything, like a restarted process would.
            self.forget_journal_caches_locked(conversation_id);
            self.release_repacked_locked(conversation_id, prepared, false)
                .await;
            return Ok(true);
        }
        let new_files = journal_files(directory).await?;
        // Released under the conversation lock, so no append can pick up a
        // key between deciding it is unused and dropping it.
        let journal_continues = new_files
            .iter()
            .any(|file| !file.is_sealed_segment() && file.bytes > 0);
        self.release_repacked_locked(conversation_id, prepared, journal_continues)
            .await;
        let sealed = SealedSegment::from_body(number, &prepared.body)
            .map_err(|error| segment_error(conversation_id, number, error))?;
        let sealed = Arc::new(sealed);
        let updated = self.index_update(conversation_id, |index| {
            if index.files != files {
                return false;
            }
            let mut parts = Vec::with_capacity(index.parts.len());
            let mut placed = false;
            for part in index.parts.drain(..) {
                match &part {
                    IndexPart::Plain { file, .. } if body_sources.contains(&files[*file].name) => {
                        if !placed {
                            parts.push(IndexPart::Sealed(sealed.clone()));
                            placed = true;
                        }
                    }
                    _ => parts.push(part),
                }
            }
            // Plain parts refer to files by position; renumber them.
            for part in &mut parts {
                if let IndexPart::Plain { file, .. } = part {
                    let name = &files[*file].name;
                    *file = new_files
                        .iter()
                        .position(|candidate| &candidate.name == name)
                        .unwrap_or(*file);
                }
            }
            index.parts = parts;
            index.files = new_files.clone();
            true
        });
        if updated != Some(true) {
            self.index_remove(conversation_id);
        }
        self.digests.with(conversation_id, |cached| {
            // Slimming keeps every sequence and the digest is computed from
            // the original records, so it still describes the journal.
            if cached.files == files {
                cached.files = new_files.clone();
            }
        });
        tracing::info!(
            conversation_id,
            segment = number,
            records = prepared.body.last_sequence - prepared.body.first_sequence + 1,
            slimmed = prepared.body.slimmed,
            bytes = prepared.body.seg_bytes,
            "sealed journal segment"
        );
        Ok(true)
    }

    /// The repacked records of a committed segment now live in sealed
    /// frames: their DEKs are no longer needed and are zeroized (§3.2),
    /// except the newest one while unsealed records may still use it (see
    /// [`crate::history_keys::DekManager::release_sealed_keeping`]).
    pub(super) async fn release_repacked_locked(
        &self,
        conversation_id: &str,
        prepared: &PreparedSegment,
        journal_continues: bool,
    ) {
        if prepared.repacked.is_empty() {
            return;
        }
        if let Some(keys) = &self.history {
            keys.deks()
                .release_sealed_keeping(conversation_id, &prepared.repacked, journal_continues)
                .await;
        }
    }

    /// The crash-injection point of segment commits (always `None` outside
    /// tests).
    pub(super) fn commit_stop(&self) -> Option<CommitStep> {
        #[cfg(test)]
        return *self
            .commit_stop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[cfg(not(test))]
        None
    }

    /// Forget the rebuildable journal caches of a conversation whose files
    /// were rewritten, and reconcile its directory again on next access.
    /// Callers hold the conversation lock.
    pub(super) fn forget_journal_caches_locked(&self, conversation_id: &str) {
        self.reconciled.remove(conversation_id);
        self.index_remove(conversation_id);
        self.digests.remove(conversation_id);
        self.tails.remove(conversation_id);
    }

    /// The whole history as a client sees it: encrypted records opened
    /// with the test recipients' keys (`AppState::new_for_tests`'s recovery
    /// seed and device seed 1). Plaintext records stay as they are.
    #[cfg(test)]
    pub async fn plain_history_for_tests(&self, conversation_id: &str) -> Vec<ConversationEvent> {
        use crate::conversation::e2e_support::{client_keys, client_view};
        let mut events = Vec::new();
        let mut frames = serde_json::Map::new();
        let mut after = 0;
        loop {
            let page = self
                .replay(conversation_id, after, MAX_REPLAY_LIMIT)
                .await
                .unwrap();
            after = page.next_sequence;
            frames.extend(page.frames);
            events.extend(page.events);
            if !page.has_more {
                break;
            }
        }
        let Some(keys) = &self.history else {
            return events;
        };
        let mut opened = client_keys(keys, conversation_id, 1).await;
        opened.extend(
            client_keys(
                keys,
                conversation_id,
                crate::app_state::TEST_HISTORY_RECIPIENT,
            )
            .await,
        );
        client_view(&opened, &events, &frames, false)
    }

    /// Seal the active file now, as a rotation would.
    #[cfg(test)]
    pub async fn seal_active_for_tests(&self, conversation_id: &str) -> Result<(), AppError> {
        let _guard = self.lock(conversation_id).await;
        self.seal_active_locked(conversation_id).await
    }

    /// Convert every sealed plaintext file now (what the maintenance task
    /// does in the background). Returns how many segments were sealed.
    #[cfg(test)]
    pub async fn seal_all_for_tests(&self, conversation_id: &str) -> Result<usize, AppError> {
        let mut sealed = 0;
        while self.seal_next(conversation_id).await? {
            sealed += 1;
        }
        Ok(sealed)
    }

    /// Holds every journal write (on the blocking pool, after it started)
    /// until the guard drops; [`Self::journal_writes_started`] counts the
    /// writes that reached the hold.
    #[cfg(test)]
    pub(crate) fn hold_journal_writes(&self) -> std::sync::MutexGuard<'_, ()> {
        self.journal_write_hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn journal_writes_started(&self) -> usize {
        self.journal_writes_started.load(Ordering::SeqCst)
    }

    /// Make the next journal write store `stored` bytes of its line and then
    /// fail, as a write interrupted by `ENOSPC` or `EIO` would.
    #[cfg(test)]
    pub(super) fn fail_next_journal_write(&self, stored: usize) {
        *self
            .journal_write_fault
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stored);
    }

    /// Lose every later tap delivery of `conversation_id`.
    #[cfg(all(test, unix))]
    pub(crate) fn mute_taps_for_tests(&self, conversation_id: &str) {
        self.taps.mute(conversation_id);
    }

    /// Make the next manifest write fail, as a full disk would.
    #[cfg(test)]
    pub(crate) fn fail_next_manifest_write(&self) {
        self.manifest_write_fault.store(true, Ordering::SeqCst);
    }

    /// Deterministically evict the global 64-entry index LRU after each
    /// plaintext page read inside `ensure_digest_locked`.
    #[cfg(test)]
    pub(super) fn set_evict_index_each_digest_page(&self, enabled: bool) {
        self.evict_index_each_digest_page
            .store(enabled, Ordering::SeqCst);
    }

    /// Overflow the global 64-entry index LRU with decoy entries so every
    /// previously cached conversation index is evicted.
    #[cfg(test)]
    pub(super) fn evict_index_cache_for_tests(&self) {
        let mut cache = self.index_cache();
        for i in 0..=INDEX_CACHE_ENTRIES {
            cache.put(
                format!("__lru_evict_decoy_{i}__"),
                Arc::new(JournalIndex {
                    files: Vec::new(),
                    parts: Vec::new(),
                    fully_validated: true,
                }),
            );
        }
    }

    /// Make the next `snapshot.json` write fail, as a full disk would.
    #[cfg(test)]
    pub(super) fn fail_next_snapshot_write(&self) {
        self.snapshot_write_fault.store(true, Ordering::SeqCst);
    }

    /// Count of `snapshot.json` write attempts performed by
    /// `persist_manifest_locked`.
    #[cfg(test)]
    pub(super) fn snapshot_write_attempts(&self) -> usize {
        self.snapshot_write_attempts.load(Ordering::SeqCst)
    }

    /// Stop segment commits after `step`, simulating a crash.
    #[cfg(test)]
    pub(super) fn set_commit_stop(&self, step: Option<CommitStep>) {
        *self
            .commit_stop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = step;
    }

    /// Seal the active file now (as a rotation would) when it holds any
    /// record. Callers hold the lock.
    #[cfg(test)]
    pub(super) async fn seal_active_locked(&self, conversation_id: &str) -> Result<(), AppError> {
        let directory = self.directory(conversation_id)?;
        let files = self.files_locked(conversation_id, &directory).await?;
        if !files
            .last()
            .is_some_and(|file| file.name == EVENTS_FILE && file.bytes > 0)
        {
            return Ok(());
        }
        let terminated = self.read_last_event(conversation_id).await?.1;
        self.rotate_active_locked(conversation_id, &directory, files, terminated)
            .await
    }

    /// Seal the active file of `conversation_id` early — before it reaches
    /// the rotation size — when it holds at least `min_bytes` and ends on a
    /// complete record, then let the maintenance task convert it while its
    /// DEK is still in memory (`docs/history-encryption.md` §4.1). Returns
    /// whether it was sealed. Takes the conversation lock like an append,
    /// so it never races one; the conversion builds outside the lock and
    /// commits under it ([`Self::seal_next`]).
    pub async fn seal_active_if(
        &self,
        conversation_id: &str,
        min_bytes: u64,
    ) -> Result<bool, AppError> {
        let _guard = self.lock(conversation_id).await;
        self.seal_active_if_locked(conversation_id, min_bytes).await
    }

    /// [`Self::seal_active_if`] for a caller holding the conversation lock.
    pub(super) async fn seal_active_if_locked(
        &self,
        conversation_id: &str,
        min_bytes: u64,
    ) -> Result<bool, AppError> {
        let directory = self.directory(conversation_id)?;
        if !tokio::fs::try_exists(directory.join(MANIFEST_FILE)).await? {
            return Ok(false);
        }
        // Legacy plaintext history is never rewritten (§8).
        if self.get_unlocked(conversation_id).await?.legacy_plaintext {
            return Ok(false);
        }
        // Buffered stream text belongs before the boundary.
        self.flush_pending_delta_locked(conversation_id).await?;
        let files = self.files_locked(conversation_id, &directory).await?;
        if !files
            .last()
            .is_some_and(|file| file.name == EVENTS_FILE && file.bytes >= min_bytes.max(1))
        {
            return Ok(false);
        }
        // A torn final record is left for the next append to close.
        let (_, terminated) = self
            .read_last_event_in(conversation_id, &directory, &files)
            .await?;
        if !terminated {
            return Ok(false);
        }
        self.rotate_active_locked(conversation_id, &directory, files, true)
            .await?;
        tracing::info!(
            conversation_id,
            "sealed the active conversation journal early"
        );
        Ok(true)
    }

    /// Rename the active file to the next sealed number (see
    /// [`rotate_journal`]), retag the caches that described it, retire the
    /// active DEK and queue the conversion. Callers hold the lock.
    pub(super) async fn rotate_active_locked(
        &self,
        conversation_id: &str,
        directory: &Path,
        files: Vec<JournalFile>,
        terminated: bool,
    ) -> Result<(), AppError> {
        let previous = files.clone();
        let mut files = files;
        let rotated = rotate_journal(directory, &files, terminated).await;
        // Even a failed rotation may have terminated the active file.
        self.file_lists.remove(conversation_id);
        let (sealed, fresh) = rotated?;
        *files.last_mut().expect("active segment is present") = sealed;
        files.extend(fresh);
        self.index_update(conversation_id, |index| {
            if index.files == previous {
                index.files = files.clone();
            }
        });
        self.digests.with(conversation_id, |cached| {
            if cached.files == previous {
                cached.files = files.clone();
            }
        });
        self.tails.remove(conversation_id);
        if let Some(keys) = &self.history {
            keys.deks().rotate(conversation_id).await;
        }
        self.maintenance.request(conversation_id);
        Ok(())
    }

    /// The proactive seal after a turn ended: the active file is sealed when
    /// it holds `history_seal_min_bytes`, and converted in the background.
    /// Failures are logged; the next trigger tries again.
    pub async fn seal_after_turn(&self, conversation_id: &str) {
        let Some(min_bytes) = self.proactive_seal_min_bytes() else {
            return;
        };
        if let Err(error) = self.seal_active_if(conversation_id, min_bytes).await {
            tracing::warn!(conversation_id, error = %error, "failed to seal the conversation journal after a turn");
        }
    }

    /// The idle pass of the maintenance task: every conversation appended
    /// to in this process but not for `idle` has its active file sealed
    /// when it holds `history_seal_min_bytes`. Returns the conversations
    /// sealed.
    pub(in crate::conversation) async fn seal_idle_conversations(
        &self,
        idle: std::time::Duration,
    ) -> Vec<String> {
        let Some(min_bytes) = self.proactive_seal_min_bytes() else {
            self.last_appends.clear();
            return Vec::new();
        };
        let now = tokio::time::Instant::now();
        let idle_ids: Vec<String> = self
            .last_appends
            .iter()
            .filter(|entry| now.saturating_duration_since(*entry.value()) >= idle)
            .map(|entry| entry.key().clone())
            .collect();
        let mut sealed = Vec::new();
        for conversation_id in idle_ids {
            let _guard = self.lock(&conversation_id).await;
            // An append that landed meanwhile restarts the idle clock.
            let still_idle = self
                .last_appends
                .remove_if(&conversation_id, |_, last| {
                    now.saturating_duration_since(*last) >= idle
                })
                .is_some();
            if !still_idle {
                continue;
            }
            // A turn idle on an approval still appends under the active key:
            // sealing would release it mid-turn. The turn's end seals instead.
            match self.turn_open_locked(&conversation_id).await {
                Ok(false) => {}
                Ok(true) | Err(AppError::NotFound(_)) => continue,
                Err(error) => {
                    tracing::warn!(conversation_id, error = %error, "failed to check an idle conversation for an open turn");
                    continue;
                }
            }
            match self
                .seal_active_if_locked(&conversation_id, min_bytes)
                .await
            {
                Ok(true) => sealed.push(conversation_id),
                Ok(false) | Err(AppError::NotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(conversation_id, error = %error, "failed to seal an idle conversation journal");
                }
            }
        }
        sealed
    }

    /// Whether `conversation_id` has a turn in progress: its manifest is
    /// `running` / `waitingPermission`, or its journal holds a started turn
    /// without a turn- or conversation-terminal event. Callers hold the
    /// conversation lock.
    pub(super) async fn turn_open_locked(&self, conversation_id: &str) -> Result<bool, AppError> {
        let status = self.get_unlocked(conversation_id).await?.status;
        if matches!(
            status,
            ConversationStatus::Running | ConversationStatus::WaitingPermission
        ) {
            return Ok(true);
        }
        self.ensure_digest_locked(conversation_id, |digest| digest.open_turn().is_some())
            .await
    }
}
