mod index;
mod journal;
mod listing;
mod manifests;
mod recovery;
mod replay;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use jiff::Timestamp;
use lru::LruCache;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::error::AppError;

use super::coalesce::{DeltaFragment, PendingDelta};
use super::digest::JournalDigest;
use super::maintenance::{available_space, MaintenanceQueue};
use super::record::{
    add_history_macs, decode_journal_record, encode_record, encrypted_content, seal_event,
    ENCRYPTED_FIELD, JOURNAL_COMPACTED_EVENT,
};
use super::segment::{
    self, CommitStep, FrameCache, FrameRef, PreparedSegment, SealPolicy, SealedSegment,
    SegmentError, SegmentReader, JOURNAL_RECORD_LOST_EVENT,
};
use super::{
    redact_secrets, status_after_conversation_event, ConversationEvent, ConversationEventHub,
    ConversationManifest, ConversationReplay, ConversationSnapshot, ConversationStatus,
    ProviderState, CONVERSATION_SCHEMA_VERSION, MAX_EVENT_PAYLOAD_BYTES,
};
use crate::history_crypto::{self, ContentStream, SegmentKey};
use crate::history_keys::{FingerprintKey, HistoryKeys};

const MANIFEST_FILE: &str = "manifest.json";
const LAST_REQUEST_FILE: &str = "last-request.json";
pub(super) const EVENTS_FILE: &str = "events.jsonl";
const SNAPSHOT_FILE: &str = "snapshot.json";
const PROVIDER_STATE_FILE: &str = "provider-state.json";
/// Only read to import (and delete) the queue older daemons persisted here.
const FOLLOW_UP_QUEUE_FILE: &str = "queue.json";
pub(super) const MAX_REPLAY_LIMIT: usize = 1000;
/// New prompts are refused with `STORAGE_LOW` while the filesystem holding
/// the data directory has less than this free. History itself has no size
/// limit (`docs/history-encryption.md` §1): appends always land, so a
/// running turn can always finish.
pub(super) const STORAGE_LOW_BYTES: u64 = 1024 * 1024 * 1024;
/// Upper bound of one journal line: an encrypted record carries its
/// payload base64-encoded (4/3) and may add a summary ciphertext, so allow
/// three payloads plus the envelope.
const MAX_RECORD_LINE_BYTES: usize = 3 * MAX_EVENT_PAYLOAD_BYTES + 64 * 1024;
/// Read buffer for the cold-index newline scan.
const JOURNAL_SCAN_BUFFER_BYTES: usize = 256 * 1024;
/// The journal is one logical sequence of files ordered by segment number:
/// sealed segments (`events.NNNNNN.seg` + `.idx`, or `events.NNNNNN.jsonl`
/// briefly between sealing and conversion) followed by the active
/// `events.jsonl`, the only file appends touch. Once the active file passes
/// this size it is sealed under the next number, a fresh active file takes
/// over and the background maintenance task converts the sealed file into a
/// compressed segment (see [`super::segment`]). Smaller active files are
/// also sealed proactively, once they reach the configured
/// `history_seal_min_bytes`, after a turn or when the conversation goes
/// idle (see [`ConversationStore::seal_active_if`]).
#[cfg(not(test))]
const DEFAULT_JOURNAL_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
/// Tests rotate the active segment well below the production size so a
/// multi-segment journal does not need hundreds of MiB of fixture writes.
#[cfg(test)]
const DEFAULT_JOURNAL_SEGMENT_BYTES: u64 = 128 * 1024;

/// Size at which the active `events.jsonl` is sealed.
///
/// Debug builds (never release builds or `cargo test`) honor
/// `TODEX_AGENTD_DEBUG_JOURNAL_SEGMENT_BYTES` (at least 4096) so live
/// end-to-end runs against an isolated daemon can seal segments after a few
/// turns and exercise sealed and passthrough frames on real clients.
pub(super) fn journal_segment_bytes() -> u64 {
    #[cfg(all(debug_assertions, not(test)))]
    {
        static OVERRIDE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        let value = OVERRIDE.get_or_init(|| {
            let raw = std::env::var("TODEX_AGENTD_DEBUG_JOURNAL_SEGMENT_BYTES").ok()?;
            match raw.trim().parse::<u64>() {
                Ok(bytes) if bytes >= 4096 => {
                    tracing::warn!(bytes, "debug journal segment size override in effect");
                    Some(bytes)
                }
                _ => {
                    tracing::warn!(
                        value = raw,
                        "ignoring TODEX_AGENTD_DEBUG_JOURNAL_SEGMENT_BYTES: expected an integer >= 4096"
                    );
                    None
                }
            }
        });
        if let Some(bytes) = *value {
            return bytes;
        }
    }
    DEFAULT_JOURNAL_SEGMENT_BYTES
}
/// Lower bound on the serialized size of any journal record line (each
/// carries a 36-byte event id plus its sequence, time and type). Salvage
/// uses it to bound how many sequences a corrupt region can have
/// swallowed, so a record with a damaged sequence number cannot conjure a
/// huge run of placeholders.
const MIN_JOURNAL_RECORD_BYTES: usize = 64;
/// Replay pages stop adding records once their journal bytes would exceed
/// this (records reach ~1 MiB, so 1000 of them could otherwise approach the
/// whole journal). A page always holds at least one record. Sealed records
/// count the length of their v3 line, as if they were still plaintext.
pub(super) const MAX_REPLAY_PAGE_BYTES: u64 = 8 * 1024 * 1024;
/// Appends that leave the status unchanged only mark the cached manifest
/// dirty; it reaches `manifest.json` at most this often per conversation.
const MANIFEST_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// Decompressed sealed frames kept across requests (process-wide).
const FRAME_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Replay indexes kept in memory; the least recently used is rebuilt from
/// the segment `.idx` files and the active file when needed again.
const INDEX_CACHE_ENTRIES: usize = 64;
/// Newest-record caches kept (see [`JournalTail`]); a miss re-reads one
/// record from the end of the journal.
const TAIL_CACHE_ENTRIES: usize = 256;
/// Whole-journal digests kept; a miss rebuilds from the segment `.idx`
/// files and the plaintext files.
const DIGEST_CACHE_ENTRIES: usize = 256;
/// User-message scans of journals with segments sealed before digests
/// recorded them (see [`ConversationStore::user_messages`]).
const USER_MESSAGE_SCAN_ENTRIES: usize = 64;
/// User-message events one turn outline page returns at most.
pub const MAX_USER_MESSAGE_PAGE: usize = 200;
/// Journal file listings kept (see [`ConversationStore::files_locked`]); a
/// miss lists the conversation directory again.
const FILE_LIST_CACHE_ENTRIES: usize = 256;
/// A conversation without appends for this long has its active file sealed
/// by the maintenance task once it holds `history_seal_min_bytes`.
pub(super) const IDLE_SEAL_AFTER: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// Payloads at least this large are sealed and encoded on the blocking
/// pool (still under the conversation lock) instead of an async worker.
const BLOCKING_ENCODE_BYTES: usize = 64 * 1024;

/// A string-keyed LRU. Like the index cache it is only touched under the
/// conversation lock and the mutex is never held across an await. The mutex
/// is shared by every conversation, so `with` closures stay short: large
/// values are stored behind an `Arc` and readers clone the `Arc`, never the
/// value, under the lock.
pub(super) struct LruMap<V>(std::sync::Mutex<LruCache<String, V>>);

impl<V> LruMap<V> {
    fn new(entries: usize) -> Self {
        Self(std::sync::Mutex::new(LruCache::new(
            std::num::NonZeroUsize::new(entries).expect("cache is not empty"),
        )))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LruCache<String, V>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Runs `access` on the entry (marking it recently used).
    pub(super) fn with<R>(&self, key: &str, access: impl FnOnce(&mut V) -> R) -> Option<R> {
        self.lock().get_mut(key).map(access)
    }

    fn insert(&self, key: &str, value: V) {
        self.lock().put(key.to_owned(), value);
    }

    fn remove(&self, key: &str) {
        self.lock().pop(key);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.lock().len()
    }
}

#[derive(Clone)]
pub struct ConversationStore {
    pub(super) root: PathBuf,
    locks: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// Replay indexes, LRU-bounded. Only touched under the conversation
    /// lock and never held across an await.
    indexes: Arc<std::sync::Mutex<LruCache<String, Arc<JournalIndex>>>>,
    tails: Arc<LruMap<JournalTail>>,
    /// Journal file listings, so appends need one `stat` of the active file
    /// instead of a directory listing. Only touched under the conversation
    /// lock; every rewrite of the journal files drops the entry (through
    /// [`Self::index_remove`]) or replaces it.
    file_lists: Arc<LruMap<Vec<JournalFile>>>,
    /// Active files smaller than this are never sealed early (`0`: no
    /// proactive sealing); see [`Self::seal_active_if`].
    seal_min_bytes: Arc<AtomicU64>,
    /// When each conversation was last appended to in this process, for
    /// the idle seal pass; an entry is dropped once the pass handled it.
    last_appends: Arc<DashMap<String, tokio::time::Instant>>,
    /// Optional global event bus used to broadcast lightweight
    /// `conversation.list.updated` notifications when conversations are
    /// created, updated, deleted, scheduled, or change status.
    events: Option<crate::event::EventBus>,
    /// Test hook: journal writes wait on this lock (see
    /// [`Self::hold_journal_writes`]).
    #[cfg(test)]
    journal_write_hold: Arc<std::sync::Mutex<()>>,
    #[cfg(test)]
    journal_writes_started: Arc<std::sync::atomic::AtomicUsize>,
    /// Test hook: the next journal write stores this many bytes of its line
    /// and then fails (see [`Self::fail_next_journal_write`]).
    #[cfg(test)]
    journal_write_fault: Arc<std::sync::Mutex<Option<usize>>>,
    /// Test hook: counts `.idx` reads performed directly by `ensure_digest_locked`
    /// when a segment's digest was not already collected during cold index build.
    #[cfg(test)]
    digest_idx_fallback_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Test hook: when set, `ensure_digest_locked` deterministically evicts the
    /// global 64-entry index LRU after each plaintext page read.
    #[cfg(test)]
    evict_index_each_digest_page: Arc<std::sync::atomic::AtomicBool>,
    /// Test hook: the next status-changing manifest write fails (see
    /// [`Self::fail_next_manifest_write`]).
    #[cfg(test)]
    manifest_write_fault: Arc<std::sync::atomic::AtomicBool>,
    /// Test hook: the next `snapshot.json` write fails (see
    /// [`Self::fail_next_snapshot_write`]).
    #[cfg(test)]
    snapshot_write_fault: Arc<std::sync::atomic::AtomicBool>,
    /// Test hook: counts how many times `persist_manifest_locked` actually
    /// attempted to write/check-write `snapshot.json` (0 on intact warm hits).
    #[cfg(test)]
    snapshot_write_attempts: Arc<std::sync::atomic::AtomicUsize>,
    /// Open streaming-text merge window per conversation. Opened, replaced
    /// and flushed only while the conversation lock is held, so any other
    /// write flushes it first and journal order matches emission order;
    /// fragments join an open window under the map entry's lock alone (see
    /// [`Self::append_delta_and_publish`]).
    pending_deltas: Arc<DashMap<String, StoreDelta>>,
    delta_generation: Arc<AtomicU64>,
    /// Authoritative in-memory manifests. Every writer holds the
    /// conversation lock; loads on a cache miss take it too, so a stale disk
    /// read can never overwrite a newer entry or resurrect a deleted one.
    pub(super) manifests: Arc<DashMap<String, CachedManifest>>,
    /// Per-tenant conversation membership and cached serialized list/ETag
    /// snapshots, calibrated against `self.root` directory mtime.
    list_index: Arc<std::sync::Mutex<ConversationListIndex>>,
    /// Private (RAM-only) conversations; see [`super::ephemeral`].
    pub(super) ephemeral: super::ephemeral::EphemeralTable,
    /// Whole-journal digests (see [`super::digest`]): the merge of every
    /// sealed segment's persisted digest plus the plaintext files paged
    /// through, then folded forward by every append under the conversation
    /// lock. Like the replay index it is a rebuildable cache keyed by the
    /// journal file fingerprint.
    digests: Arc<LruMap<CachedDigest>>,
    /// User-message sequences found by paging through a journal whose
    /// digest cannot list them, keyed by the journal file fingerprint.
    user_message_scans: Arc<LruMap<CachedUserMessages>>,
    /// Decompressed sealed frames shared by every conversation.
    frames: Arc<FrameCache>,
    /// Conversations whose directory went through crash reconciliation
    /// (see [`segment::reconcile_directory`]) in this process.
    reconciled: Arc<DashMap<String, ()>>,
    /// Conversations with a segment build in flight; their build
    /// temporaries are not leftovers.
    pub(super) sealing: Arc<DashMap<String, ()>>,
    /// Conversations with sealed plaintext waiting for conversion.
    pub(super) maintenance: Arc<MaintenanceQueue>,
    /// History encryption keys. Always set in production ([`Self::open`]);
    /// only storage unit tests build a keyless, plaintext store
    /// ([`Self::new`]). See `docs/history-encryption.md` §3.
    pub(super) history: Option<HistoryKeys>,
    /// Test override for the free-space probe (`u64::MAX`: none).
    free_space_override: Arc<AtomicU64>,
    /// In-memory plaintext taps (see [`super::tap`]); each gets the
    /// projection of its conversation's committed events before sealing.
    pub(super) taps: super::tap::LiveTaps,
    /// Crash-injection point for segment commits in tests.
    #[cfg(test)]
    commit_stop: Arc<std::sync::Mutex<Option<CommitStep>>>,
}

use index::*;
#[cfg(test)]
use journal::*;
use listing::*;
use manifests::*;
use recovery::*;
use replay::*;

pub use index::UserMessagePage;
pub use journal::seal_request_snapshot;
pub(super) use journal::{BatchHubs, PlainJournalWriter};
pub use listing::ConversationListSnapshot;
pub(super) use replay::PageBudget;
pub use replay::ReplayDetail;

/// Lightweight metadata fingerprint of `snapshot.json`, used to detect
/// external deletion or modification with a single `stat` (no file reads).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SnapshotStamp {
    pub(super) len: u64,
    pub(super) modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    pub(super) dev: u64,
    #[cfg(unix)]
    pub(super) ino: u64,
}

impl SnapshotStamp {
    pub(super) fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        if !metadata.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
                dev: metadata.dev(),
                ino: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            })
        }
    }

    pub(super) async fn read(path: &Path) -> Option<Self> {
        let metadata = tokio::fs::metadata(path).await.ok()?;
        Self::from_metadata(&metadata)
    }
}

pub(super) struct CachedManifest {
    pub(super) manifest: ConversationManifest,
    /// The entry is newer than `manifest.json`. Only appends that keep the
    /// status set this; see [`ConversationStore::append_locked`].
    pub(super) dirty: bool,
    /// A debounced flush timer is pending for this conversation.
    pub(super) flush_scheduled: bool,
    /// Last snapshot known to be durably written to `snapshot.json`, so
    /// metadata-only manifest writes skip rewriting an unchanged snapshot.
    /// `None` on cold cache load until verified or written in this process.
    pub(super) persisted_snapshot: Option<ConversationSnapshot>,
    /// Lightweight `stat` stamp of `snapshot.json` when `persisted_snapshot`
    /// was last written or verified, so external deletion or modification is
    /// caught without reading the file.
    pub(super) snapshot_stamp: Option<SnapshotStamp>,
    /// `snapshot.json` write failed or needs repair on the next flush.
    pub(super) snapshot_dirty: bool,
}

/// One journal file in sequence order: a sealed `events.NNNNNN.seg`, a
/// sealed plaintext `events.NNNNNN.jsonl`, or the active `events.jsonl`
/// (always last when present). The `(name, bytes, modified)` triple
/// fingerprints it for cache validity.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct JournalFile {
    pub name: String,
    pub bytes: u64,
    pub modified: Option<std::time::SystemTime>,
}

impl JournalFile {
    pub fn is_sealed_segment(&self) -> bool {
        self.name.ends_with(".seg")
    }

    /// Segment number; `None` for the active file.
    pub fn number(&self) -> Option<u64> {
        segment::numbered(&self.name, ".seg").or_else(|| sealed_segment_number(&self.name))
    }
}

#[derive(Clone)]
struct JournalTail {
    /// Name, size and mtime of the journal file the cached last record came
    /// from — the last non-empty file, not necessarily the active one.
    name: String,
    bytes: u64,
    modified: Option<std::time::SystemTime>,
    /// Shared so a cache hit clones the event outside the cache mutex.
    event: Arc<ConversationEvent>,
}

fn blocking_error(error: tokio::task::JoinError) -> AppError {
    AppError::Anyhow(error.into())
}

fn segment_error(conversation_id: &str, number: u64, error: SegmentError) -> AppError {
    match error {
        SegmentError::Io(error) => error.into(),
        SegmentError::Invalid(reason) => AppError::InvalidRequest(format!(
            "conversation {conversation_id} journal segment {number} is unreadable: {reason}"
        )),
    }
}

impl ConversationStore {
    /// The production store: every new record, title and request snapshot
    /// is end-to-end encrypted with `keys` (`docs/history-encryption.md`).
    /// Plaintext history written by older versions stays readable.
    pub async fn open(data_dir: PathBuf, keys: HistoryKeys) -> Result<Self, AppError> {
        Self::build(data_dir, Some(keys)).await
    }

    /// A keyless store that journals plaintext, for storage unit tests only:
    /// production code cannot build one.
    #[cfg(test)]
    pub async fn new(data_dir: PathBuf) -> Result<Self, AppError> {
        Self::build(data_dir, None).await
    }

    async fn build(data_dir: PathBuf, history: Option<HistoryKeys>) -> Result<Self, AppError> {
        let root = data_dir.join("conversations");
        tokio::fs::create_dir_all(&root).await?;
        set_owner_only(&root, true).await?;
        Ok(Self {
            root,
            locks: Arc::new(DashMap::new()),
            indexes: Arc::new(std::sync::Mutex::new(LruCache::new(
                std::num::NonZeroUsize::new(INDEX_CACHE_ENTRIES).expect("index cache is not empty"),
            ))),
            tails: Arc::new(LruMap::new(TAIL_CACHE_ENTRIES)),
            file_lists: Arc::new(LruMap::new(FILE_LIST_CACHE_ENTRIES)),
            seal_min_bytes: Arc::new(AtomicU64::new(
                crate::config::DEFAULT_HISTORY_SEAL_MIN_BYTES,
            )),
            last_appends: Arc::new(DashMap::new()),
            pending_deltas: Arc::new(DashMap::new()),
            delta_generation: Arc::new(AtomicU64::new(0)),
            manifests: Arc::new(DashMap::new()),
            list_index: Arc::new(std::sync::Mutex::new(ConversationListIndex::default())),
            ephemeral: Arc::default(),
            digests: Arc::new(LruMap::new(DIGEST_CACHE_ENTRIES)),
            user_message_scans: Arc::new(LruMap::new(USER_MESSAGE_SCAN_ENTRIES)),
            frames: Arc::new(FrameCache::new(FRAME_CACHE_BYTES)),
            reconciled: Arc::new(DashMap::new()),
            sealing: Arc::new(DashMap::new()),
            maintenance: Arc::new(MaintenanceQueue::default()),
            history,
            events: None,
            free_space_override: Arc::new(AtomicU64::new(u64::MAX)),
            taps: super::tap::LiveTaps::default(),
            #[cfg(test)]
            commit_stop: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(test)]
            journal_write_hold: Arc::default(),
            #[cfg(test)]
            journal_writes_started: Arc::default(),
            #[cfg(test)]
            journal_write_fault: Arc::default(),
            #[cfg(test)]
            digest_idx_fallback_reads: Arc::default(),
            #[cfg(test)]
            evict_index_each_digest_page: Arc::default(),
            #[cfg(test)]
            manifest_write_fault: Arc::default(),
            #[cfg(test)]
            snapshot_write_fault: Arc::default(),
            #[cfg(test)]
            snapshot_write_attempts: Arc::default(),
        })
    }

    fn index_cache(&self) -> std::sync::MutexGuard<'_, LruCache<String, Arc<JournalIndex>>> {
        self.indexes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn index_get<R>(
        &self,
        conversation_id: &str,
        read: impl FnOnce(&JournalIndex) -> R,
    ) -> Option<R> {
        self.index_cache()
            .get(conversation_id)
            .map(|index| read(index))
    }

    fn index_arc(&self, conversation_id: &str) -> Option<Arc<JournalIndex>> {
        self.index_cache().get(conversation_id).cloned()
    }

    fn index_update<R>(
        &self,
        conversation_id: &str,
        update: impl FnOnce(&mut JournalIndex) -> R,
    ) -> Option<R> {
        self.index_cache()
            .get_mut(conversation_id)
            .map(|index| update(Arc::make_mut(index)))
    }

    fn index_put(&self, conversation_id: &str, index: JournalIndex) -> Arc<JournalIndex> {
        let index = Arc::new(index);
        self.index_cache()
            .put(conversation_id.to_owned(), Arc::clone(&index));
        index
    }

    /// Drops the replay index and, with it, the cached file listing: every
    /// path that rewrites journal files forgets the index.
    fn index_remove(&self, conversation_id: &str) {
        self.index_cache().pop(conversation_id);
        self.file_lists.remove(conversation_id);
    }

    /// Active files below `bytes` are not sealed before they reach the
    /// rotation size; `0` turns proactive sealing off
    /// (`history_seal_min_bytes`, `docs/history-encryption.md` §4.1).
    pub fn with_seal_min_bytes(self, bytes: u64) -> Self {
        self.seal_min_bytes.store(bytes, Ordering::Relaxed);
        self
    }

    /// Announces conversation list mutations (`conversation.list.updated`) on
    /// `events` so connected clients refresh promptly without blind polling.
    pub fn with_events(mut self, events: crate::event::EventBus) -> Self {
        self.events = Some(events);
        self
    }

    /// Publishes a lightweight global `conversation.list.updated` frame.
    /// Never carries plaintext titles or message content.
    pub(super) async fn publish_list_updated(
        &self,
        reason: &'static str,
        conversation_id: &str,
        status: Option<super::ConversationStatus>,
        updated_at: Option<Timestamp>,
        deleted: bool,
    ) {
        let Some(events) = &self.events else {
            return;
        };
        let mut payload = serde_json::Map::new();
        payload.insert("reason".to_owned(), Value::String(reason.to_owned()));
        payload.insert(
            "conversationId".to_owned(),
            Value::String(conversation_id.to_owned()),
        );
        if let Some(status) = status {
            if let Ok(value) = serde_json::to_value(status) {
                payload.insert("status".to_owned(), value);
            }
        }
        if let Some(updated_at) = updated_at {
            use crate::time::TimestampExt as _;
            payload.insert(
                "updatedAt".to_owned(),
                Value::String(updated_at.to_rfc3339_z()),
            );
        }
        if deleted {
            payload.insert("deleted".to_owned(), Value::Bool(true));
        }
        events
            .publish(crate::event::EventRecord::new(
                "conversation.list.updated",
                None,
                None,
                None,
                Value::Object(payload),
            ))
            .await;
    }

    /// The proactive seal threshold, `None` when proactive sealing is off.
    fn proactive_seal_min_bytes(&self) -> Option<u64> {
        Some(self.seal_min_bytes.load(Ordering::Relaxed)).filter(|bytes| *bytes > 0)
    }

    /// Give a keyless test store history keys (what [`Self::open`] does).
    #[cfg(test)]
    pub fn with_history_keys(mut self, keys: HistoryKeys) -> Self {
        self.history = Some(keys);
        self
    }

    /// Whether new history is encrypted: always in production, never in a
    /// keyless test store.
    pub fn history_encrypted(&self) -> bool {
        self.history.is_some()
    }

    /// The key behind `requestFingerprint` / `textMac` MACs, for comparing
    /// what earlier records stored (in any mode: records written while
    /// encryption was on keep their MACs). `None` without history keys.
    pub fn fingerprint_key(&self) -> Result<Option<Arc<FingerprintKey>>, AppError> {
        self.history
            .as_ref()
            .map(HistoryKeys::fingerprint)
            .transpose()
    }

    /// The checks [`Self::save_request`] runs before a prompt's turn, for
    /// tests: [`Self::ensure_not_legacy`], then
    /// [`Self::ensure_history_key_locked`] under the conversation lock.
    #[cfg(test)]
    pub async fn ensure_history_writable(&self, conversation_id: &str) -> Result<(), AppError> {
        self.ensure_not_legacy(conversation_id).await?;
        let _guard = self.lock(conversation_id).await;
        self.ensure_history_key_locked(conversation_id).await
    }

    /// New work must be able to encrypt what it writes: this creates (or
    /// confirms) the conversation's current DEK and fails with
    /// `HISTORY_KEY_REQUIRED` when no recipient is left to wrap it for, so a
    /// prompt is refused before its turn starts (§3.2). Turns already
    /// running keep their key; see [`Self::record_key`]. The caller holds
    /// the conversation lock (it is not reentrant: an expiring key's file is
    /// sealed with [`Self::seal_active_if_locked`]) and has already refused
    /// legacy plaintext history with [`Self::ensure_not_legacy`], which
    /// takes the lock itself.
    async fn ensure_history_key_locked(&self, conversation_id: &str) -> Result<(), AppError> {
        let Some(keys) = &self.history else {
            return Ok(());
        };
        // The key below would replace one that expired by age: seal the
        // expiring key's records first (see `append_batch_locked`).
        if let Some(min_bytes) = self.proactive_seal_min_bytes() {
            if keys.deks().active_key_expired(conversation_id).await {
                self.seal_active_if_locked(conversation_id, min_bytes)
                    .await?;
            }
        }
        let owner = self.cached_owner(conversation_id);
        keys.deks()
            .current_key_for(conversation_id, owner.as_deref())
            .await?;
        Ok(())
    }

    /// The owner of a cached manifest: an API key owner adds its own history
    /// recipient to the conversation's keys (see `history_keys::dek`).
    fn cached_owner(&self, conversation_id: &str) -> Option<String> {
        self.manifests
            .get(conversation_id)
            .map(|cached| cached.manifest.owner_id.clone())
    }

    /// Retire the conversation's current DEK for good (see
    /// [`crate::history_keys::DekManager::abandon`]): a record sealed under it
    /// may persist without being committed, and its sequence is about to be
    /// reused. A no-op without history keys or without a key in memory.
    async fn abandon_record_key(&self, conversation_id: &str) {
        if let Some(keys) = &self.history {
            keys.deks().abandon(conversation_id).await;
        }
    }

    /// After a journal write failed: [`append_journal_line`] tried to cut
    /// the partial line off again, but whether it did or not, the sequence
    /// is reused by the next append, so the key it was sealed under is
    /// retired. The cached index, digest and tail are dropped so they are
    /// rebuilt from whatever the file now holds.
    async fn abandon_failed_append(&self, conversation_id: &str) {
        self.abandon_record_key(conversation_id).await;
        self.index_remove(conversation_id);
        self.digests.remove(conversation_id);
        self.tails.remove(conversation_id);
    }

    /// The DEK the next record of `conversation_id` is sealed under and
    /// the fingerprint key; `None` only in a keyless test store. When no new
    /// DEK can be had (every recipient revoked, the keyring unwritable) a
    /// running turn keeps encrypting under the newest DEK still in memory;
    /// with none left the append fails rather than writing plaintext.
    async fn record_key(
        &self,
        conversation_id: &str,
    ) -> Result<Option<(String, Arc<SegmentKey>, Arc<FingerprintKey>)>, AppError> {
        let Some(keys) = &self.history else {
            return Ok(None);
        };
        let owner = self.cached_owner(conversation_id);
        let (kid, key) = match keys
            .deks()
            .current_key_for(conversation_id, owner.as_deref())
            .await
        {
            Ok(current) => current,
            Err(error) => match keys.deks().fallback_key(conversation_id).await {
                Some(previous) => {
                    tracing::error!(
                        conversation_id,
                        error = %error,
                        "no new history key; encrypting under the previous one until the turn ends"
                    );
                    previous
                }
                None => {
                    tracing::error!(
                        conversation_id,
                        error = %error,
                        "no history key is available; refusing to journal plaintext"
                    );
                    return Err(error);
                }
            },
        };
        Ok(Some((kid, key, keys.fingerprint()?)))
    }

    /// `manifest.titleEnc` for `title` (§3.2): stream 2, counter 0, under a
    /// fresh DEK of its own, so a new title never reuses a nonce. `None`
    /// only in a keyless test store.
    async fn seal_title(
        &self,
        conversation_id: &str,
        title: &str,
    ) -> Result<Option<super::model::TitleEnc>, AppError> {
        let Some(keys) = &self.history else {
            return Ok(None);
        };
        let owner = self.cached_owner(conversation_id);
        let (kid, key) = keys
            .deks()
            .fresh_key(conversation_id, owner.as_deref())
            .await?;
        let sealed = history_crypto::seal(
            &key,
            conversation_id,
            ContentStream::EventFull,
            0,
            title.as_bytes(),
        )?;
        Ok(Some(super::model::TitleEnc {
            kid,
            ct: base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, sealed),
        }))
    }

    /// Set (or clear) the manifest title: `titleEnc` with an empty `title`
    /// (plaintext only in a keyless test store).
    pub(super) async fn apply_title(
        &self,
        manifest: &mut ConversationManifest,
        title: Option<String>,
    ) -> Result<(), AppError> {
        manifest.title_enc = None;
        manifest.title = None;
        let Some(title) = title else {
            return Ok(());
        };
        if manifest.ephemeral {
            // Kept in memory only, so there is nothing to seal it against.
            manifest.title = Some(title);
            return Ok(());
        }
        match self.seal_title(&manifest.id, &title).await? {
            Some(sealed) => manifest.title_enc = Some(sealed),
            None => manifest.title = Some(title),
        }
        Ok(())
    }

    pub(super) fn directory(&self, conversation_id: &str) -> Result<PathBuf, AppError> {
        validate_id(conversation_id)?;
        Ok(self.root.join(conversation_id))
    }

    pub(super) async fn lock(&self, conversation_id: &str) -> OwnedMutexGuard<()> {
        // Drop the DashMap shard guard before awaiting the async mutex. Holding
        // it across await can block every executor thread under concurrent writes.
        let lock = self
            .locks
            .entry(conversation_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        lock.lock_owned().await
    }
}

/// Drop the sub-microsecond part v3 records do not store.
pub(super) fn truncate_to_micros(time: Timestamp) -> Timestamp {
    Timestamp::from_microsecond(crate::time::unix_micros(time))
        .ok()
        .unwrap_or(time)
}

async fn remove_if_exists(path: &Path) -> Result<(), AppError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// `events.NNNNNN.jsonl` → its segment number; anything else → `None`.
fn sealed_segment_number(name: &str) -> Option<u64> {
    segment::numbered(name, ".jsonl")
}

/// First valid record sequence in a plaintext journal file, or `None` when the
/// file has no decodable record. Blocking.
fn first_plain_sequence_blocking(path: &Path) -> Option<u64> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(_) => return None,
        }
        let trimmed = trim_ascii(&line);
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(event) = decode_journal_record(trimmed, "") {
            return Some(event.sequence);
        }
    }
}

/// Ordered journal files of a conversation directory: sealed segments
/// (`events.NNNNNN.seg`, or `events.NNNNNN.jsonl` awaiting conversion) by
/// number followed by the active `events.jsonl` when present. Everything
/// else — `.idx` siblings, `events.corrupt.*` backups, manifests,
/// temporaries — is ignored. The list is the journal's identity: any
/// rename, append, conversion or truncation changes it.
///
/// When a `.seg` and a `.jsonl` share the same segment number (for example,
/// legacy shard reuse where `events.000001.jsonl` holds newer sequences after
/// `events.000001.seg`, or a leftover shard beside a `.seg` whose `.idx` is
/// missing), `.seg` sorts before `.jsonl` unless `.jsonl`'s first valid
/// sequence is strictly below the segment's first sequence.
pub(super) async fn journal_files(directory: &Path) -> Result<Vec<JournalFile>, AppError> {
    let mut sealed: Vec<((u64, bool), JournalFile)> = Vec::new();
    let mut active = None;
    let mut plain_numbers = HashSet::new();
    let mut seg_numbers = HashSet::new();
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_active = name == EVENTS_FILE;
        let key = if is_active {
            None
        } else if let Some(number) = sealed_segment_number(&name) {
            Some((number, true))
        } else {
            segment::numbered(&name, ".seg").map(|number| (number, false))
        };
        if !is_active && key.is_none() {
            continue;
        }
        let metadata = entry.metadata().await?;
        if !metadata.is_file() {
            continue;
        }
        let file = JournalFile {
            name,
            bytes: metadata.len(),
            modified: metadata.modified().ok(),
        };
        match key {
            None => active = Some(file),
            Some((number, is_plain)) => {
                if is_plain {
                    plain_numbers.insert(number);
                } else {
                    seg_numbers.insert(number);
                }
                sealed.push(((number, is_plain), file));
            }
        }
    }
    // Only perform boundary inspection when a segment number actually has both
    // `.seg` and `.jsonl` present on disk.
    let colliding: Vec<u64> = seg_numbers.intersection(&plain_numbers).copied().collect();
    if !colliding.is_empty() {
        let dir = directory.to_owned();
        let plain_before_seg: HashSet<u64> = tokio::task::spawn_blocking(move || {
            let mut before = HashSet::new();
            for number in colliding {
                let plain_path = dir.join(format!("events.{number:06}.jsonl"));
                if let (Some(plain_first), Some((seg_first, _))) = (
                    first_plain_sequence_blocking(&plain_path),
                    segment::segment_sequence_range(&dir, number),
                ) {
                    if plain_first < seg_first {
                        before.insert(number);
                    }
                }
            }
            before
        })
        .await
        .map_err(blocking_error)?;
        if !plain_before_seg.is_empty() {
            for ((number, is_plain), _) in &mut sealed {
                if plain_before_seg.contains(number) {
                    *is_plain = !*is_plain;
                }
            }
        }
    }
    sealed.sort_by_key(|(key, _)| *key);
    let mut files: Vec<JournalFile> = sealed.into_iter().map(|(_, file)| file).collect();
    files.extend(active);
    Ok(files)
}

/// Whether `files` (a cached [`journal_files`] listing) still describes the
/// active file: one `stat` instead of a directory listing. Sealed files
/// only change through this store, which drops or replaces the cached
/// listing whenever it touches them.
async fn active_file_matches(directory: &Path, files: &[JournalFile]) -> bool {
    let cached = files.last().filter(|file| file.name == EVENTS_FILE);
    match tokio::fs::metadata(directory.join(EVENTS_FILE)).await {
        Ok(metadata) => cached.is_some_and(|file| {
            metadata.is_file()
                && file.bytes == metadata.len()
                && file.modified == metadata.modified().ok()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => cached.is_none(),
        Err(_) => false,
    }
}

/// Seal the active `events.jsonl` under the next segment number and create
/// a fresh empty active file. `terminated` reports whether the active file
/// ends with a newline; a torn final record is terminated before sealing so
/// no record ever straddles a file boundary. Returns the sealed file and,
/// when it could be fully set up, the fresh active one; without it the next
/// append creates `events.jsonl` (permissions and directory sync included).
/// An error means the active file was not renamed, though it may have been
/// terminated. Callers hold the conversation lock.
async fn rotate_journal(
    directory: &Path,
    files: &[JournalFile],
    terminated: bool,
) -> Result<(JournalFile, Option<JournalFile>), AppError> {
    let active_path = directory.join(EVENTS_FILE);
    if !terminated {
        terminate_journal(&active_path).await?;
    }
    let seg_numbers: Vec<u64> = files
        .iter()
        .filter(|file| file.is_sealed_segment())
        .filter_map(JournalFile::number)
        .collect();
    let max_from_files = files
        .iter()
        .filter_map(JournalFile::number)
        .max()
        .unwrap_or(0);
    // Sealed segments may have merged multiple plaintext shards (e.g.
    // `events.000001.jsonl` + `events.000002.jsonl` -> `events.000001.seg`).
    // Account for consumed source numbers in existing `.idx` files so the next
    // rotation never reuses a filename listed in an earlier segment's `sources`.
    let max_from_sources = if seg_numbers.is_empty() {
        0
    } else {
        let dir = directory.to_owned();
        tokio::task::spawn_blocking(move || {
            seg_numbers
                .into_iter()
                .filter_map(|number| segment::index_max_source_number(&dir, number))
                .max()
                .unwrap_or(0)
        })
        .await
        .map_err(blocking_error)?
    };
    let next = max_from_files.max(max_from_sources) + 1;
    let sealed_name = format!("events.{next:06}.jsonl");
    let sealed_path = directory.join(&sealed_name);
    // Taken before the rename, which keeps size and mtime, so nothing after
    // it can fail the rotation.
    let sealed_metadata = tokio::fs::metadata(&active_path).await?;
    tokio::fs::rename(&active_path, &sealed_path).await?;
    let sealed = JournalFile {
        name: sealed_name,
        bytes: sealed_metadata.len(),
        modified: sealed_metadata.modified().ok(),
    };
    // A crash (or an error) between the rename and the end of this setup
    // leaves the journal ending in a sealed file or an unsynced fresh one;
    // the next append (re)creates `events.jsonl` and syncs the directory.
    let fresh = async {
        let fresh = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&active_path)
            .await?;
        fresh.sync_all().await?;
        drop(fresh);
        set_owner_only(&active_path, false).await?;
        sync_directory(directory).await?;
        let metadata = tokio::fs::metadata(&active_path).await?;
        Ok::<_, AppError>(JournalFile {
            name: EVENTS_FILE.to_owned(),
            bytes: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
    .await;
    let fresh = match fresh {
        Ok(fresh) => Some(fresh),
        Err(error) => {
            tracing::warn!(
                directory = %directory.display(),
                error = %error,
                "sealed the active conversation journal but could not set up its successor; the next append creates it"
            );
            None
        }
    };
    Ok((sealed, fresh))
}

pub(super) fn validate_id(id: &str) -> Result<(), AppError> {
    match Uuid::parse_str(id) {
        Ok(parsed) if parsed.get_version_num() == 4 => Ok(()),
        _ => Err(AppError::InvalidRequest(
            "conversation id must be a UUID v4".to_owned(),
        )),
    }
}

fn validate_manifest(manifest: &ConversationManifest, expected_id: &str) -> Result<(), AppError> {
    if manifest.schema_version != CONVERSATION_SCHEMA_VERSION {
        return Err(AppError::InvalidRequest(format!(
            "conversation schema version {} is not supported",
            manifest.schema_version
        )));
    }
    if manifest.id != expected_id {
        return Err(AppError::InvalidRequest(
            "conversation manifest id does not match its directory".to_owned(),
        ));
    }
    if manifest.owner_id.trim().is_empty() || manifest.owner_id.len() > 256 {
        return Err(AppError::InvalidRequest(
            "conversation owner id is invalid".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn validate_event(
    event: &ConversationEvent,
    conversation_id: &str,
    expected_sequence: u64,
) -> Result<(), AppError> {
    if event.schema_version != CONVERSATION_SCHEMA_VERSION
        || event.conversation_id != conversation_id
        || event.sequence != expected_sequence
    {
        return Err(AppError::InvalidRequest(format!(
            "conversation {conversation_id} journal continuity check failed at sequence {expected_sequence}"
        )));
    }
    if matches!(
        event.event_type.as_str(),
        JOURNAL_RECORD_LOST_EVENT | JOURNAL_COMPACTED_EVENT
    ) {
        return Ok(());
    }
    validate_event_type(&event.event_type)
}

fn validate_event_type(event_type: &str) -> Result<(), AppError> {
    // `journal.` is the store's internal namespace: markers it writes itself
    // (record-loss placeholders, compaction markers) must not be appendable.
    let valid = !event_type.is_empty()
        && event_type.len() <= 96
        && !event_type.starts_with("journal.")
        && event_type.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        });
    if valid {
        Ok(())
    } else {
        Err(AppError::InvalidRequest(
            "conversation event type is invalid".to_owned(),
        ))
    }
}

async fn read_json<T: DeserializeOwned>(path: &Path, label: &str) -> Result<T, AppError> {
    match tokio::fs::read(path).await {
        Ok(raw) => serde_json::from_slice(&raw)
            .map_err(|error| AppError::InvalidRequest(format!("invalid {label}: {error}"))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(AppError::NotFound(format!("{label} at {}", path.display())))
        }
        Err(error) => Err(error.into()),
    }
}

/// Replace `path` atomically. The parent directory must already exist, so a
/// late manifest flush can never resurrect a deleted conversation directory.
async fn write_atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<(), AppError> {
    if path.parent().is_none() {
        return Err(AppError::InvalidRequest(
            "persisted file has no parent".to_owned(),
        ));
    }
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    crate::secure_fs::write_owner_only_atomic_async(
        path,
        bytes,
        crate::secure_fs::ParentDir::MustExist,
    )
    .await?;
    Ok(())
}

/// Replace `path` atomically (and sync its parent directory) only when `path`
/// is missing, not owner-only, or holds different bytes. Returns whether it
/// wrote. The parent directory must already exist.
async fn write_atomic_json_if_changed<T: Serialize>(
    path: &Path,
    value: &T,
) -> Result<bool, AppError> {
    let Some(parent) = path.parent().map(Path::to_path_buf) else {
        return Err(AppError::InvalidRequest(
            "persisted file has no parent".to_owned(),
        ));
    };
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    let path = path.to_owned();
    let wrote = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        let wrote = crate::secure_fs::write_owner_only_atomic_if_changed(&path, &bytes)?;
        if wrote {
            crate::secure_fs::sync_directory(&parent)?;
        }
        Ok(wrote)
    })
    .await
    .map_err(blocking_error)??;
    Ok(wrote)
}

/// Keep the sealed frames a fork's copied records refer to in its
/// [`COPIED_FRAMES_DIR`].
/// The frame ids (`$enc.fr.s` and `.f`) a sealed record refers to.
fn referenced_frames(encrypted: &serde_json::Map<String, Value>) -> impl Iterator<Item = &str> {
    let reference = encrypted.get("fr");
    ["s", "f"]
        .into_iter()
        .filter_map(move |field| reference?.get(field)?.as_str())
}

async fn write_copied_frames(
    directory: &Path,
    frames: &serde_json::Map<String, Value>,
) -> Result<(), AppError> {
    if frames.is_empty() {
        return Ok(());
    }
    let target = directory.join(COPIED_FRAMES_DIR);
    tokio::fs::create_dir_all(&target).await?;
    set_owner_only(&target, true).await?;
    for (id, frame) in frames {
        if !valid_frame_id(id) {
            return Err(AppError::InvalidRequest(format!(
                "invalid history frame id {id}"
            )));
        }
        write_atomic_json(&target.join(format!("{id}.json")), frame).await?;
    }
    Ok(())
}

async fn sync_directory(path: &Path) -> Result<(), AppError> {
    #[cfg(unix)]
    {
        tokio::fs::File::open(path).await?.sync_all().await?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

async fn set_owner_only(path: &Path, directory: bool) -> Result<(), AppError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if directory { 0o700 } else { 0o600 };
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await?;
    }
    #[cfg(not(unix))]
    let _ = (path, directory);
    Ok(())
}

/// Sum of the regular file sizes under `root`, without following symbolic
/// links. Entries removed while the walk runs are skipped; a missing `root`
/// is an error.
fn directory_bytes(root: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    let mut first = true;
    while let Some(directory) = pending.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if !first && error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        first = false;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            // `DirEntry::metadata` does not traverse symbolic links.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
#[path = "store_v3_tests.rs"]
mod v3_tests;

#[cfg(test)]
#[path = "store_v3_bench.rs"]
mod v3_bench;

#[cfg(test)]
#[path = "store_e2e_tests.rs"]
mod e2e_tests;

#[cfg(test)]
mod tests;
