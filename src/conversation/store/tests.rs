use std::fs;
use std::time::Duration;

use serde_json::json;
use tokio::io::AsyncWriteExt;

use super::*;
use crate::conversation::{ConversationStatus, ProviderKind};

impl ConversationStore {
    /// A copy of the cached replay index; panics when none is cached.
    fn test_index(&self, conversation_id: &str) -> JournalIndex {
        self.index_get(conversation_id, Clone::clone)
            .expect("replay index is cached")
    }
}

#[tokio::test]
#[ignore = "opt-in 1k/10k journal replay performance measurement"]
async fn measure_journal_replay_1k_and_10k() {
    for count in [1_000u64, 10_000] {
        let root = temp_dir("todex-replay-measurement");
        let store = ConversationStore::new(root.clone()).await.unwrap();
        let manifest = ConversationManifest::new(ProviderKind::Codex, root.clone(), None, None);
        let history = (1..=count)
            .map(|sequence| {
                ConversationEvent::new(
                    &manifest.id,
                    sequence,
                    "message.delta",
                    json!({ "turnId": "t", "content": "representative delta ".repeat(24) }),
                )
            })
            .collect();
        store
            .create_with_history(manifest.clone(), history, None, None)
            .await
            .unwrap();
        // The previous replay algorithm reparsed the complete journal for every page.
        let baseline_start = std::time::Instant::now();
        let mut baseline_first_page = std::time::Duration::ZERO;
        let mut restored = 0;
        for cursor in (0..count as usize).step_by(200) {
            restored += store
                .complete_history(&manifest.id)
                .await
                .unwrap()
                .into_iter()
                .skip(cursor)
                .take(200)
                .count();
            if cursor == 0 {
                baseline_first_page = baseline_start.elapsed();
            }
        }
        assert_eq!(restored, count as usize);
        let baseline = baseline_start.elapsed();
        store.index_cache().clear();
        let cold_start = std::time::Instant::now();
        let mut cold_first_page = std::time::Duration::ZERO;
        let mut cursor = 0;
        loop {
            let page = store.replay(&manifest.id, cursor, 200).await.unwrap();
            if cursor == 0 {
                cold_first_page = cold_start.elapsed();
            }
            cursor = page.next_sequence;
            if !page.has_more {
                break;
            }
        }
        assert_eq!(cursor, count);
        let cold = cold_start.elapsed();
        let warm_start = std::time::Instant::now();
        let mut cursor = 0;
        loop {
            let page = store.replay(&manifest.id, cursor, 200).await.unwrap();
            cursor = page.next_sequence;
            if !page.has_more {
                break;
            }
        }
        assert_eq!(cursor, count);
        let warm = warm_start.elapsed();
        let offset_capacity_bytes = {
            let index = store.test_index(&manifest.id);
            index.total() * std::mem::size_of::<(u64, u64)>()
        };
        // Measure durable append queueing while the same journal is repeatedly replayed.
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_done = done.clone();
        let reader_store = store.clone();
        let reader_id = manifest.id.clone();
        let reader = tokio::spawn(async move {
            let mut cursor = 0;
            loop {
                let page = reader_store.replay(&reader_id, cursor, 200).await.unwrap();
                cursor = page.next_sequence;
                if cursor >= count {
                    if reader_done.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    cursor = 0;
                }
            }
        });
        let mut append_ms = Vec::new();
        for index in 0..20 {
            let start = std::time::Instant::now();
            store
                .append(&manifest.id, "fixture.append", json!({ "index": index }))
                .await
                .unwrap();
            append_ms.push(start.elapsed().as_secs_f64() * 1000.);
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        reader.await.unwrap();
        append_ms.sort_by(f64::total_cmp);
        eprintln!("replay_measurement events={count} page=200 baseline_full_scan_ms={:.2} indexed_cold_ms={:.2} indexed_warm_ms={:.2} baseline_first_page_ms={:.2} indexed_first_page_ms={:.2} concurrent_append_samples=20 append_p50_ms={:.2} append_p95_ms={:.2} append_max_ms={:.2} index_offset_capacity_bytes={offset_capacity_bytes}", baseline.as_secs_f64()*1000., cold.as_secs_f64()*1000., warm.as_secs_f64()*1000., baseline_first_page.as_secs_f64()*1000., cold_first_page.as_secs_f64()*1000., append_ms[9], append_ms[18], append_ms[19]);
        fs::remove_dir_all(root).unwrap();
    }
}

/// Cold first read after a daemon restart: a fresh store has no offset
/// index, so the first tail page pays for building it. Run with
/// `cargo test --release --locked -- --ignored measure_cold_first_page --nocapture`.
#[tokio::test]
#[ignore = "opt-in 10k/100k cold first-page latency measurement"]
async fn measure_cold_first_page_10k_and_100k() {
    for count in [10_000u64, 100_000] {
        let root = temp_dir("todex-cold-first-page");
        let store = ConversationStore::new(root.clone()).await.unwrap();
        let manifest = ConversationManifest::new(ProviderKind::Codex, root.clone(), None, None);
        let history = (1..=count)
            .map(|sequence| {
                ConversationEvent::new(
                    &manifest.id,
                    sequence,
                    "message.delta",
                    json!({ "turnId": "t", "content": "representative delta ".repeat(12) }),
                )
            })
            .collect();
        store
            .create_with_history(manifest.clone(), history, None, None)
            .await
            .unwrap();
        let journal_bytes = fs::metadata(
            root.join("conversations")
                .join(&manifest.id)
                .join(EVENTS_FILE),
        )
        .unwrap()
        .len();
        let mut tail_ms = Vec::new();
        let mut head_ms = Vec::new();
        for _ in 0..5 {
            // A new store instance has no cached index, like a restarted daemon.
            let cold = ConversationStore::new(root.clone()).await.unwrap();
            let start = std::time::Instant::now();
            let page = cold
                .replay_before(&manifest.id, u64::MAX, 50)
                .await
                .unwrap();
            tail_ms.push(start.elapsed().as_secs_f64() * 1000.);
            assert_eq!(page.events.last().unwrap().sequence, count);
            let cold = ConversationStore::new(root.clone()).await.unwrap();
            let start = std::time::Instant::now();
            let page = cold.replay(&manifest.id, 0, 200).await.unwrap();
            head_ms.push(start.elapsed().as_secs_f64() * 1000.);
            assert_eq!(page.events.len(), 200);
        }
        tail_ms.sort_by(f64::total_cmp);
        head_ms.sort_by(f64::total_cmp);
        // Daemon startup runs full recovery per conversation before
        // readiness, which leaves a validated index behind.
        let recovered = ConversationStore::new(root.clone()).await.unwrap();
        let start = std::time::Instant::now();
        recovered.recover_with_history(&manifest.id).await.unwrap();
        let recovery_ms = start.elapsed().as_secs_f64() * 1000.;
        let start = std::time::Instant::now();
        recovered
            .replay_before(&manifest.id, u64::MAX, 50)
            .await
            .unwrap();
        let after_recovery_tail_ms = start.elapsed().as_secs_f64() * 1000.;
        eprintln!(
            "cold_first_page events={count} journal_bytes={journal_bytes} runs=5 tail_page50_median_ms={:.2} tail_page50_min_ms={:.2} head_page200_median_ms={:.2} head_page200_min_ms={:.2} startup_recovery_ms={recovery_ms:.2} tail_page50_after_recovery_ms={after_recovery_tail_ms:.2}",
            tail_ms[2], tail_ms[0], head_ms[2], head_ms[0]
        );
        fs::remove_dir_all(root).unwrap();
    }
}

/// Per-append durable latency on a quiet conversation. Run with
/// `cargo test --release --locked -- --ignored measure_append_latency --nocapture`.
#[tokio::test]
#[ignore = "opt-in append latency measurement"]
async fn measure_append_latency_200() {
    let root = temp_dir("todex-append-latency");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    store
        .append(&conversation.id, "turn.started", json!({ "turnId": "t" }))
        .await
        .unwrap();
    let mut append_ms = Vec::with_capacity(200);
    for index in 0..200 {
        let start = std::time::Instant::now();
        store
            .append(
                &conversation.id,
                "message.delta",
                json!({ "turnId": "t", "index": index, "delta": "representative delta ".repeat(8) }),
            )
            .await
            .unwrap();
        append_ms.push(start.elapsed().as_secs_f64() * 1000.);
    }
    append_ms.sort_by(f64::total_cmp);
    eprintln!(
        "append_latency samples=200 p50_ms={:.2} p95_ms={:.2} max_ms={:.2}",
        append_ms[99], append_ms[189], append_ms[199]
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn live_and_recovered_status_preserve_approval_and_interruption_semantics() {
    let root = temp_dir("todex-status-contract");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    store
        .append(
            &conversation.id,
            "codex.turn.started",
            json!({ "turnId": "t" }),
        )
        .await
        .unwrap();
    store
        .append(
            &conversation.id,
            "permission.requested",
            json!({ "permissionId": "p" }),
        )
        .await
        .unwrap();
    assert_eq!(
        store.get(&conversation.id).await.unwrap().status,
        ConversationStatus::WaitingPermission
    );
    store
        .append(
            &conversation.id,
            "permission.resolved",
            json!({ "permissionId": "p" }),
        )
        .await
        .unwrap();
    store
        .append(
            &conversation.id,
            "message.completed",
            json!({ "role": "assistant" }),
        )
        .await
        .unwrap();
    assert_eq!(
        store.get(&conversation.id).await.unwrap().status,
        ConversationStatus::Running
    );
    for activity in [
        "compaction.started",
        "compaction.completed",
        "compaction.failed",
    ] {
        store
            .append(
                &conversation.id,
                activity,
                json!({ "turnId": "t", "source": "provider" }),
            )
            .await
            .unwrap();
        assert_eq!(
            store.get(&conversation.id).await.unwrap().status,
            ConversationStatus::Running
        );
    }
    store
        .append(
            &conversation.id,
            "conversation.interrupted",
            json!({ "reason": "daemon_restarted" }),
        )
        .await
        .unwrap();
    assert_eq!(
        store.get(&conversation.id).await.unwrap().status,
        ConversationStatus::Interrupted
    );
    assert_eq!(
        store.recover(&conversation.id).await.unwrap().status,
        ConversationStatus::Interrupted
    );
    // Repair a journal record created by the older lossy canonical mapping.
    let path = root
        .join("conversations")
        .join(&conversation.id)
        .join(EVENTS_FILE);
    let original = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        original.replace(
            "\"normalizedType\":\"conversation.interrupted\"",
            "\"normalizedType\":\"turn.cancelled\"",
        ),
    )
    .unwrap();
    assert_eq!(
        store.recover(&conversation.id).await.unwrap().status,
        ConversationStatus::Interrupted
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn recovery_returns_validated_history_and_repaired_manifest() {
    let root = temp_dir("todex-recovery-history");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    store
        .append(&manifest.id, "codex.turn.started", json!({ "turnId": "t" }))
        .await
        .unwrap();
    store
        .append(
            &manifest.id,
            "permission.requested",
            json!({ "permissionId": "p" }),
        )
        .await
        .unwrap();
    let (recovered, history) = store.recover_with_history(&manifest.id).await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].event_type, "codex.turn.started");
    assert_eq!(history[1].sequence, 2);
    assert_eq!(recovered.last_sequence, 2);
    assert_eq!(recovered.status, ConversationStatus::Interrupted);
    assert_eq!(
        store.get(&manifest.id).await.unwrap().status,
        ConversationStatus::Interrupted
    );
    assert_eq!(store.recover(&manifest.id).await.unwrap().last_sequence, 2);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_durable_publish_is_contiguous() {
    let root = temp_dir("todex-publish-order");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    let hub = ConversationEventHub::default();
    let mut receiver = hub.subscribe(&conversation.id);
    let barrier = Arc::new(tokio::sync::Barrier::new(24));
    let mut tasks = Vec::new();
    for _ in 0..24 {
        let (store, hub, id, barrier) = (
            store.clone(),
            hub.clone(),
            conversation.id.clone(),
            barrier.clone(),
        );
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            store
                .append_and_publish(&id, "fixture.delta", json!({}), &hub)
                .await
                .unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    for expected in 1..=24 {
        let received = receiver.recv().await.unwrap();
        assert_eq!(received.sequence, expected);
        assert!(store.get(&conversation.id).await.unwrap().last_sequence >= received.sequence);
    }
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn seeded_history_and_indexed_pages_are_complete_and_rebuildable() {
    let root = temp_dir("todex-indexed-history");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = ConversationManifest::new(ProviderKind::Codex, root.clone(), None, None);
    let events = (1..=1201).map(|sequence| ConversationEvent::new(&conversation.id, sequence,
        "message.created", json!({ "role": "user", "content": format!("message-{sequence}"), "turnId": format!("t-{sequence}") }))).collect();
    let mut native = ProviderState::new(ProviderKind::Codex);
    native.native_session_id = Some("native-fork".to_owned());
    let snapshot = json!({ "turnId": "t-1201", "request": { "text": "last" } });
    store
        .create_with_history(
            conversation.clone(),
            events,
            Some(native),
            Some(snapshot.clone()),
        )
        .await
        .unwrap();
    let first = store.replay(&conversation.id, 0, usize::MAX).await.unwrap();
    assert_eq!(first.events.len(), 1000);
    assert!(first.has_more);
    let last = store
        .replay(&conversation.id, first.next_sequence, 1000)
        .await
        .unwrap();
    assert_eq!(last.events.len(), 201);
    assert!(!last.has_more);
    assert_eq!(
        store
            .last_user_message(&conversation.id)
            .await
            .unwrap()
            .unwrap()
            .sequence,
        1201
    );
    assert_eq!(
        store
            .complete_history(&conversation.id)
            .await
            .unwrap()
            .len(),
        1201
    );
    assert_eq!(
        store.last_request(&conversation.id).await.unwrap(),
        Some(snapshot)
    );
    assert_eq!(
        store
            .provider_state(&conversation.id)
            .await
            .unwrap()
            .native_session_id
            .as_deref(),
        Some("native-fork")
    );
    store
        .append(&conversation.id, "turn.completed", json!({}))
        .await
        .unwrap();
    assert_eq!(
        store
            .replay(&conversation.id, 1201, 1000)
            .await
            .unwrap()
            .events[0]
            .sequence,
        1202
    );
    assert_eq!(store.test_index(&conversation.id).total(), 1202);
    store.index_cache().clear();
    assert_eq!(
        store
            .replay(&conversation.id, 1199, 1000)
            .await
            .unwrap()
            .events
            .len(),
        3
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn replay_before_pages_backward_from_an_inclusive_cursor() {
    let root = temp_dir("todex-replay-before");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = ConversationManifest::new(ProviderKind::Codex, root.clone(), None, None);
    let events = (1..=50)
        .map(|sequence| {
            ConversationEvent::new(
                &conversation.id,
                sequence,
                "message.created",
                json!({ "role": "user", "content": format!("message-{sequence}") }),
            )
        })
        .collect();
    store
        .create_with_history(conversation.clone(), events, None, None)
        .await
        .unwrap();

    // A full tail page ends exactly at the inclusive cursor.
    let tail = store.replay_before(&conversation.id, 50, 20).await.unwrap();
    assert_eq!(tail.events.len(), 20);
    assert_eq!(tail.events[0].sequence, 31);
    assert_eq!(tail.events[19].sequence, 50);
    assert_eq!(tail.next_sequence, 50);
    assert!(tail.has_more);

    // The next page continues with no overlap or gap.
    let middle = store
        .replay_before(&conversation.id, tail.events[0].sequence - 1, 20)
        .await
        .unwrap();
    assert_eq!(middle.events.len(), 20);
    assert_eq!(middle.events[0].sequence, 11);
    assert_eq!(middle.events[19].sequence, 30);
    assert!(middle.has_more);

    // A short first page reports exhaustion.
    let head = store.replay_before(&conversation.id, 10, 20).await.unwrap();
    assert_eq!(head.events.len(), 10);
    assert_eq!(head.events[0].sequence, 1);
    assert!(!head.has_more);

    // Cursors past the end clamp to the journal; empty ranges stay empty.
    let clamped = store
        .replay_before(&conversation.id, 10_000, 5)
        .await
        .unwrap();
    assert_eq!(clamped.events[0].sequence, 46);
    let empty = store.replay_before(&conversation.id, 0, 5).await.unwrap();
    assert!(empty.events.is_empty());
    assert!(!empty.has_more);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn replay_pages_stop_at_the_byte_budget_in_both_directions() {
    let root = temp_dir("todex-replay-byte-budget");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = ConversationManifest::new(ProviderKind::Codex, root.clone(), None, None);
    let bulk = "x".repeat(1000 * 1024);
    let events = (1..=20)
        .map(|sequence| {
            ConversationEvent::new(
                &conversation.id,
                sequence,
                "tool.completed",
                json!({ "output": bulk, "index": sequence }),
            )
        })
        .collect();
    store
        .create_with_history(conversation.clone(), events, None, None)
        .await
        .unwrap();
    let id = conversation.id;
    let page_bytes = |replay: &ConversationReplay| {
        replay
            .events
            .iter()
            .map(|event| serde_json::to_vec(event).unwrap().len() as u64)
            .sum::<u64>()
    };

    let mut forward = Vec::new();
    let mut cursor = 0;
    let mut pages = 0;
    loop {
        let page = store.replay(&id, cursor, 1000).await.unwrap();
        pages += 1;
        assert!(!page.events.is_empty());
        assert!(page_bytes(&page) <= MAX_REPLAY_PAGE_BYTES);
        assert_eq!(page.from_sequence, cursor);
        assert_eq!(page.next_sequence, page.events.last().unwrap().sequence);
        forward.extend(sequences(&page));
        cursor = page.next_sequence;
        if !page.has_more {
            break;
        }
    }
    assert_eq!(forward, (1..=20).collect::<Vec<_>>());
    assert_eq!(pages, 3, "8 + 8 + 4 records of ~1 MiB");

    let mut backward = Vec::new();
    let mut before = u64::MAX;
    let mut pages = 0;
    loop {
        let page = store.replay_before(&id, before, 1000).await.unwrap();
        pages += 1;
        assert!(!page.events.is_empty());
        assert!(page_bytes(&page) <= MAX_REPLAY_PAGE_BYTES);
        let first = page.events[0].sequence;
        assert_eq!(page.from_sequence, first - 1);
        assert_eq!(page.has_more, first > 1);
        assert_eq!(page.next_sequence, page.events.last().unwrap().sequence);
        let mut chunk = sequences(&page);
        chunk.extend(backward);
        backward = chunk;
        if !page.has_more {
            break;
        }
        before = page.from_sequence;
    }
    assert_eq!(backward, (1..=20).collect::<Vec<_>>());
    assert_eq!(pages, 3);

    // The record limit still applies below the byte budget.
    let small = store.replay(&id, 4, 2).await.unwrap();
    assert_eq!(sequences(&small), vec![5, 6]);
    assert!(small.has_more);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn page_budget_keeps_one_record_even_above_the_budget() {
    let mut budget = PageBudget::new(10);
    assert!(budget.admit(100));
    assert!(!budget.admit(1));
    let mut budget = PageBudget::new(300);
    assert!(budget.admit(100) && budget.admit(200));
    assert!(!budget.admit(50));
    let mut budget = PageBudget::new(0);
    assert!(budget.admit(0) && budget.admit(0));
}

/// Seeds `count` events; the returned store has no replay index yet.
async fn seed_journal(prefix: &str, count: u64) -> (PathBuf, String, PathBuf) {
    let root = temp_dir(prefix);
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = ConversationManifest::new(ProviderKind::Codex, root.clone(), None, None);
    let events = (1..=count)
        .map(|sequence| {
            ConversationEvent::new(
                &conversation.id,
                sequence,
                "message.created",
                json!({ "role": "user", "content": format!("message-{sequence}") }),
            )
        })
        .collect();
    store
        .create_with_history(conversation.clone(), events, None, None)
        .await
        .unwrap();
    let path = root
        .join("conversations")
        .join(&conversation.id)
        .join(EVENTS_FILE);
    (root, conversation.id, path)
}

fn sequences(replay: &ConversationReplay) -> Vec<u64> {
    replay.events.iter().map(|event| event.sequence).collect()
}

/// A caller that gives up on an append while its journal write runs
/// must not let the next append reuse the sequence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
// The held guard is the point: it parks the journal write.
#[allow(clippy::await_holding_lock)]
async fn a_dropped_append_still_finishes_before_the_next_one() {
    let (root, id, _) = seed_journal("todex-dropped-append", 3).await;
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let hold = store.hold_journal_writes();
    let started = store.journal_writes_started();
    let mut first = Box::pin(store.append(&id, "turn.completed", json!({"n": 1})));
    // Drive the append until its journal write is under way, then drop
    // the caller.
    tokio::time::timeout(Duration::from_secs(10), async {
        while store.journal_writes_started() == started {
            tokio::select! {
                biased;
                _ = &mut first => panic!("the write is held"),
                () = tokio::time::sleep(Duration::from_millis(1)) => {}
            }
        }
    })
    .await
    .expect("the journal write started");
    drop(first);
    let second = tokio::spawn({
        let store = store.clone();
        let id = id.clone();
        async move { store.append(&id, "turn.completed", json!({"n": 2})).await }
    });
    // Give the second append time to reach the lock (or, if the lock
    // were already free, to read the tail).
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(hold);
    let second = second.await.unwrap().unwrap();
    assert_eq!(second.sequence, 5);
    let replay = store.replay(&id, 0, 100).await.unwrap();
    assert_eq!(sequences(&replay), vec![1, 2, 3, 4, 5]);
    assert_eq!(replay.events[3].payload["n"], 1);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn cold_index_on_a_clean_journal_skips_full_validation() {
    let (root, id, _) = seed_journal("todex-cold-index-fast", 120).await;
    // A fresh store, like a restarted daemon, starts without an index.
    let store = ConversationStore::new(root.clone()).await.unwrap();

    let tail = store.replay_before(&id, u64::MAX, 20).await.unwrap();
    assert_eq!(sequences(&tail), (101..=120).collect::<Vec<_>>());
    assert!(tail.has_more);
    {
        let index = store.test_index(&id);
        assert!(
            !index.fully_validated,
            "clean journal must use the fast scan"
        );
        assert_eq!(index.total(), 120);
    }
    assert_eq!(store.tails.with(&id, |tail| tail.event.sequence), Some(120));

    let before = store.replay_before(&id, 50, 20).await.unwrap();
    assert_eq!(sequences(&before), (31..=50).collect::<Vec<_>>());
    assert!(before.has_more);
    let head = store.replay(&id, 0, 10).await.unwrap();
    assert_eq!(sequences(&head), (1..=10).collect::<Vec<_>>());
    assert!(head.has_more);
    assert_eq!(head.events[4].payload["content"], "message-5");

    // Appends extend the fast index in place instead of rebuilding it.
    let appended = store
        .append(&id, "turn.completed", json!({}))
        .await
        .unwrap();
    assert_eq!(appended.sequence, 121);
    {
        let index = store.test_index(&id);
        assert!(!index.fully_validated);
        assert_eq!(index.total(), 121);
    }
    let newest = store.replay_before(&id, u64::MAX, 2).await.unwrap();
    assert_eq!(sequences(&newest), vec![120, 121]);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn cold_index_falls_back_to_full_recovery_for_a_torn_tail() {
    let (root, id, path) = seed_journal("todex-cold-index-torn", 30).await;
    let clean = fs::read(&path).unwrap();
    let mut torn = clean.clone();
    torn.extend_from_slice(b"{\"schemaVersion\":2,\"sequence\":31");
    fs::write(&path, &torn).unwrap();
    let store = ConversationStore::new(root.clone()).await.unwrap();

    let tail = store.replay_before(&id, u64::MAX, 10).await.unwrap();
    assert_eq!(sequences(&tail), (21..=30).collect::<Vec<_>>());
    assert!(store.test_index(&id).fully_validated);
    // The torn record is quarantined and the journal cut back to its last
    // complete record, as the full scan always did.
    assert_eq!(fs::read(&path).unwrap(), clean);
    let quarantined = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("events.corrupt.")
        });
    assert!(quarantined);
    let appended = store
        .append(&id, "turn.completed", json!({}))
        .await
        .unwrap();
    assert_eq!(appended.sequence, 31);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn cold_index_falls_back_when_sequence_disagrees_with_line_count() {
    let (root, id, path) = seed_journal("todex-cold-index-mismatch", 10).await;
    let clean = fs::read_to_string(&path).unwrap();
    let mut raw = clean.clone();
    let last_line = raw.lines().last().unwrap().to_owned();
    raw.push_str(&last_line);
    raw.push('\n');
    fs::write(&path, &raw).unwrap();
    let store = ConversationStore::new(root.clone()).await.unwrap();

    // A repeated final record does not continue the journal and nothing
    // valid follows it, so the full scan quarantines it as a tail.
    let tail = store.replay_before(&id, u64::MAX, 5).await.unwrap();
    assert_eq!(sequences(&tail), (6..=10).collect::<Vec<_>>());
    assert!(store.test_index(&id).fully_validated);
    assert_eq!(fs::read_to_string(&path).unwrap(), clean);
    assert_eq!(corrupt_copies(&path).len(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn fast_index_salvages_interior_corruption_through_the_full_scan() {
    let (root, id, path) = seed_journal("todex-cold-index-interior", 10).await;
    let raw = fs::read_to_string(&path).unwrap();
    let mut lines = raw.lines().map(str::to_owned).collect::<Vec<_>>();
    lines[2] = "{".to_owned();
    let corrupt = format!("{}\n", lines.join("\n"));
    fs::write(&path, &corrupt).unwrap();
    let store = ConversationStore::new(root.clone()).await.unwrap();

    // First and last records are intact, so the cold scan accepts the
    // journal; pages that avoid the damaged record stay readable and
    // leave the file alone.
    let tail = store.replay_before(&id, u64::MAX, 5).await.unwrap();
    assert_eq!(sequences(&tail), (6..=10).collect::<Vec<_>>());
    assert_eq!(fs::read_to_string(&path).unwrap(), corrupt);
    // The page that reaches it runs the full scan, which salvages it.
    let page = store.replay(&id, 0, 10).await.unwrap();
    assert_eq!(sequences(&page), (1..=10).collect::<Vec<_>>());
    assert_eq!(page.events[2].event_type, JOURNAL_RECORD_LOST_EVENT);
    assert!(store.test_index(&id).fully_validated);
    fs::remove_dir_all(root).unwrap();
}

fn strip_final_newline(path: &Path) {
    let mut raw = fs::read(path).unwrap();
    assert_eq!(raw.pop(), Some(b'\n'));
    fs::write(path, raw).unwrap();
}

fn quarantined(path: &Path) -> bool {
    fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("events.corrupt.")
        })
}

#[tokio::test]
async fn append_after_restart_does_not_glue_onto_an_unterminated_record() {
    let (root, id, path) = seed_journal("todex-unterminated-cold", 2).await;
    strip_final_newline(&path);

    // Restarted daemon: no caches, the tail is read from disk.
    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    let appended = restarted
        .append(&id, "turn.completed", json!({}))
        .await
        .unwrap();
    assert_eq!(appended.sequence, 3);
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 3);

    let fresh = ConversationStore::new(root.clone()).await.unwrap();
    let history = fresh.complete_history(&id).await.unwrap();
    assert_eq!(
        history
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    let cold = ConversationStore::new(root.clone()).await.unwrap();
    let page = cold.replay(&id, 0, 10).await.unwrap();
    assert_eq!(sequences(&page), vec![1, 2, 3]);
    assert!(!quarantined(&path));
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn recovery_terminates_a_complete_record_missing_its_newline() {
    let (root, id, path) = seed_journal("todex-unterminated-recover", 2).await;
    strip_final_newline(&path);

    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    let (manifest, history) = restarted.recover_with_history(&id).await.unwrap();
    assert_eq!(manifest.last_sequence, 2);
    assert_eq!(history.len(), 2);
    assert!(fs::read(&path).unwrap().ends_with(b"\n"));
    assert!(!quarantined(&path));

    restarted
        .append(&id, "turn.completed", json!({}))
        .await
        .unwrap();
    let fresh = ConversationStore::new(root.clone()).await.unwrap();
    let page = fresh.replay(&id, 0, 10).await.unwrap();
    assert_eq!(sequences(&page), vec![1, 2, 3]);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn warm_append_does_not_glue_onto_an_unterminated_record() {
    let root = temp_dir("todex-unterminated-warm");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    for index in 0..2 {
        store
            .append(
                &conversation.id,
                "provider.event",
                json!({ "index": index }),
            )
            .await
            .unwrap();
    }
    // Warm the replay index before the journal loses its newline.
    store.replay(&conversation.id, 0, 10).await.unwrap();
    let path = root
        .join("conversations")
        .join(&conversation.id)
        .join(EVENTS_FILE);
    strip_final_newline(&path);

    let appended = store
        .append(&conversation.id, "provider.event", json!({ "index": 2 }))
        .await
        .unwrap();
    assert_eq!(appended.sequence, 3);
    let page = store.replay(&conversation.id, 0, 10).await.unwrap();
    assert_eq!(sequences(&page), vec![1, 2, 3]);
    let fresh = ConversationStore::new(root.clone()).await.unwrap();
    let history = fresh.complete_history(&conversation.id).await.unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[2].payload["index"], 2);
    assert!(!quarantined(&path));
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn oversized_payload_is_truncated_instead_of_rejected() {
    let root = temp_dir("todex-bounded-payload");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    let output = "x".repeat(2 * 1024 * 1024);
    // Not `tool.completed`, whose output is capped well below this first.
    let appended = store
        .append(
            &conversation.id,
            "provider.event",
            json!({ "turnId": "t", "itemId": "i", "output": output }),
        )
        .await
        .unwrap();
    assert_eq!(appended.sequence, 1);

    let fresh = ConversationStore::new(root.clone()).await.unwrap();
    let stored = &fresh.complete_history(&conversation.id).await.unwrap()[0].payload;
    assert!(serde_json::to_vec(stored).unwrap().len() <= MAX_EVENT_PAYLOAD_BYTES);
    assert_eq!(stored["turnId"], "t");
    assert_eq!(stored["itemId"], "i");
    let kept = stored["output"].as_str().unwrap();
    assert!(kept.starts_with("xxxx"));
    let kept_bytes = kept.find('…').unwrap();
    assert!(kept.ends_with(&format!("…[truncated {} bytes]", output.len() - kept_bytes)));
    assert_eq!(stored["truncated"]["/output"], output.len());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn tool_output_keeps_head_and_tail_on_char_boundaries() {
    // 3-byte characters, so neither cut lands on a boundary by chance.
    let text = "é中".repeat(100_000) + "END";
    let total = text.len();
    let mut payload = json!({
        "provider": "codex",
        "item": { "type": "commandExecution", "command": "cat big", "aggregatedOutput": text },
        "block": { "id": "item-1", "phase": "completed" },
    });
    assert_eq!(cap_tool_output("tool.completed", &mut payload), Some(total));
    assert_eq!(payload["truncated"], json!({ "originalBytes": total }));
    assert_eq!(payload["item"]["command"], "cat big");
    assert_eq!(payload["block"]["id"], "item-1");
    let kept = payload["item"]["aggregatedOutput"].as_str().unwrap();
    let (head, rest) = kept.split_once("\n…[").unwrap();
    let (marker, tail) = rest.split_once("]…\n").unwrap();
    assert!(text.starts_with(head));
    assert!(text.ends_with(tail));
    assert!(TOOL_OUTPUT_HEAD_BYTES - head.len() < 4);
    assert!(tail.len() <= TOOL_OUTPUT_TAIL_BYTES && TOOL_OUTPUT_TAIL_BYTES - tail.len() < 4);
    assert_eq!(
        marker,
        format!(
            "{} bytes of tool output truncated",
            total - TOOL_OUTPUT_HEAD_BYTES - TOOL_OUTPUT_TAIL_BYTES
        )
    );
    // Other events and outputs within the cap are left alone.
    let mut other = json!({ "output": "x".repeat(TOOL_OUTPUT_CAP_BYTES + 1) });
    let before = other.clone();
    assert_eq!(cap_tool_output("tool.updated", &mut other), None);
    assert_eq!(other, before);
    let mut small = json!({ "result": "x".repeat(TOOL_OUTPUT_CAP_BYTES) });
    let before = small.clone();
    assert_eq!(cap_tool_output("tool.completed", &mut small), None);
    assert_eq!(small, before);
}

#[test]
fn tool_output_spread_over_content_items_is_capped_as_one_text() {
    // An MCP result: 40 text items of 10 KiB; the tool's input (a file
    // write) is never touched, however large.
    let items: Vec<Value> = (0..40)
        .map(|index| json!({ "type": "text", "text": format!("{index:02}").repeat(5 * 1024) }))
        .collect();
    let input = "i".repeat(TOOL_OUTPUT_CAP_BYTES * 2);
    let mut payload = json!({
        "toolCallId": "call-1",
        "arguments": { "content": input },
        "result": { "content": items },
        "truncated": "taken",
    });
    let total = 40 * 10 * 1024;
    assert_eq!(cap_tool_output("tool.completed", &mut payload), Some(total));
    assert_eq!(payload["_truncated"], json!({ "originalBytes": total }));
    assert_eq!(payload["truncated"], "taken");
    assert_eq!(
        payload["arguments"]["content"].as_str().unwrap().len(),
        input.len()
    );
    let items = payload["result"]["content"].as_array().unwrap();
    assert_eq!(items.len(), 40);
    let texts: Vec<&str> = items
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    // Items 0..19 make up the 192 KiB head; 37..39 hold the 32 KiB
    // tail minus 2 KiB of item 36, whose last 2 KiB stay.
    for (index, text) in texts.iter().enumerate().take(19) {
        assert_eq!(*text, format!("{index:02}").repeat(5 * 1024));
        assert_eq!(items[index]["type"], "text");
    }
    assert!(texts[19].starts_with("19"));
    assert!(texts[19].contains("bytes of tool output truncated"));
    for text in &texts[20..36] {
        assert!(text.is_empty());
    }
    assert_eq!(texts[36], "36".repeat(1024));
    for (index, text) in texts.iter().enumerate().skip(37) {
        assert_eq!(*text, format!("{index:02}").repeat(5 * 1024));
    }
}

#[test]
fn tool_output_cap_keeps_encoded_media_whole_and_uncounted() {
    let text = "t".repeat(300 * 1024);
    let base64 = "QUJD".repeat(64 * 1024);
    let data_url = format!("data:image/png;base64,{base64}");
    let payloads = [
        // Codex `contentItems`, plus a bare `data:` URL string.
        json!({
            "item": { "contentItems": [
                { "type": "inputText", "text": text },
                { "type": "inputImage", "imageUrl": data_url },
                { "type": "input_image", "image_url": data_url },
                data_url,
            ] },
        }),
        // Claude Code `result` blocks.
        json!({
            "result": [
                { "type": "text", "text": text },
                { "type": "image", "source": {
                    "type": "base64", "media_type": "image/png", "data": base64,
                } },
            ],
        }),
        // MCP `content` items.
        json!({
            "result": { "content": [
                { "type": "text", "text": text },
                { "type": "image", "mimeType": "image/png", "data": base64 },
                { "type": "audio", "mimeType": "audio/wav", "data": base64 },
                { "type": "resource", "resource": {
                    "uri": "file:///a.bin", "mimeType": "application/octet-stream",
                    "blob": base64,
                } },
            ] },
        }),
    ];
    for mut payload in payloads {
        let before = payload.clone();
        // Only the text counts toward the cap.
        assert_eq!(
            cap_tool_output("tool.completed", &mut payload),
            Some(text.len())
        );
        assert_eq!(payload["truncated"], json!({ "originalBytes": text.len() }));
        let mut capped = 0;
        let mut media = 0;
        let mut stack = vec![(before.clone(), payload.clone())];
        while let Some((original, kept)) = stack.pop() {
            match (original, kept) {
                (Value::String(original), Value::String(kept)) => {
                    if original == text {
                        assert!(kept.contains("bytes of tool output truncated"));
                        assert!(kept.len() < original.len());
                        capped += 1;
                    } else {
                        assert_eq!(kept, original);
                        if original.len() >= base64.len() {
                            media += 1;
                        }
                    }
                }
                (Value::Array(original), Value::Array(kept)) => {
                    stack.extend(original.into_iter().zip(kept));
                }
                (Value::Object(original), Value::Object(mut kept)) => {
                    kept.remove("truncated");
                    for (key, value) in original {
                        stack.push((value, kept.remove(&key).unwrap()));
                    }
                    assert!(kept.is_empty());
                }
                (original, kept) => assert_eq!(kept, original),
            }
        }
        assert_eq!(capped, 1);
        assert!(media >= 1, "{before}");
    }
    // Media alone never triggers the cap.
    let mut images = json!({ "result": { "content": [
        { "type": "image", "mimeType": "image/png", "data": "A".repeat(TOOL_OUTPUT_CAP_BYTES * 2) },
    ] } });
    let before = images.clone();
    assert_eq!(cap_tool_output("tool.completed", &mut images), None);
    assert_eq!(images, before);
}

#[test]
fn bounded_payload_cuts_multibyte_and_escaped_text_on_char_boundaries() {
    let text = "中文🙂\"\n".repeat(200_000);
    let mut payload = json!({ "turnId": "t", "text": text, "short": "kept" });
    let bounded = bound_event_payload(&mut payload).unwrap();
    let serialized = serde_json::to_vec(&payload).unwrap();
    assert_eq!(bounded.bytes, serialized.len());
    assert!(bounded.bytes <= EVENT_PAYLOAD_BUDGET_BYTES);
    assert!(bounded.original_bytes.unwrap() > MAX_EVENT_PAYLOAD_BYTES);
    let kept = payload["text"].as_str().unwrap();
    let prefix = &kept[..kept.find('…').unwrap()];
    assert!(text.starts_with(prefix));
    assert!(prefix.len() > 512 * 1024);
    assert_eq!(payload["short"], "kept");
    assert_eq!(payload["truncated"]["/text"], text.len());
}

#[test]
fn bounded_payload_leaves_small_payloads_byte_identical() {
    let original = json!({
        "turnId": "t",
        "content": "x".repeat(900 * 1024),
        "nested": [{ "a/b~c": "value" }, 1, null, true],
    });
    let mut payload = original.clone();
    let bounded = bound_event_payload(&mut payload).unwrap();
    assert!(bounded.original_bytes.is_none());
    assert_eq!(
        serde_json::to_vec(&payload).unwrap(),
        serde_json::to_vec(&original).unwrap()
    );
    assert_eq!(bounded.bytes, serde_json::to_vec(&original).unwrap().len());
}

#[test]
fn bounded_payload_records_under_an_alternate_key_and_escapes_pointers() {
    let mut payload = json!({
        "truncated": false,
        "a/b~c": ["y".repeat(700 * 1024), "z".repeat(700 * 1024)],
    });
    bound_event_payload(&mut payload).unwrap();
    assert!(serde_json::to_vec(&payload).unwrap().len() <= EVENT_PAYLOAD_BUDGET_BYTES);
    assert_eq!(payload["truncated"], false);
    let records = payload["_truncated"].as_object().unwrap();
    assert!(!records.is_empty());
    for (pointer, bytes) in records {
        assert!(pointer.starts_with("/a~1b~0c/"));
        assert_eq!(bytes, 700 * 1024);
        assert!(payload
            .pointer(pointer)
            .unwrap()
            .as_str()
            .unwrap()
            .contains("…[truncated "));
    }
}

#[test]
fn bounded_payload_replaces_bulk_made_of_small_values() {
    let items: Vec<String> = (0..200_000)
        .map(|index| format!("item-{index:06}"))
        .collect();
    let mut payload = json!({ "turnId": "t", "items": items });
    let original = serde_json::to_vec(&payload).unwrap().len();
    let bounded = bound_event_payload(&mut payload).unwrap();
    assert_eq!(
        payload,
        json!({ "turnId": "t", "truncated": true, "originalBytes": original })
    );
    assert_eq!(bounded.original_bytes, Some(original));
}

fn manifest_path(root: &Path, id: &str) -> PathBuf {
    root.join("conversations").join(id).join(MANIFEST_FILE)
}

fn disk_manifest(root: &Path, id: &str) -> Value {
    serde_json::from_slice(&fs::read(manifest_path(root, id)).unwrap()).unwrap()
}

/// Rewrite manifest.json with `last_sequence`, as a crash between
/// debounced flushes (or before a tail repair) leaves it.
fn set_disk_last_sequence(root: &Path, id: &str, last_sequence: u64) {
    let mut manifest = disk_manifest(root, id);
    manifest["lastSequence"] = json!(last_sequence);
    fs::write(
        manifest_path(root, id),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn set_status_persists_without_a_journal_event() {
    let (root, id) = seed_turn("todex-set-status", 3).await;
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let failed = store
        .set_status(&id, super::super::ConversationStatus::Failed)
        .await
        .unwrap();
    assert_eq!(failed.status, super::super::ConversationStatus::Failed);
    assert_eq!(failed.last_sequence, 3);
    assert_eq!(disk_manifest(&root, &id)["status"], json!("failed"));
    assert_eq!(store.replay(&id, 0, 100).await.unwrap().events.len(), 3);
    let _ = fs::remove_dir_all(root);
}

async fn seed_turn(prefix: &str, count: u64) -> (PathBuf, String) {
    let root = temp_dir(prefix);
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = ConversationManifest::new(ProviderKind::Codex, root.clone(), None, None);
    let events = (1..=count)
        .map(|sequence| {
            let event_type = if sequence == 1 {
                "turn.started"
            } else {
                "message.delta"
            };
            ConversationEvent::new(
                &conversation.id,
                sequence,
                event_type,
                json!({ "turnId": "t", "delta": format!("d{sequence}") }),
            )
        })
        .collect();
    store
        .create_with_history(conversation.clone(), events, None, None)
        .await
        .unwrap();
    (root, conversation.id)
}

#[tokio::test]
async fn recovery_follows_the_journal_when_the_manifest_lags_far_behind() {
    let (root, id) = seed_turn("todex-manifest-behind-recover", 150).await;
    set_disk_last_sequence(&root, &id, 50);

    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    assert_eq!(restarted.list().await.unwrap()[0].last_sequence, 50);
    let (recovered, history) = restarted.recover_with_history(&id).await.unwrap();
    assert_eq!(history.len(), 150);
    assert_eq!(recovered.last_sequence, 150);
    assert_eq!(recovered.status, ConversationStatus::Interrupted);
    assert_eq!(disk_manifest(&root, &id)["lastSequence"], 150);
    let appended = restarted
        .append(&id, "turn.started", json!({ "turnId": "t2" }))
        .await
        .unwrap();
    assert_eq!(appended.sequence, 151);
    assert_eq!(
        restarted.get(&id).await.unwrap().status,
        ConversationStatus::Running
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn append_follows_the_journal_when_the_manifest_is_behind_or_ahead() {
    let (root, id) = seed_turn("todex-manifest-drift", 150).await;
    set_disk_last_sequence(&root, &id, 50);
    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    let appended = restarted
        .append(&id, "message.delta", json!({ "turnId": "t" }))
        .await
        .unwrap();
    assert_eq!(appended.sequence, 151);
    let manifest = restarted.get(&id).await.unwrap();
    assert_eq!(manifest.last_sequence, 151);
    assert_eq!(manifest.status, ConversationStatus::Running);

    // Ahead: the journal lost its newest records.
    restarted.flush_pending_deltas().await;
    let path = root.join("conversations").join(&id).join(EVENTS_FILE);
    let raw = fs::read_to_string(&path).unwrap();
    let kept: String = raw.split_inclusive('\n').take(140).collect();
    fs::write(&path, kept).unwrap();
    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    let appended = restarted
        .append(&id, "turn.completed", json!({ "turnId": "t" }))
        .await
        .unwrap();
    assert_eq!(appended.sequence, 141);
    assert_eq!(disk_manifest(&root, &id)["lastSequence"], 141);
    assert_eq!(disk_manifest(&root, &id)["status"], "idle");
    let page = restarted.replay(&id, 0, 1000).await.unwrap();
    assert_eq!(sequences(&page), (1..=141).collect::<Vec<_>>());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn status_changes_persist_immediately_and_other_appends_are_debounced() {
    let root = temp_dir("todex-manifest-debounce");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    let id = conversation.id.as_str();
    let snapshot_path = root.join("conversations").join(id).join(SNAPSHOT_FILE);
    store
        .append(id, "turn.started", json!({ "turnId": "t" }))
        .await
        .unwrap();
    assert_eq!(disk_manifest(&root, id)["status"], "running");
    assert_eq!(disk_manifest(&root, id)["lastSequence"], 1);
    let snapshot: Value = serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(snapshot["status"], "running");

    for index in 0..5 {
        store
            .append(
                id,
                "message.delta",
                json!({ "turnId": "t", "index": index }),
            )
            .await
            .unwrap();
    }
    // Readers see the cache; manifest.json waits for the debounce timer.
    assert_eq!(store.get(id).await.unwrap().last_sequence, 6);
    assert_eq!(disk_manifest(&root, id)["lastSequence"], 1);
    tokio::time::sleep(MANIFEST_FLUSH_INTERVAL + Duration::from_millis(700)).await;
    assert_eq!(disk_manifest(&root, id)["lastSequence"], 6);
    assert!(!store.manifests.get(id).unwrap().dirty);

    // A deleted conversation is never resurrected by a pending flush.
    store
        .append(id, "message.delta", json!({ "turnId": "t" }))
        .await
        .unwrap();
    store.delete(id).await.unwrap();
    store.flush_pending_deltas().await;
    assert!(store.list().await.unwrap().is_empty());
    assert!(matches!(store.get(id).await, Err(AppError::NotFound(_))));
    assert!(!root.join("conversations").join(id).exists());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn cached_manifests_match_disk_after_a_flush_and_after_restart() {
    let root = temp_dir("todex-manifest-consistency");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(
            store
                .create(ConversationManifest::new(
                    ProviderKind::Codex,
                    root.clone(),
                    None,
                    None,
                ))
                .await
                .unwrap()
                .id,
        );
    }
    let operations = [
        "message.delta",
        "message.delta",
        "tool.completed",
        "turn.started",
        "permission.requested",
        "permission.resolved",
        "turn.completed",
        "turn.failed",
        "metadata",
    ];
    // Deterministic LCG: reproducible "random" interleaving.
    let mut state = 0x2545_f491_4f6c_dd1du64;
    for step in 0..240u64 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let id = &ids[(state >> 33) as usize % ids.len()];
        match operations[(state >> 40) as usize % operations.len()] {
            "metadata" => {
                store
                    .update_metadata(id, Some(Some(format!("title {step}"))), Some(step % 2 == 0))
                    .await
                    .unwrap();
            }
            event_type => {
                store
                    .append(
                        id,
                        event_type,
                        json!({ "turnId": "t", "permissionId": "p", "step": step }),
                    )
                    .await
                    .unwrap();
            }
        }
    }
    store.flush_pending_deltas().await;
    let fresh = ConversationStore::new(root.clone()).await.unwrap();
    let listed = fresh.list().await.unwrap();
    assert_eq!(listed.len(), ids.len());
    for id in &ids {
        let cached = serde_json::to_value(store.get(id).await.unwrap()).unwrap();
        assert_eq!(cached, disk_manifest(&root, id));
        assert_eq!(
            cached,
            serde_json::to_value(fresh.get(id).await.unwrap()).unwrap()
        );
        let snapshot: Value = serde_json::from_slice(
            &fs::read(root.join("conversations").join(id).join(SNAPSHOT_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(snapshot["status"], cached["status"]);
        let history = fresh.complete_history(id).await.unwrap();
        assert_eq!(cached["lastSequence"], history.len() as u64);
    }
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn conversation_folder_is_sequenced_private_and_redacted() {
    let root = temp_dir("todex-conversation-store");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace,
            Some("Example".to_owned()),
            None,
        ))
        .await
        .unwrap();

    let first = store
        .append(
            &manifest.id,
            "message.created",
            json!({
                "content": "hello",
                "authToken": "must-not-persist",
                "nested": { "password": "also-secret" },
            }),
        )
        .await
        .unwrap();
    let second = store
        .append(&manifest.id, "turn.started", json!({ "turnId": "turn-1" }))
        .await
        .unwrap();
    assert_eq!((first.sequence, second.sequence), (1, 2));
    let replay = store.replay(&manifest.id, 0, 10).await.unwrap();
    assert!(replay
        .events
        .iter()
        .all(|event| event.provider == Some(ProviderKind::Codex)));

    let directory = root.join("conversations").join(&manifest.id);
    for name in [
        MANIFEST_FILE,
        EVENTS_FILE,
        SNAPSHOT_FILE,
        PROVIDER_STATE_FILE,
    ] {
        assert!(directory.join(name).is_file(), "missing {name}");
    }
    let raw = fs::read_to_string(directory.join(EVENTS_FILE)).unwrap();
    assert!(!raw.contains("must-not-persist"));
    assert!(!raw.contains("also-secret"));
    assert_eq!(raw.lines().count(), 2);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(directory.join(EVENTS_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    let recovered = ConversationStore::new(root.clone())
        .await
        .unwrap()
        .recover(&manifest.id)
        .await
        .unwrap();
    assert_eq!(recovered.status, ConversationStatus::Interrupted);
    assert_eq!(recovered.last_sequence, 2);
    assert!(matches!(
        store.get("../../outside").await,
        Err(AppError::InvalidRequest(_))
    ));
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn journal_recovers_only_an_invalid_tail() {
    let root = temp_dir("todex-conversation-tail");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Pi,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    store
        .append(
            &manifest.id,
            "message.created",
            json!({ "content": "kept" }),
        )
        .await
        .unwrap();
    let directory = root.join("conversations").join(&manifest.id);
    let path = directory.join(EVENTS_FILE);
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .await
        .unwrap();
    file.write_all(b"{\"schemaVersion\":2").await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    let replay = store.replay(&manifest.id, 0, 10).await.unwrap();
    assert_eq!(replay.events.len(), 1);
    let quarantined = fs::read_dir(&directory)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("events.corrupt.")
        });
    assert!(quarantined);
    assert!(fs::read_to_string(path).unwrap().ends_with('\n'));
    let _ = fs::remove_dir_all(root);
}

/// `events.corrupt.*` copies next to the journal.
fn corrupt_copies(path: &Path) -> Vec<PathBuf> {
    let mut copies = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("events.corrupt.")
        })
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    copies.sort();
    copies
}

fn write_lines(path: &Path, lines: &[String]) -> Vec<u8> {
    let raw = format!("{}\n", lines.join("\n")).into_bytes();
    fs::write(path, &raw).unwrap();
    raw
}

/// `(runStart, runLength)` of every placeholder, in sequence order.
fn lost_runs(events: &[ConversationEvent]) -> Vec<(u64, u64, u64)> {
    events
        .iter()
        .filter(|event| event.event_type == JOURNAL_RECORD_LOST_EVENT)
        .map(|event| {
            (
                event.sequence,
                event.payload["runStart"].as_u64().unwrap(),
                event.payload["runLength"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn journal_salvages_a_garbage_interior_line_with_a_placeholder() {
    let (root, id, path) = seed_journal("todex-salvage-garbage", 5).await;
    let original = fs::read_to_string(&path).unwrap();
    let mut lines = original.lines().map(str::to_owned).collect::<Vec<_>>();
    let second = decode_journal_record(lines[1].as_bytes(), &id).unwrap();
    lines[2] = "\u{0}\u{0}garbage".to_owned();
    let corrupt = write_lines(&path, &lines);
    let store = ConversationStore::new(root.clone()).await.unwrap();

    let page = store.replay(&id, 0, 10).await.unwrap();
    assert_eq!(sequences(&page), vec![1, 2, 3, 4, 5]);
    let placeholder = &page.events[2];
    assert_eq!(placeholder.event_type, JOURNAL_RECORD_LOST_EVENT);
    assert_eq!(
        placeholder.normalized_type.as_deref(),
        Some(JOURNAL_RECORD_LOST_EVENT)
    );
    assert_eq!(placeholder.conversation_id, id);
    assert_eq!(placeholder.time, second.time);
    let copies = corrupt_copies(&path);
    assert_eq!(copies.len(), 1);
    assert_eq!(fs::read(&copies[0]).unwrap(), corrupt);
    let backup = copies[0].file_name().unwrap().to_string_lossy().to_string();
    assert_eq!(
        placeholder.payload,
        json!({ "reason": "corrupt", "runStart": 3, "runLength": 1, "backup": backup })
    );
    // Valid records survive byte for byte.
    let repaired = fs::read_to_string(&path).unwrap();
    let repaired_lines = repaired.lines().collect::<Vec<_>>();
    for index in [0, 1, 3, 4] {
        assert_eq!(repaired_lines[index], lines[index]);
    }

    // The rewrite is durable and valid: a restarted store reads it on the
    // fast path, appends continue the sequence and nothing is repaired
    // twice.
    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    assert_eq!(
        sequences(&restarted.replay(&id, 0, 10).await.unwrap()),
        vec![1, 2, 3, 4, 5]
    );
    assert_eq!(
        restarted
            .append(&id, "turn.completed", json!({}))
            .await
            .unwrap()
            .sequence,
        6
    );
    let history = restarted.complete_history(&id).await.unwrap();
    assert_eq!(history.len(), 6);
    assert_eq!(corrupt_copies(&path).len(), 1);
    fs::remove_dir_all(root).unwrap();
}

/// Peak resident set size of this process in bytes.
#[cfg(unix)]
fn peak_rss_bytes() -> u64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `getrusage` only writes the struct it is handed.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let max = usage.ru_maxrss as u64;
    if cfg!(target_os = "macos") {
        max
    } else {
        max * 1024
    }
}

/// Idempotency lookups on a 200k-event journal: the full scans the
/// digest replaced against a cold digest build and warm digest lookups
/// plus point reads. Peak RSS only grows, so the digest is measured
/// first. Run alone:
/// `cargo test -- --ignored measure_digest_lookups_200k --nocapture`.
#[cfg(unix)]
#[tokio::test]
#[ignore = "opt-in 200k-event digest lookup measurement"]
async fn measure_digest_lookups_200k() {
    use std::io::Write;
    const COUNT: u64 = 200_000;
    let root = temp_dir("todex-digest-measurement");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let path = root.join("conversations").join(&id).join(EVENTS_FILE);
    let mut file = std::io::BufWriter::new(fs::File::create(&path).unwrap());
    for sequence in 1..=COUNT {
        let turn = format!("turn-{}", sequence / 50);
        let (event_type, payload) = match sequence % 50 {
            1 => (
                "message.created",
                json!({ "role": "user", "turnId": turn, "content": "question ".repeat(20),
                    "clientRequestId": format!("request-{}", sequence / 50),
                    "requestFingerprint": "f" }),
            ),
            2 => ("turn.started", json!({ "turnId": turn })),
            3 => (
                "control.requested",
                json!({ "turnId": turn, "requestId": format!("control-{}", sequence / 50),
                    "control": { "action": "setModel", "model": "m" }, "status": "pending" }),
            ),
            4 => (
                "control.completed",
                json!({ "turnId": turn, "requestId": format!("control-{}", sequence / 50),
                    "result": {} }),
            ),
            0 => ("turn.completed", json!({ "turnId": turn })),
            _ => ("message.delta", json!({ "turnId": turn, "delta": "d" })),
        };
        serde_json::to_writer(
            &mut file,
            &ConversationEvent::new(&id, sequence, event_type, payload),
        )
        .unwrap();
        file.write_all(b"\n").unwrap();
    }
    file.flush().unwrap();
    drop(file);
    let journal_mib = fs::metadata(&path).unwrap().len() as f64 / (1024. * 1024.);
    let probe = "request-1";
    let control = "control-1";
    let ms = |start: std::time::Instant| start.elapsed().as_secs_f64() * 1000.;

    let store = ConversationStore::new(root.clone()).await.unwrap();
    let rss_before = peak_rss_bytes();
    let start = std::time::Instant::now();
    let first = store
        .digest(&id, |digest| {
            digest.client_request(probe).map(|facts| facts.first)
        })
        .await
        .unwrap()
        .unwrap();
    let cold_build_ms = ms(start);
    let rss_digest = peak_rss_bytes();
    const ROUNDS: u32 = 200;
    let start = std::time::Instant::now();
    for _ in 0..ROUNDS {
        let first = store
            .digest(&id, |digest| {
                digest.client_request(probe).map(|facts| facts.first)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store.event_at(&id, first).await.unwrap().unwrap().sequence,
            51
        );
    }
    let warm_prompt_ms = ms(start) / f64::from(ROUNDS);
    let start = std::time::Instant::now();
    for _ in 0..ROUNDS {
        let facts = store
            .digest(&id, |digest| digest.control(control).cloned())
            .await
            .unwrap()
            .unwrap();
        store.event_at(&id, facts.requested.unwrap()).await.unwrap();
        store.event_at(&id, facts.outcome.unwrap().1).await.unwrap();
    }
    let warm_control_ms = ms(start) / f64::from(ROUNDS);
    // An append folds into the digest; the next lookup stays warm.
    let start = std::time::Instant::now();
    for _ in 0..ROUNDS {
        store
            .append(&id, "message.delta", json!({ "turnId": "t", "delta": "x" }))
            .await
            .unwrap();
        store
            .digest(&id, |digest| digest.control(control).cloned())
            .await
            .unwrap();
    }
    let append_and_lookup_ms = ms(start) / f64::from(ROUNDS);
    drop(store);

    let store = ConversationStore::new(root.clone()).await.unwrap();
    let start = std::time::Instant::now();
    let history = store.complete_history(&id).await.unwrap();
    let previous = history
        .iter()
        .find(|event| event.payload.get("clientRequestId") == Some(&json!(probe)))
        .unwrap();
    assert_eq!(previous.sequence, first);
    let full_scan_ms = ms(start);
    let rss_full = peak_rss_bytes();
    drop(history);
    let start = std::time::Instant::now();
    let history = store.complete_history(&id).await.unwrap();
    assert!(history.iter().any(|event| {
        event.event_type == "control.requested" && event.payload["requestId"] == control
    }));
    let full_scan_warm_ms = ms(start);
    eprintln!(
        "digest_measurement events={COUNT} journal_mib={journal_mib:.1} \
         full_scan_lookup_cold_ms={full_scan_ms:.1} full_scan_lookup_warm_ms={full_scan_warm_ms:.1} \
         digest_cold_build_ms={cold_build_ms:.1} digest_prompt_lookup_ms={warm_prompt_ms:.3} \
         digest_control_lookup_ms={warm_control_ms:.3} append_plus_lookup_ms={append_and_lookup_ms:.3} \
         peak_rss_mib_start={:.1} peak_rss_mib_after_digest_build={:.1} peak_rss_mib_after_full_scan={:.1}",
        rss_before as f64 / 1048576.,
        rss_digest as f64 / 1048576.,
        rss_full as f64 / 1048576.,
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn digest_follows_appends_rotation_deltas_and_restarts() {
    use crate::conversation::digest::tests::{assert_matches_reference, varied_payloads};
    let root = temp_dir("todex-digest-appends");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let hub = ConversationEventHub::default();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    // Built while the journal is still empty, then only folded forward.
    let empty = store.digest(&id, Clone::clone).await.unwrap();
    assert_eq!(empty.last_sequence(), 0);
    for (index, (event_type, mut payload)) in varied_payloads(7, 600).into_iter().enumerate() {
        // Padding rolls the journal across several test segments.
        payload["pad"] = json!("p".repeat(400));
        // Appends only take lower-case types; legacy journals hold the
        // camel-case alias, which the in-memory equivalence test covers.
        let event_type = match event_type.as_str() {
            "tool.awaitingApproval" => "permission.requested".to_owned(),
            _ => event_type,
        };
        store.append(&id, event_type, payload).await.unwrap();
        if index % 40 == 0 {
            // A coalesced fragment reaches the digest through its flush.
            delta(&store, &hub, &id, "message.delta", "b", "text").await;
        }
        if index % 75 == 0 {
            let digest = store.digest(&id, Clone::clone).await.unwrap();
            assert_matches_reference(&digest, &store.complete_history(&id).await.unwrap());
        }
    }
    let directory = root.join("conversations").join(&id);
    assert!(journal_files(&directory).await.unwrap().len() > 2);
    // Appends (rotation included) kept the cached digest current.
    assert!(store.digests.with(&id, |_| ()).is_some());
    let live = store.digest(&id, Clone::clone).await.unwrap();
    let history = store.complete_history(&id).await.unwrap();
    assert_matches_reference(&live, &history);

    // A restarted store pages through the segments to the same digest.
    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    assert_eq!(restarted.digest(&id, Clone::clone).await.unwrap(), live);
    let sequence = live.last_user_message().unwrap();
    let point = restarted.event_at(&id, sequence).await.unwrap().unwrap();
    assert_eq!(point.event_id, history[sequence as usize - 1].event_id);
    assert_eq!(point.payload, history[sequence as usize - 1].payload);
    assert!(restarted.event_at(&id, 0).await.unwrap().is_none());
    assert!(restarted
        .event_at(&id, live.last_sequence() + 1)
        .await
        .unwrap()
        .is_none());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn user_messages_page_newest_first_and_match_a_full_scan() {
    let root = temp_dir("todex-user-messages");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let mut prompts = Vec::new();
    for index in 0..240u64 {
        let event = if index % 4 == 0 {
            store
                .append(&id, "message.created", json!({ "role": "user", "content": format!("prompt {index}"), "pad": "p".repeat(1200) }))
                .await
                .unwrap()
        } else {
            store
                .append(
                    &id,
                    "tool.completed",
                    json!({ "toolCallId": format!("t{index}"), "pad": "p".repeat(1200) }),
                )
                .await
                .unwrap()
        };
        if index % 4 == 0 {
            prompts.push(event.sequence);
        }
    }
    // The journal rolled over into several files.
    assert!(
        journal_files(&root.join("conversations").join(&id))
            .await
            .unwrap()
            .len()
            > 2
    );

    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    let page = restarted
        .user_messages(&id, 0, None, 25, ReplayDetail::Summary)
        .await
        .unwrap();
    assert_eq!(page.sequences.as_slice(), prompts.as_slice());
    let read: Vec<u64> = page.events.iter().map(|event| event.sequence).collect();
    assert_eq!(read, prompts[prompts.len() - 25..]);
    assert!(page.has_more);
    assert_eq!(page.before_sequence, read[0] - 1);

    let mut all = read;
    let mut before = page.before_sequence;
    loop {
        let page = restarted
            .user_messages(&id, 0, Some(before), 25, ReplayDetail::Summary)
            .await
            .unwrap();
        all.splice(0..0, page.events.iter().map(|event| event.sequence));
        if !page.has_more {
            break;
        }
        before = page.before_sequence;
    }
    assert_eq!(all, prompts);

    // The fallback for journals sealed before digests listed prompts
    // finds the same sequences.
    let scanned = {
        let _guard = restarted.lock(&id).await;
        restarted.scan_user_messages_locked(&id).await.unwrap()
    };
    assert_eq!(scanned.as_slice(), prompts.as_slice());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn digest_is_rebuilt_after_a_salvage_rewrite() {
    use crate::conversation::digest::tests::assert_matches_reference;
    let (root, id, path) = seed_journal("todex-digest-salvage", 6).await;
    let store = ConversationStore::new(root.clone()).await.unwrap();
    assert_eq!(
        store
            .digest(&id, |digest| digest.last_user_message())
            .await
            .unwrap(),
        Some(6)
    );
    let mut lines = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    lines[5] = "\u{0}garbage".to_owned();
    lines.push(
        serde_json::to_string(&ConversationEvent::new(
            &id,
            7,
            "turn.completed",
            json!({ "turnId": "t" }),
        ))
        .unwrap(),
    );
    write_lines(&path, &lines);
    // The changed files make the cached digest stale; the rebuild meets
    // the damaged record, salvages it and starts over on the rewrite.
    let digest = store.digest(&id, Clone::clone).await.unwrap();
    assert_eq!(corrupt_copies(&path).len(), 1);
    let history = store.complete_history(&id).await.unwrap();
    assert_eq!(history[5].event_type, JOURNAL_RECORD_LOST_EVENT);
    assert_matches_reference(&digest, &history);
    assert_eq!(digest.last_user_message(), Some(5));
    assert_eq!(digest.has_turn_terminal("t", "turn.completed"), Some(true));
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn journal_salvages_two_records_glued_onto_one_line_as_a_run_of_two() {
    let (root, id, path) = seed_journal("todex-salvage-glued", 6).await;
    let original = fs::read_to_string(&path).unwrap();
    let mut lines = original.lines().map(str::to_owned).collect::<Vec<_>>();
    let glued = format!("{}{}", lines[2], lines[3]);
    lines.splice(2..4, [glued]);
    write_lines(&path, &lines);
    let store = ConversationStore::new(root.clone()).await.unwrap();

    let history = store.complete_history(&id).await.unwrap();
    assert_eq!(
        history
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6]
    );
    assert_eq!(lost_runs(&history), vec![(3, 3, 2), (4, 3, 2)]);
    assert_eq!(corrupt_copies(&path).len(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn journal_salvages_separate_corrupt_runs_and_a_corrupt_tail() {
    let (root, id, path) = seed_journal("todex-salvage-runs", 12).await;
    let original = fs::read_to_string(&path).unwrap();
    let mut lines = original.lines().map(str::to_owned).collect::<Vec<_>>();
    let first = decode_journal_record(lines[0].as_bytes(), &id).unwrap();
    // Run one: sequences 2..=3 (garbage, then a repeat of sequence 1).
    lines[1] = "not json".to_owned();
    lines[2] = lines[0].clone();
    // Run two: sequence 7 torn mid-record.
    lines[6].truncate(40);
    // Run three: sequence 9 carries a damaged sequence number far ahead,
    // which must not swallow the records after it.
    let mut damaged: Value = serde_json::from_str(&lines[8]).unwrap();
    damaged["s"] = json!(1_000_000_000u64);
    lines[8] = damaged.to_string();
    // Unbounded tail: nothing valid follows, so it is cut, not salvaged.
    lines.push("{\"schemaVersion\":2,\"sequ".to_owned());
    let corrupt = write_lines(&path, &lines);
    let store = ConversationStore::new(root.clone()).await.unwrap();

    let history = store.complete_history(&id).await.unwrap();
    assert_eq!(
        history
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        (1..=12).collect::<Vec<_>>()
    );
    assert_eq!(
        lost_runs(&history),
        vec![(2, 2, 2), (3, 2, 2), (7, 7, 1), (9, 9, 1)]
    );
    // A run at the start of the journal keeps the first record's time.
    assert_eq!(history[1].time, first.time);
    let copies = corrupt_copies(&path);
    assert_eq!(copies.len(), 1);
    assert_eq!(fs::read(&copies[0]).unwrap(), corrupt);
    let repaired = fs::read_to_string(&path).unwrap();
    assert_eq!(repaired.lines().count(), 12);
    assert!(repaired.ends_with('\n'));
    assert_eq!(repaired.lines().last(), original.lines().last());

    let page = store.replay_before(&id, u64::MAX, 4).await.unwrap();
    assert_eq!(sequences(&page), vec![9, 10, 11, 12]);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn journal_salvages_a_corrupt_first_record() {
    let (root, id, path) = seed_journal("todex-salvage-first", 3).await;
    let original = fs::read_to_string(&path).unwrap();
    let mut lines = original.lines().map(str::to_owned).collect::<Vec<_>>();
    lines[0] = "}".to_owned();
    write_lines(&path, &lines);
    let store = ConversationStore::new(root.clone()).await.unwrap();

    let page = store.replay(&id, 0, 10).await.unwrap();
    assert_eq!(sequences(&page), vec![1, 2, 3]);
    assert_eq!(lost_runs(&page.events), vec![(1, 1, 1)]);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_valid_journal_is_never_rewritten() {
    let (root, id, path) = seed_journal("todex-salvage-clean", 25).await;
    let original = fs::read(&path).unwrap();
    let store = ConversationStore::new(root.clone()).await.unwrap();

    let (manifest, history) = store.recover_with_history(&id).await.unwrap();
    assert_eq!(manifest.last_sequence, 25);
    assert_eq!(history.len(), 25);
    assert_eq!(
        sequences(&store.replay(&id, 0, 100).await.unwrap()),
        (1..=25).collect::<Vec<_>>()
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    assert!(corrupt_copies(&path).is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn every_journal_record_is_larger_than_the_salvage_minimum() {
    let smallest = ConversationEvent::new(Uuid::new_v4().to_string(), 1, "a", Value::Null);
    assert!(serde_json::to_vec(&smallest).unwrap().len() > MIN_JOURNAL_RECORD_BYTES);
}

#[tokio::test]
async fn append_recovers_a_journal_record_written_before_manifest_update() {
    let root = temp_dir("todex-conversation-append-recovery");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            workspace,
            None,
            None,
        ))
        .await
        .unwrap();
    let orphaned = ConversationEvent::new(
        &manifest.id,
        1,
        "provider.event",
        json!({ "source": "crash-window" }),
    );
    fs::write(
        root.join("conversations")
            .join(&manifest.id)
            .join(EVENTS_FILE),
        format!("{}\n", serde_json::to_string(&orphaned).unwrap()),
    )
    .unwrap();

    let appended = store
        .append(&manifest.id, "provider.event", json!({ "source": "next" }))
        .await
        .unwrap();
    assert_eq!(appended.sequence, 2);
    assert_eq!(store.get(&manifest.id).await.unwrap().last_sequence, 2);
    assert_eq!(
        store
            .replay(&manifest.id, 0, 10)
            .await
            .unwrap()
            .events
            .len(),
        2
    );
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn recovery_rewrites_the_manifest_only_when_the_journal_changed_it() {
    let root = temp_dir("todex-recover-no-rewrite");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    for event_type in ["turn.started", "turn.completed"] {
        store
            .append(&manifest.id, event_type, json!({ "turnId": "t" }))
            .await
            .unwrap();
    }
    let directory = root.join("conversations").join(&manifest.id);
    fs::remove_file(directory.join(SNAPSHOT_FILE)).unwrap();

    // In step with its journal: nothing is written.
    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    restarted.recover_with_history(&manifest.id).await.unwrap();
    assert!(!directory.join(SNAPSHOT_FILE).exists());

    // Behind its journal: recovery persists both files again.
    let mut stale: ConversationManifest =
        serde_json::from_slice(&fs::read(directory.join(MANIFEST_FILE)).unwrap()).unwrap();
    stale.last_sequence -= 1;
    fs::write(
        directory.join(MANIFEST_FILE),
        serde_json::to_vec(&stale).unwrap(),
    )
    .unwrap();
    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    let (recovered, _) = restarted.recover_with_history(&manifest.id).await.unwrap();
    assert_eq!(recovered.last_sequence, 2);
    assert!(directory.join(SNAPSHOT_FILE).exists());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn journal_namespace_events_cannot_be_appended() {
    let root = temp_dir("todex-journal-namespace");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    for event_type in [
        JOURNAL_RECORD_LOST_EVENT,
        JOURNAL_COMPACTED_EVENT,
        "journal.anything",
    ] {
        assert!(matches!(
            store.append(&manifest.id, event_type, json!({})).await,
            Err(AppError::InvalidRequest(_))
        ));
    }
    fs::remove_dir_all(root).unwrap();
}

async fn delta(
    store: &ConversationStore,
    hub: &ConversationEventHub,
    id: &str,
    event_type: &str,
    block: &str,
    text: &str,
) {
    let payload = json!({ "delta": text, "block": { "id": block } });
    let fragment = DeltaFragment::from_payload(&payload, &["/delta"], None).unwrap();
    store
        .append_delta_and_publish(id, event_type, payload, fragment, hub)
        .await
        .unwrap();
}

#[tokio::test]
async fn coalesced_deltas_flush_in_order_before_any_other_event() {
    let root = temp_dir("todex-delta-order");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    let id = conversation.id.as_str();
    let hub = ConversationEventHub::default();
    let mut receiver = hub.subscribe(id);
    for text in ["He", "ll", "o"] {
        delta(&store, &hub, id, "message.delta", "a", text).await;
    }
    delta(&store, &hub, id, "thought.delta", "a", "hmm").await;
    delta(&store, &hub, id, "message.delta", "b", "x").await;
    delta(&store, &hub, id, "message.delta", "b", "y").await;
    store
        .append_and_publish(id, "turn.completed", json!({ "turnId": "t" }), &hub)
        .await
        .unwrap();

    let expected = [
        ("message.delta", json!("Hello")),
        ("thought.delta", json!("hmm")),
        ("message.delta", json!("xy")),
        ("turn.completed", Value::Null),
    ];
    let history = store.complete_history(id).await.unwrap();
    assert_eq!(history.len(), expected.len());
    for (index, (event_type, text)) in expected.iter().enumerate() {
        let journalled = &history[index];
        let published = receiver.recv().await.unwrap();
        assert_eq!(journalled.sequence, index as u64 + 1);
        assert_eq!(journalled.event_type, *event_type);
        assert_eq!(journalled.payload["delta"], *text);
        assert_eq!(published.sequence, journalled.sequence);
        assert_eq!(published.payload, journalled.payload);
    }
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn the_cached_file_listing_follows_appends_rotations_seals_and_outside_writes() {
    let root = temp_dir("todex-file-list-cache");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let directory = store.directory(&id).unwrap();
    let cached = || store.file_lists.with(&id, |files| files.clone());
    let listed = || async { journal_files(&directory).await.unwrap() };
    store
        .append(&id, "turn.started", json!({"turnId": "t1"}))
        .await
        .unwrap();
    // The append left the listing it wrote behind, matching the disk.
    assert_eq!(cached(), Some(listed().await));
    store.seal_active_for_tests(&id).await.unwrap();
    assert_eq!(cached(), None);
    store
        .append(&id, "turn.completed", json!({"turnId": "t1"}))
        .await
        .unwrap();
    assert_eq!(cached(), Some(listed().await));
    assert_eq!(listed().await.len(), 2);
    assert_eq!(store.seal_all_for_tests(&id).await.unwrap(), 1);
    store
        .append(&id, "turn.started", json!({"turnId": "t2"}))
        .await
        .unwrap();
    assert_eq!(cached(), Some(listed().await));
    assert!(listed().await[0].is_sealed_segment());
    // A write behind the store's back changes the active file's size:
    // the next use lists the directory again.
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(directory.join(EVENTS_FILE))
        .unwrap();
    std::io::Write::write_all(&mut file, b"\n").unwrap();
    drop(file);
    let _guard = store.lock(&id).await;
    assert_eq!(
        store.files_locked(&id, &directory).await.unwrap(),
        listed().await
    );
    drop(_guard);
    assert_eq!(store.complete_history(&id).await.unwrap().len(), 3);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_thousand_keyed_deltas_journal_and_publish_their_exact_text() {
    let root = temp_dir("todex-delta-thousand");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    let id = conversation.id.as_str();
    let hub = ConversationEventHub::default();
    let mut live = hub.subscribe(id);
    let template = json!({"role": "assistant", "turnId": "t1",
                          "block": {"category": "assistant_final", "id": "item-1"}});
    let fragments: Vec<String> = (0..1000)
        .map(|index| format!("<{index:04}>{}", "é".repeat(20)))
        .collect();
    for text in &fragments {
        let mut payload = template.clone();
        payload["delta"] = json!(text);
        store
            .append_delta_and_publish(
                id,
                "message.delta",
                payload,
                DeltaFragment::keyed("item-1", &["/delta"]),
                &hub,
            )
            .await
            .unwrap();
    }
    store
        .append_and_publish(id, "turn.completed", json!({"turnId": "t1"}), &hub)
        .await
        .unwrap();
    let journalled = store.complete_history(id).await.unwrap();
    let (deltas, last) = journalled.split_at(journalled.len() - 1);
    assert_eq!(last[0].event_type, "turn.completed");
    // Every merged event is the template carrying a run of consecutive
    // fragments, in order, within the size limit.
    let mut next = 0;
    for event in deltas {
        assert_eq!(event.event_type, "message.delta");
        let text = event.payload["delta"].as_str().unwrap();
        assert!(text.len() <= super::super::coalesce::DELTA_COALESCE_MAX_BYTES);
        let mut rest = text;
        while !rest.is_empty() {
            rest = rest.strip_prefix(fragments[next].as_str()).unwrap();
            next += 1;
        }
        let mut expected = template.clone();
        expected["delta"] = json!(text);
        assert_eq!(event.payload, expected);
    }
    assert_eq!(next, fragments.len());
    assert!(deltas.len() < 100, "{} merged events", deltas.len());
    // Live receivers got exactly what was journalled.
    for event in &journalled {
        let published = live.recv().await.unwrap();
        assert_eq!(
            serde_json::to_vec(&**published).unwrap(),
            serde_json::to_vec(event).unwrap()
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn coalesced_delta_is_published_when_its_window_expires() {
    let root = temp_dir("todex-delta-window");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let conversation = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    let hub = ConversationEventHub::default();
    let mut receiver = hub.subscribe(&conversation.id);
    delta(&store, &hub, &conversation.id, "message.delta", "a", "tail").await;
    let published = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("window expiry must publish the buffered fragment")
        .unwrap();
    assert_eq!(published.payload["delta"], "tail");
    assert_eq!(store.get(&conversation.id).await.unwrap().last_sequence, 1);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn open_delta_windows_are_journalled_on_shutdown_and_before_reads() {
    let root = temp_dir("todex-delta-flush");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let hub = ConversationEventHub::default();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let conversation = store
            .create(ConversationManifest::new(
                ProviderKind::Codex,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap();
        delta(&store, &hub, &conversation.id, "message.delta", "a", "x").await;
        ids.push(conversation.id);
    }
    store.flush_pending_deltas().await;
    assert_eq!(store.get(&ids[0]).await.unwrap().last_sequence, 1);
    assert_eq!(store.get(&ids[1]).await.unwrap().last_sequence, 1);

    delta(&store, &hub, &ids[0], "message.delta", "a", "y").await;
    let replay = store.replay(&ids[0], 0, 10).await.unwrap();
    assert_eq!(replay.events.len(), 2);
    assert_eq!(replay.events[1].payload["delta"], "y");
    fs::remove_dir_all(root).unwrap();
}

/// Append `count` records padded so the active segment rotates several
/// times at the test segment size, then return the store and directory.
async fn segmented_journal(
    prefix: &str,
    count: u64,
) -> (PathBuf, ConversationStore, String, PathBuf) {
    let root = temp_dir(prefix);
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    // ~8.5 KiB per record: about sixteen records per test segment.
    let payload = json!({ "pad": "x".repeat(8 * 1024) });
    for _ in 0..count {
        store
            .append(&manifest.id, "provider.event", payload.clone())
            .await
            .unwrap();
    }
    // Shut down like the server does: a still-dirty manifest leaves the
    // flush timer to rewrite it after callers drop the store, racing a
    // restarted store's recovery (Windows denies the replace).
    store.flush_pending_deltas().await;
    let directory = root.join("conversations").join(&manifest.id);
    (root, store, manifest.id, directory)
}

#[tokio::test]
async fn journal_files_orders_segments_and_ignores_non_journal_files() {
    let root = temp_dir("todex-journal-files");
    let directory = root.join("conversations").join("files");
    fs::create_dir_all(&directory).unwrap();
    for name in [
        "events.000010.jsonl",
        "events.jsonl",
        "events.000002.jsonl",
        "events.corrupt.20260101T000000.000Z.jsonl",
        ".events.deadbeef.tmp",
        "manifest.json",
        "events.notanumber.jsonl",
    ] {
        fs::write(directory.join(name), b"x\n").unwrap();
    }
    let files = journal_files(&directory).await.unwrap();
    assert_eq!(
        files
            .iter()
            .map(|file| file.name.as_str())
            .collect::<Vec<_>>(),
        vec!["events.000002.jsonl", "events.000010.jsonl", "events.jsonl"]
    );
    assert_eq!(sealed_segment_number("events.000042.jsonl"), Some(42));
    assert_eq!(sealed_segment_number("events.jsonl"), None);
    assert_eq!(sealed_segment_number("events.corrupt.x.jsonl"), None);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn append_seals_a_full_segment_and_keeps_sequences_global() {
    // 40 records of ~16 KiB seal two test segments (128 KiB each).
    let (root, store, id, directory) = segmented_journal("todex-seal", 40).await;
    let files = journal_files(&directory).await.unwrap();
    let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["events.000001.jsonl", "events.000002.jsonl", "events.jsonl"]
    );
    assert!(files[0].bytes >= journal_segment_bytes());
    assert!(files[1].bytes >= journal_segment_bytes());
    assert!(files[2].bytes < journal_segment_bytes());
    assert_eq!(store.get(&id).await.unwrap().last_sequence, 40);

    // Replay crosses the sealed/active boundary with global sequences.
    let page = store.replay(&id, 14, 4).await.unwrap();
    assert_eq!(sequences(&page), vec![15, 16, 17, 18]);
    let tail = store.replay_before(&id, u64::MAX, 6).await.unwrap();
    assert_eq!(sequences(&tail), (35..=40).collect::<Vec<_>>());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn restart_indexes_and_replays_a_segmented_journal() {
    let (root, store, id, _directory) = segmented_journal("todex-seal-cold", 40).await;
    drop(store);

    // A restarted store cold-indexes every segment; the index must track
    // more than one file and replay must validate across the boundary.
    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    let (manifest, history) = restarted.recover_with_history(&id).await.unwrap();
    assert_eq!(manifest.last_sequence, 40);
    assert_eq!(history.len(), 40);
    assert_eq!(
        history
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        (1..=40).collect::<Vec<_>>()
    );
    {
        let index = restarted.test_index(&id);
        assert!(index.files.len() >= 3);
        let segments: std::collections::BTreeSet<usize> = index
            .parts
            .iter()
            .filter_map(|part| match part {
                IndexPart::Plain { file, .. } => Some(*file),
                IndexPart::Sealed(_) => None,
            })
            .collect();
        assert!(segments.len() >= 3, "records must span sealed segments");
    }
    // A fresh store with no index yet builds it from the segment scan.
    let cold = ConversationStore::new(root.clone()).await.unwrap();
    let page = cold.replay(&id, 0, 40).await.unwrap();
    assert_eq!(sequences(&page), (1..=40).collect::<Vec<_>>());
    assert!(!cold.test_index(&id).fully_validated);
    let before = cold.replay_before(&id, 20, 6).await.unwrap();
    assert_eq!(sequences(&before), (15..=20).collect::<Vec<_>>());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn append_recreates_the_active_segment_lost_between_rename_and_create() {
    let (root, store, id, directory) = segmented_journal("todex-seal-crash", 24).await;
    assert!(directory.join("events.000001.jsonl").exists());
    // The journal ends in a sealed segment — the crash window between
    // sealing the active file and creating its replacement, or losing
    // the whole active file. Sequences continue from the sealed tail
    // (records the lost file held are gone, as the manifest learns too).
    fs::remove_file(directory.join(EVENTS_FILE)).unwrap();

    let appended = store
        .append(&id, "turn.completed", json!({ "turnId": "t" }))
        .await
        .unwrap();
    assert_eq!(appended.sequence, 17);
    assert!(directory.join(EVENTS_FILE).exists());
    assert!(directory.join("events.000001.jsonl").exists());
    let page = store.replay(&id, 14, 4).await.unwrap();
    assert_eq!(sequences(&page), vec![15, 16, 17]);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn recovery_cuts_a_torn_active_tail_and_keeps_sealed_segments() {
    let (root, store, id, directory) = segmented_journal("todex-seal-torn", 24).await;
    let sealed = directory.join("events.000001.jsonl");
    let sealed_bytes = fs::read(&sealed).unwrap();
    drop(store);

    // A torn write tail in the active file only: the sealed segments are
    // untouched and the appended garbage is quarantined.
    let mut active = fs::read(directory.join(EVENTS_FILE)).unwrap();
    active.extend_from_slice(b"{\"schemaVersion\":2,\"sequence\":25");
    fs::write(directory.join(EVENTS_FILE), &active).unwrap();
    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    let tail = restarted.replay_before(&id, u64::MAX, 5).await.unwrap();
    assert_eq!(sequences(&tail), (20..=24).collect::<Vec<_>>());
    assert_eq!(fs::read(&sealed).unwrap(), sealed_bytes);
    assert_eq!(corrupt_copies(&directory.join(EVENTS_FILE)).len(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn salvage_rewrites_sealed_interior_damage_into_the_active_file() {
    let (root, store, id, directory) = segmented_journal("todex-seal-salvage", 24).await;
    drop(store);

    // Corrupt a record inside the sealed file: salvage rewrites that
    // file only, keeps every sequence occupied by a record or a
    // placeholder, and leaves the other files untouched.
    let sealed = directory.join("events.000001.jsonl");
    let raw = fs::read_to_string(&sealed).unwrap();
    let mut lines = raw.lines().map(str::to_owned).collect::<Vec<_>>();
    lines[3] = "garbage".to_owned();
    fs::write(&sealed, format!("{}\n", lines.join("\n"))).unwrap();

    let restarted = ConversationStore::new(root.clone()).await.unwrap();
    let history = restarted.complete_history(&id).await.unwrap();
    assert_eq!(
        history
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        (1..=24).collect::<Vec<_>>()
    );
    assert_eq!(lost_runs(&history), vec![(4, 4, 1)]);
    // Per-file salvage: the sealed file is rewritten in place and the
    // backup holds only that file's original bytes.
    let names: Vec<String> = journal_files(&directory)
        .await
        .unwrap()
        .into_iter()
        .map(|file| file.name)
        .collect();
    assert!(
        names.contains(&"events.000001.jsonl".to_owned()),
        "{names:?}"
    );
    assert_eq!(names.last().map(String::as_str), Some(EVENTS_FILE));
    let copies = corrupt_copies(&directory.join(EVENTS_FILE));
    assert_eq!(copies.len(), 1);
    assert_eq!(
        fs::read_to_string(&copies[0]).unwrap(),
        format!("{}\n", lines.join("\n"))
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn user_messages_batches_shared_sealed_frames_copied_frames_and_budget() {
    use crate::conversation::e2e_support::{client_keys, client_view};

    let root = temp_dir("todex-user-messages-batch");
    let keys = crate::history_keys::HistoryKeys::load(&root, None).unwrap();
    keys.recipients()
        .register_device("dev_a", &crate::history_keys::test_support::recipient(1))
        .unwrap();
    let store = ConversationStore::open(root.clone(), keys.clone())
        .await
        .unwrap();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            Some("turns".to_owned()),
            None,
        ))
        .await
        .unwrap();
    let id = manifest.id.clone();

    // Write enough user messages and non-user events to share sealed frames
    // across turns, then seal them into compressed `.seg` files and add more
    // prompts in the active plaintext file.
    let mut prompt_seqs = Vec::new();
    for index in 0..16u64 {
        let user = store
            .append(
                &id,
                "message.created",
                json!({
                    "role": "user",
                    "content": format!("sealed-prompt-{index}"),
                    "pad": "a".repeat(2048),
                }),
            )
            .await
            .unwrap();
        prompt_seqs.push(user.sequence);
        store
            .append(
                &id,
                "tool.completed",
                json!({ "toolCallId": format!("tc-{index}"), "output": "x".repeat(4096) }),
            )
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    assert!(store.seal_all_for_tests(&id).await.unwrap() >= 1);
    for index in 16..20u64 {
        let user = store
            .append(
                &id,
                "message.created",
                json!({
                    "role": "user",
                    "content": format!("active-prompt-{index}"),
                }),
            )
            .await
            .unwrap();
        prompt_seqs.push(user.sequence);
    }

    // Cold read through batched user_messages spans sealed + active files and
    // deduplicates shared sealed frames.
    let restarted = ConversationStore::open(root.clone(), keys.clone())
        .await
        .unwrap();
    let page = restarted
        .user_messages(&id, 0, None, 50, ReplayDetail::Summary)
        .await
        .unwrap();
    assert_eq!(page.sequences.as_slice(), prompt_seqs.as_slice());
    assert_eq!(
        page.events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        prompt_seqs
    );
    assert!(!page.has_more);
    assert_eq!(page.before_sequence, 0);
    assert!(!page.frames.is_empty());
    assert!(
        page.frames.len() < 16,
        "sealed turns sharing a frame should share one wire frame entry"
    );
    let opened = client_keys(&keys, &id, 1).await;
    let viewed = client_view(&opened, &page.events, &page.frames, true);
    assert_eq!(viewed[0].payload["content"], "sealed-prompt-0");
    assert_eq!(viewed[15].payload["content"], "sealed-prompt-15");
    assert_eq!(viewed[19].payload["content"], "active-prompt-19");

    // Forking copies the sealed frames into `frames/<id>.json`; batched
    // `user_messages` loads and deduplicates those copied frames too.
    let fork_manifest = ConversationManifest::new(
        ProviderKind::Codex,
        root.clone(),
        Some("fork".to_owned()),
        None,
    );
    let fork_id = fork_manifest.id.clone();
    restarted
        .create_from_journal(
            &id,
            fork_manifest,
            None,
            None,
            |mut event, seq| {
                event.conversation_id = fork_id.clone();
                event.sequence = seq;
                event
            },
            |_| Vec::new(),
        )
        .await
        .unwrap();
    let fork_page = restarted
        .user_messages(&fork_id, 0, None, 50, ReplayDetail::Summary)
        .await
        .unwrap();
    assert_eq!(fork_page.events.len(), prompt_seqs.len());
    assert!(!fork_page.frames.is_empty());
    let fork_opened = client_keys(&keys, &fork_id, 1).await;
    let fork_viewed = client_view(&fork_opened, &fork_page.events, &fork_page.frames, true);
    assert_eq!(fork_viewed[0].payload["content"], "sealed-prompt-0");
    assert_eq!(fork_viewed[19].payload["content"], "active-prompt-19");

    // Budget boundary: ~600 KiB plaintext user messages force a descending
    // budget cutoff (< 8 MiB page budget) with exact `has_more` / `before_sequence`.
    let plain_root = temp_dir("todex-user-messages-budget");
    let plain_store = ConversationStore::new(plain_root.clone()).await.unwrap();
    let plain_id = plain_store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            plain_root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let big = "z".repeat(600 * 1024);
    let mut big_seqs = Vec::new();
    for index in 0..18u64 {
        let ev = plain_store
            .append(
                &plain_id,
                "message.created",
                json!({ "role": "user", "content": format!("big-{index}"), "pad": big }),
            )
            .await
            .unwrap();
        big_seqs.push(ev.sequence);
    }
    let first_page = plain_store
        .user_messages(&plain_id, 0, None, 50, ReplayDetail::Full)
        .await
        .unwrap();
    assert!(first_page.has_more);
    assert!(first_page.events.len() < big_seqs.len());
    assert!(!first_page.events.is_empty());
    assert_eq!(
        first_page.before_sequence,
        first_page.events[0].sequence - 1
    );
    let mut collected: Vec<u64> = first_page.events.iter().map(|e| e.sequence).collect();
    let mut cursor = first_page.before_sequence;
    while cursor > 0 {
        let next = plain_store
            .user_messages(&plain_id, 0, Some(cursor), 50, ReplayDetail::Full)
            .await
            .unwrap();
        collected.splice(0..0, next.events.iter().map(|e| e.sequence));
        if !next.has_more {
            break;
        }
        cursor = next.before_sequence;
    }
    assert_eq!(collected, big_seqs);

    // Self-healing retry: corrupting a plaintext record behind a fast index
    // causes `user_messages` to trigger `validate_journal_locked`, salvage the
    // damaged record, and return the surviving prompts cleanly.
    let heal_root = temp_dir("todex-user-messages-heal");
    let heal_store = ConversationStore::new(heal_root.clone()).await.unwrap();
    let heal_id = heal_store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            heal_root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    for index in 1..=6u64 {
        heal_store
            .append(
                &heal_id,
                "message.created",
                json!({ "role": "user", "content": format!("p-{index}") }),
            )
            .await
            .unwrap();
    }
    let heal_active = heal_root
        .join("conversations")
        .join(&heal_id)
        .join(EVENTS_FILE);
    // Warm cold index (fast scan only validates first & last records).
    let heal_cold = ConversationStore::new(heal_root.clone()).await.unwrap();
    let _ = heal_cold
        .replay_before(&heal_id, u64::MAX, 1)
        .await
        .unwrap();
    assert!(!heal_cold.test_index(&heal_id).fully_validated);
    // Corrupt interior record #3 in place while keeping the same byte length so
    // the fast index hits a decode error and triggers `validate_journal_locked`.
    let mut raw = fs::read(&heal_active).unwrap();
    let mut lines: Vec<Vec<u8>> = raw
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    let len = lines[2].len();
    lines[2] = vec![b'!'; len];
    raw.clear();
    for line in lines {
        raw.extend_from_slice(&line);
        raw.push(b'\n');
    }
    fs::write(&heal_active, &raw).unwrap();
    let healed = heal_cold
        .user_messages(&heal_id, 0, None, 20, ReplayDetail::Full)
        .await
        .unwrap();
    let healed_seqs: Vec<u64> = healed.events.iter().map(|e| e.sequence).collect();
    assert_eq!(healed_seqs, vec![1, 2, 4, 5, 6]);

    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(plain_root).unwrap();
    fs::remove_dir_all(heal_root).unwrap();
}

#[tokio::test]
async fn advance_read_skips_unchanged_snapshot_write_and_repairs_stale_or_missing() {
    let root = temp_dir("todex-conv02-snapshot");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let manifest = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap();
    let id = manifest.id.clone();
    // Append a status-changing sequence so manifest and snapshot are synced on disk.
    store
        .append(&id, "turn.started", json!({ "turnId": "t1" }))
        .await
        .unwrap();
    store
        .append(&id, "turn.completed", json!({ "turnId": "t1" }))
        .await
        .unwrap();

    let snapshot_path = root.join("conversations").join(&id).join(SNAPSHOT_FILE);
    #[cfg(unix)]
    let inode_of = |path: &Path| {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).unwrap().ino()
    };
    #[cfg(unix)]
    let snap_inode = inode_of(&snapshot_path);
    let snap_bytes = fs::read(&snapshot_path).unwrap();

    // Warm cache: `advance_read` only changes `readSequence`, not the snapshot,
    // so `snapshot.json` must not be rewritten (0 snapshot write attempts).
    let attempts_before = store.snapshot_write_attempts();
    assert_eq!(store.advance_read(&id, 1).await.unwrap(), (1, true));
    assert_eq!(store.snapshot_write_attempts(), attempts_before);
    assert_eq!(fs::read(&snapshot_path).unwrap(), snap_bytes);
    #[cfg(unix)]
    assert_eq!(inode_of(&snapshot_path), snap_inode);

    // Warm cache + external deletion of `snapshot.json`: next `advance_read`
    // detects the missing file via lightweight `stat` and repairs it.
    fs::remove_file(&snapshot_path).unwrap();
    assert!(!snapshot_path.exists());
    assert_eq!(store.advance_read(&id, 2).await.unwrap(), (2, true));
    assert_eq!(store.snapshot_write_attempts(), attempts_before + 1);
    assert!(snapshot_path.exists());
    let warm_repaired: ConversationSnapshot =
        serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(warm_repaired.last_sequence, 2);

    // Warm cache + external modification of `snapshot.json`: next `advance_read`
    // detects the stamp mismatch and repairs it back to valid JSON.
    store
        .append(&id, "turn.started", json!({ "turnId": "t2" }))
        .await
        .unwrap();
    store
        .append(&id, "turn.completed", json!({ "turnId": "t2" }))
        .await
        .unwrap();
    fs::write(&snapshot_path, b"{\"corrupted\":true}\n").unwrap();
    assert_eq!(store.advance_read(&id, 3).await.unwrap(), (3, true));
    let mod_repaired: ConversationSnapshot =
        serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(mod_repaired.last_sequence, 4);

    // Snapshot write failure marks `snapshot_dirty = true` and leaves the
    // error propagated; `flush_manifest_locked` repairs `snapshot.json`.
    store
        .append(&id, "provider.event", json!({ "n": 5 }))
        .await
        .unwrap();
    store.fail_next_snapshot_write();
    assert!(store.advance_read(&id, 4).await.is_err());
    let stale_before_flush: ConversationSnapshot =
        serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(stale_before_flush.last_sequence, 4);
    {
        let _guard = store.lock(&id).await;
        store.flush_manifest_locked(&id).await.unwrap();
    }
    let repaired_after_flush: ConversationSnapshot =
        serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(repaired_after_flush.last_sequence, 5);

    // Cold restart: `persisted_snapshot` starts `None`; `write_atomic_json_if_changed`
    // sees matching bytes and skips the rewrite.
    #[cfg(unix)]
    let snap_inode = inode_of(&snapshot_path);
    let snap_bytes = fs::read(&snapshot_path).unwrap();
    let cold = ConversationStore::new(root.clone()).await.unwrap();
    assert_eq!(cold.advance_read(&id, 5).await.unwrap(), (5, true));
    assert_eq!(fs::read(&snapshot_path).unwrap(), snap_bytes);
    #[cfg(unix)]
    assert_eq!(inode_of(&snapshot_path), snap_inode);

    // Missing snapshot on a cold cache miss is repaired when `persist_manifest_locked` runs.
    fs::remove_file(&snapshot_path).unwrap();
    assert!(!snapshot_path.exists());
    let cold_missing = ConversationStore::new(root.clone()).await.unwrap();
    cold_missing
        .set_schedule(
            &id,
            Some(crate::conversation::ConversationSchedule {
                at: Timestamp::now(),
                interrupted: false,
            }),
        )
        .await
        .unwrap();
    assert!(snapshot_path.exists());
    let repaired: ConversationSnapshot =
        serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(repaired.last_sequence, 5);

    // After a non-status-changing append + `flush_manifest_locked` (which only
    // writes `manifest.json`), `persisted_snapshot` is older than the manifest,
    // so `advance_read` must write the updated snapshot.
    cold_missing
        .append(&id, "provider.event", json!({ "n": 6 }))
        .await
        .unwrap();
    {
        let _guard = cold_missing.lock(&id).await;
        cold_missing.flush_manifest_locked(&id).await.unwrap();
    }
    let before_advance: ConversationSnapshot =
        serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(before_advance.last_sequence, 5);
    assert_eq!(cold_missing.advance_read(&id, 6).await.unwrap(), (6, true));
    let after_advance: ConversationSnapshot =
        serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(after_advance.last_sequence, 6);

    // Manifest write failure BEFORE reaching the snapshot stamp check must
    // still mark `snapshot_dirty = true` so `flush_manifest_locked` repairs an
    // externally deleted `snapshot.json` even when snapshot fields didn't change.
    cold_missing
        .append(&id, "turn.started", json!({ "turnId": "t3" }))
        .await
        .unwrap();
    cold_missing
        .append(&id, "turn.completed", json!({ "turnId": "t3" }))
        .await
        .unwrap();
    // Warm-cache normal `advance_read` performs 0 snapshot writes/fsyncs.
    let warm_attempts_before = cold_missing.snapshot_write_attempts();
    assert_eq!(cold_missing.advance_read(&id, 7).await.unwrap(), (7, true));
    assert_eq!(cold_missing.snapshot_write_attempts(), warm_attempts_before);

    fs::remove_file(&snapshot_path).unwrap();
    assert!(!snapshot_path.exists());
    cold_missing.fail_next_manifest_write();
    assert!(cold_missing.advance_read(&id, 8).await.is_err());
    assert!(!snapshot_path.exists());
    {
        let _guard = cold_missing.lock(&id).await;
        cold_missing.flush_manifest_locked(&id).await.unwrap();
    }
    assert!(snapshot_path.exists());
    let repaired_after_manifest_err: ConversationSnapshot =
        serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    assert_eq!(repaired_after_manifest_err.last_sequence, 8);

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn read_last_event_handles_short_long_trailing_blanks_unterminated_and_oversized() {
    let root = temp_dir("todex-tail-window");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let directory = root.join("conversations").join(&id);
    let active = directory.join(EVENTS_FILE);

    let fixed_time = jiff::Timestamp::now();
    let encode = |seq: u64, payload: Value| {
        let mut ev = ConversationEvent::new(&id, seq, "provider.event", payload);
        ev.time = fixed_time;
        encode_record(&ev).unwrap()
    };

    // 1. Short final record in a >128 KiB file (fits in initial 64 KiB window).
    let mut bytes = Vec::new();
    for seq in 1..=20u64 {
        bytes.extend(encode(seq, json!({ "pad": "a".repeat(8 * 1024) })));
        bytes.push(b'\n');
    }
    bytes.extend(encode(21, json!({ "short": true })));
    bytes.push(b'\n');
    fs::write(&active, &bytes).unwrap();
    store.forget_journal_caches_locked(&id);
    let (tail, terminated) = store.journal_tail(&id).await.unwrap();
    assert_eq!(tail.unwrap().sequence, 21);
    assert!(terminated);

    // 2. Long final record (~120 KiB, > 64 KiB initial window), newline-terminated.
    bytes.extend(encode(22, json!({ "pad": "b".repeat(120 * 1024) })));
    bytes.push(b'\n');
    fs::write(&active, &bytes).unwrap();
    store.forget_journal_caches_locked(&id);
    let (tail, terminated) = store.journal_tail(&id).await.unwrap();
    assert_eq!(tail.unwrap().sequence, 22);
    assert!(terminated);

    // 3. Long final record (~120 KiB) WITHOUT trailing newline (`terminated == false`).
    bytes.pop();
    fs::write(&active, &bytes).unwrap();
    store.forget_journal_caches_locked(&id);
    let (tail, terminated) = store.journal_tail(&id).await.unwrap();
    assert_eq!(tail.unwrap().sequence, 22);
    assert!(!terminated);

    // 4. >70 KiB of trailing blank lines after a normal record (widens from 64 KiB to 256 KiB).
    bytes.push(b'\n');
    bytes.extend(std::iter::repeat_n(b'\n', 75 * 1024));
    fs::write(&active, &bytes).unwrap();
    store.forget_journal_caches_locked(&id);
    let (tail, terminated) = store.journal_tail(&id).await.unwrap();
    assert_eq!(tail.unwrap().sequence, 22);
    assert!(terminated);

    // 5. Invalid JSON tail preserves `"journal tail is invalid"`.
    let mut invalid = bytes.clone();
    invalid.extend_from_slice(b"{not-json}\n");
    fs::write(&active, &invalid).unwrap();
    store.forget_journal_caches_locked(&id);
    let err = store.journal_tail(&id).await.unwrap_err().to_string();
    assert!(err.contains("journal tail is invalid"), "{err}");

    // 6. Oversized unterminated record (> MAX_RECORD_LINE_BYTES) preserves `"exceeds the payload limit"`.
    let mut oversized = encode(1, json!({ "ok": true }));
    oversized.push(b'\n');
    oversized.extend(std::iter::repeat_n(b'x', MAX_RECORD_LINE_BYTES + 1024));
    fs::write(&active, &oversized).unwrap();
    store.forget_journal_caches_locked(&id);
    let err = store.journal_tail(&id).await.unwrap_err().to_string();
    assert!(err.contains("exceeds the payload limit"), "{err}");

    // 7. Exact MAX_RECORD_LINE_BYTES boundary (both newline-terminated and
    //    unterminated) after an earlier record must include the preceding '\n'
    //    and succeed instead of returning Ok((None, _)) or Err.
    let prefix = encode(1, json!({ "first": true }));
    let empty_pad = encode(2, json!({ "pad": "" }));
    let pad_len = MAX_RECORD_LINE_BYTES - empty_pad.len();
    let max_record = encode(2, json!({ "pad": "m".repeat(pad_len) }));
    assert_eq!(max_record.len(), MAX_RECORD_LINE_BYTES);
    let mut exact_terminated = Vec::with_capacity(prefix.len() + 1 + max_record.len() + 1);
    exact_terminated.extend_from_slice(&prefix);
    exact_terminated.push(b'\n');
    exact_terminated.extend_from_slice(&max_record);
    exact_terminated.push(b'\n');
    fs::write(&active, &exact_terminated).unwrap();
    store.forget_journal_caches_locked(&id);
    let (tail, terminated) = store.journal_tail(&id).await.unwrap();
    assert_eq!(tail.unwrap().sequence, 2);
    assert!(terminated);

    exact_terminated.pop();
    fs::write(&active, &exact_terminated).unwrap();
    store.forget_journal_caches_locked(&id);
    let (tail, terminated) = store.journal_tail(&id).await.unwrap();
    assert_eq!(tail.unwrap().sequence, 2);
    assert!(!terminated);

    // 8. A newline-terminated record exceeding MAX_RECORD_LINE_BYTES by 1 byte
    //    (where `window == max_window < last.bytes` and discarding up to
    //    `first_newline` leaves no non-empty line) MUST return Err instead of
    //    treating a non-empty journal as empty (`Ok((None, true))`).
    let over_by_one = encode(2, json!({ "pad": "m".repeat(pad_len + 1) }));
    assert_eq!(over_by_one.len(), MAX_RECORD_LINE_BYTES + 1);
    let mut over_terminated = Vec::with_capacity(prefix.len() + 1 + over_by_one.len() + 1);
    over_terminated.extend_from_slice(&prefix);
    over_terminated.push(b'\n');
    over_terminated.extend_from_slice(&over_by_one);
    over_terminated.push(b'\n');
    fs::write(&active, &over_terminated).unwrap();
    store.forget_journal_caches_locked(&id);
    let err = store.journal_tail(&id).await.unwrap_err().to_string();
    assert!(err.contains("exceeds the payload limit"), "{err}");

    // 9. Trailing blank lines exceeding the max tail window on a non-empty
    //    journal must also return Err so recovery falls back to full scan.
    let mut huge_blanks = prefix.clone();
    huge_blanks.push(b'\n');
    huge_blanks.extend(std::iter::repeat_n(b'\n', MAX_RECORD_LINE_BYTES + 64));
    fs::write(&active, &huge_blanks).unwrap();
    store.forget_journal_caches_locked(&id);
    assert!(store.journal_tail(&id).await.is_err());

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn pending_delta_merges_with_next_append_and_append_many_in_one_write() {
    let root = temp_dir("todex-store04-delta-batch");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;

    let delta_hub = ConversationEventHub::default();
    let caller_hub = ConversationEventHub::default();
    let mut delta_rx = delta_hub.subscribe(&id);
    let mut caller_rx = caller_hub.subscribe(&id);

    // 1. Buffer a delta on `delta_hub`, then call `append_and_publish` on `caller_hub`.
    // Both must land in a SINGLE journal write, with per-entry hub delivery and
    // only the caller's event returned.
    store
        .append_delta_and_publish(
            &id,
            "message.delta",
            json!({ "turnId": "t1", "delta": "hello " }),
            DeltaFragment::keyed("b1", &["/delta"]),
            &delta_hub,
        )
        .await
        .unwrap();
    store
        .append_delta_and_publish(
            &id,
            "message.delta",
            json!({ "turnId": "t1", "delta": "world" }),
            DeltaFragment::keyed("b1", &["/delta"]),
            &delta_hub,
        )
        .await
        .unwrap();

    let writes_before = store.journal_writes_started();
    let returned = store
        .append_and_publish(
            &id,
            "turn.completed",
            json!({ "turnId": "t1" }),
            &caller_hub,
        )
        .await
        .unwrap();
    assert_eq!(
        store.journal_writes_started(),
        writes_before + 1,
        "pending delta + follow-up append must share one journal write and sync"
    );
    assert_eq!(returned.sequence, 2);
    assert_eq!(returned.event_type, "turn.completed");

    let delta_ev = delta_rx.try_recv().unwrap();
    assert_eq!(delta_ev.sequence, 1);
    assert_eq!(delta_ev.event_type, "message.delta");
    assert_eq!(delta_ev.payload["delta"], "hello world");
    assert!(delta_rx.try_recv().is_err());

    let caller_ev = caller_rx.try_recv().unwrap();
    assert_eq!(caller_ev.sequence, 2);
    assert_eq!(caller_ev.event_type, "turn.completed");
    assert!(caller_rx.try_recv().is_err());

    // 2. Buffer a delta and follow with `append_many_and_publish` on a shared hub.
    let shared_hub = ConversationEventHub::default();
    let mut shared_rx = shared_hub.subscribe(&id);
    store
        .append_delta_and_publish(
            &id,
            "thought.delta",
            json!({ "turnId": "t2", "delta": "thinking" }),
            DeltaFragment::keyed("th1", &["/delta"]),
            &shared_hub,
        )
        .await
        .unwrap();
    let writes_before = store.journal_writes_started();
    let batch_out = store
        .append_many_and_publish(
            &id,
            vec![
                ("provider.event".to_owned(), json!({ "step": 1 })),
                ("turn.completed".to_owned(), json!({ "turnId": "t2" })),
            ],
            &shared_hub,
        )
        .await
        .unwrap();
    assert_eq!(store.journal_writes_started(), writes_before + 1);
    assert_eq!(batch_out.len(), 2);
    assert_eq!(batch_out[0].sequence, 4);
    assert_eq!(batch_out[1].sequence, 5);
    assert_eq!(shared_rx.try_recv().unwrap().sequence, 3);
    assert_eq!(shared_rx.try_recv().unwrap().sequence, 4);
    assert_eq!(shared_rx.try_recv().unwrap().sequence, 5);

    // 3. Clean journal write failure publishes nothing AND restores the
    //    previously accepted pending delta so the next append emits it.
    store
        .append_delta_and_publish(
            &id,
            "message.delta",
            json!({ "turnId": "t3", "delta": "preserved" }),
            DeltaFragment::keyed("b2", &["/delta"]),
            &shared_hub,
        )
        .await
        .unwrap();
    store.fail_next_journal_write(12);
    assert!(store
        .append_and_publish(&id, "provider.event", json!({ "step": 2 }), &shared_hub)
        .await
        .is_err());
    assert!(shared_rx.try_recv().is_err());
    let next = store
        .append(&id, "provider.event", json!({ "recovered": true }))
        .await
        .unwrap();
    // Restored delta landed at seq 6 (and published to `shared_hub`), followed
    // by `recovered` at seq 7.
    let restored = shared_rx.try_recv().unwrap();
    assert_eq!(restored.sequence, 6);
    assert_eq!(restored.payload["delta"], "preserved");
    assert_eq!(next.sequence, 7);

    // 4. Status-changing pending delta falls back to a separate flush (2 writes).
    store
        .append_delta_and_publish(
            &id,
            "turn.started",
            json!({ "turnId": "t4", "delta": "x" }),
            DeltaFragment::keyed("ts", &["/delta"]),
            &shared_hub,
        )
        .await
        .unwrap();
    let writes_before = store.journal_writes_started();
    let after_status = store
        .append(&id, "provider.event", json!({ "after": true }))
        .await
        .unwrap();
    assert_eq!(
        store.journal_writes_started(),
        writes_before + 2,
        "status-changing pending delta must flush separately"
    );
    assert_eq!(after_status.sequence, 9);
    assert_eq!(
        store.get(&id).await.unwrap().status,
        ConversationStatus::Running
    );

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn merged_segment_rotation_uses_monotonic_shard_number_and_preserves_all_events() {
    let root = temp_dir("todex-store03-merged-rotation");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let dir = root.join("conversations").join(&id);

    // Create two small plain shards (`events.000001.jsonl` + `events.000002.jsonl`).
    for seq in 1..=5u64 {
        store
            .append(&id, "provider.event", json!({ "batch": 1, "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    assert!(dir.join("events.000001.jsonl").exists());

    for seq in 6..=10u64 {
        store
            .append(&id, "provider.event", json!({ "batch": 2, "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    assert!(dir.join("events.000002.jsonl").exists());

    // Seal/merge both small shards into a single `events.000001.seg`.
    assert_eq!(store.seal_all_for_tests(&id).await.unwrap(), 1);
    assert!(dir.join("events.000001.seg").exists());
    assert!(!dir.join("events.000002.seg").exists());
    assert!(!dir.join("events.000001.jsonl").exists());
    assert!(!dir.join("events.000002.jsonl").exists());

    // Append new events and rotate BEFORE the next seal: the rotated file MUST
    // be `events.000003.jsonl`, never reusing `events.000002.jsonl`.
    for seq in 11..=15u64 {
        store
            .append(&id, "provider.event", json!({ "batch": 3, "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    assert!(!dir.join("events.000002.jsonl").exists());
    assert!(dir.join("events.000003.jsonl").exists());

    // Reopen the store BEFORE sealing `events.000003.jsonl` so crash
    // reconciliation runs, and verify ALL old + new events survive.
    let reopened = ConversationStore::new(root.clone()).await.unwrap();
    let history = reopened.complete_history(&id).await.unwrap();
    assert_eq!(history.len(), 15);
    for (idx, event) in history.iter().enumerate() {
        assert_eq!(event.sequence, (idx + 1) as u64);
        assert_eq!(event.payload["n"], (idx + 1) as u64);
    }
    assert!(dir.join("events.000003.jsonl").exists());

    // Defense-in-depth: even if an older daemon had already reused
    // `events.000002.jsonl` for newer sequences (11..=15), reopening preserves it.
    fs::rename(
        dir.join("events.000003.jsonl"),
        dir.join("events.000002.jsonl"),
    )
    .unwrap();
    let legacy_reopened = ConversationStore::new(root.clone()).await.unwrap();
    let legacy_history = legacy_reopened.complete_history(&id).await.unwrap();
    assert_eq!(legacy_history.len(), 15);
    assert!(dir.join("events.000002.jsonl").exists());

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn append_batch_manifest_failure_publishes_once_and_journal_failure_restores_delta() {
    let root = temp_dir("todex-store04-faults");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;

    let delta_hub = ConversationEventHub::default();
    let caller_hub = ConversationEventHub::default();
    let mut delta_rx = delta_hub.subscribe(&id);
    let mut caller_rx = caller_hub.subscribe(&id);

    // 1. Journal commit succeeds + manifest write fails:
    //    - Both committed events ARE published to their respective hubs in
    //      strict sequence order while holding the conversation lock.
    //    - Exactly 1 journal write occurred (no duplicate write).
    store
        .append_delta_and_publish(
            &id,
            "message.delta",
            json!({ "turnId": "t1", "delta": "committed-text" }),
            DeltaFragment::keyed("blk-1", &["/delta"]),
            &delta_hub,
        )
        .await
        .unwrap();
    let writes_before = store.journal_writes_started();
    store.fail_next_manifest_write();
    let err = store
        .append_and_publish(&id, "turn.started", json!({ "turnId": "t1" }), &caller_hub)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("injected manifest write failure"));
    assert_eq!(store.journal_writes_started(), writes_before + 1);

    let ev1 = delta_rx.try_recv().expect("committed delta must publish");
    assert_eq!(ev1.sequence, 1);
    assert_eq!(ev1.payload["delta"], "committed-text");
    assert!(delta_rx.try_recv().is_err());

    let ev2 = caller_rx
        .try_recv()
        .expect("committed turn.started must publish");
    assert_eq!(ev2.sequence, 2);
    assert_eq!(ev2.event_type, "turn.started");
    assert!(caller_rx.try_recv().is_err());

    let persisted = store.complete_history(&id).await.unwrap();
    assert_eq!(persisted.len(), 2);
    assert_eq!(persisted[0].sequence, 1);
    assert_eq!(persisted[1].sequence, 2);

    // Dirty manifest flush persists cleanly without re-publishing.
    {
        let _guard = store.lock(&id).await;
        store.flush_manifest_locked(&id).await.unwrap();
    }
    assert!(delta_rx.try_recv().is_err());
    assert!(caller_rx.try_recv().is_err());

    // 2. Journal write fails cleanly before commit:
    //    - No Hub publish on either hub.
    //    - Previously accepted pending delta is restored into `pending_deltas`
    //      and emitted on the next successful flush/append.
    store
        .append_delta_and_publish(
            &id,
            "message.delta",
            json!({ "turnId": "t1", "delta": "must-survive" }),
            DeltaFragment::keyed("blk-2", &["/delta"]),
            &delta_hub,
        )
        .await
        .unwrap();
    store.fail_next_journal_write(16);
    assert!(store
        .append_and_publish(
            &id,
            "turn.completed",
            json!({ "turnId": "t1" }),
            &caller_hub
        )
        .await
        .is_err());
    assert!(delta_rx.try_recv().is_err());
    assert!(caller_rx.try_recv().is_err());

    // Flushing emits the restored delta cleanly.
    store.flush_pending_deltas().await;
    let flushed = delta_rx
        .try_recv()
        .expect("restored delta must emit on next flush");
    assert_eq!(flushed.sequence, 3);
    assert_eq!(flushed.payload["delta"], "must-survive");
    assert!(caller_rx.try_recv().is_err());

    let history = store.complete_history(&id).await.unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[2].payload["delta"], "must-survive");

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn user_messages_handles_index_eviction_multi_segment_salvage_and_budget_estimate() {
    // 1. Index cache eviction during `user_messages()` must NEVER treat a cache
    //    miss as OutOfBounds.
    let root = temp_dir("todex-store02-eviction");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let target_id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let mut expected_seqs = Vec::new();
    for index in 1..=6u64 {
        let ev = store
            .append(
                &target_id,
                "message.created",
                json!({ "role": "user", "content": format!("target-{index}") }),
            )
            .await
            .unwrap();
        expected_seqs.push(ev.sequence);
    }
    store.seal_active_for_tests(&target_id).await.unwrap();
    assert_eq!(store.seal_all_for_tests(&target_id).await.unwrap(), 1);
    for index in 7..=10u64 {
        let ev = store
            .append(
                &target_id,
                "message.created",
                json!({ "role": "user", "content": format!("target-{index}") }),
            )
            .await
            .unwrap();
        expected_seqs.push(ev.sequence);
    }

    // Create enough other conversations to overflow the 64-entry global index LRU.
    let mut decoy_ids = Vec::with_capacity(INDEX_CACHE_ENTRIES + 8);
    for i in 0..INDEX_CACHE_ENTRIES + 8 {
        let cid = store
            .create(ConversationManifest::new(
                ProviderKind::Codex,
                root.clone(),
                None,
                None,
            ))
            .await
            .unwrap()
            .id;
        store
            .append(
                &cid,
                "message.created",
                json!({ "role": "user", "content": format!("decoy-{i}") }),
            )
            .await
            .unwrap();
        decoy_ids.push(cid);
    }
    for cid in &decoy_ids {
        let _ = store.replay(cid, 0, 1).await.unwrap();
    }
    assert!(store.index_get(&target_id, |_| ()).is_none());

    // Thrash the global index cache concurrently while calling `user_messages()`.
    let thrash_store = store.clone();
    let thrash_ids = decoy_ids.clone();
    let thrash = tokio::spawn(async move {
        for round in 0..3 {
            for cid in &thrash_ids {
                let _ = thrash_store.replay(cid, 0, 1).await;
            }
            if round == 1 {
                tokio::task::yield_now().await;
            }
        }
    });
    for _ in 0..5 {
        let page = store
            .user_messages(&target_id, 0, None, 50, ReplayDetail::Full)
            .await
            .unwrap();
        assert_eq!(
            page.events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
            expected_seqs
        );
        assert!(!page.has_more);
    }
    thrash.await.unwrap();

    // 2. Per-segment self-healing retry budget: 4 independently corrupt sealed
    //    segments in one `user_messages()` page must ALL heal instead of
    //    exhausting a shared 3-attempt counter.
    let multi_root = temp_dir("todex-store02-multi-corrupt");
    let multi_store = ConversationStore::new(multi_root.clone()).await.unwrap();
    let multi_id = multi_store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            multi_root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let multi_dir = multi_root.join("conversations").join(&multi_id);
    for seg_idx in 1..=4u64 {
        multi_store
            .append(
                &multi_id,
                "message.created",
                json!({ "role": "user", "content": format!("seg-{seg_idx}-prompt") }),
            )
            .await
            .unwrap();
        multi_store.seal_active_for_tests(&multi_id).await.unwrap();
        assert_eq!(multi_store.seal_all_for_tests(&multi_id).await.unwrap(), 1);
    }
    // Add one healthy active user message at sequence 5.
    let active_ev = multi_store
        .append(
            &multi_id,
            "message.created",
            json!({ "role": "user", "content": "active-survivor" }),
        )
        .await
        .unwrap();
    assert_eq!(active_ev.sequence, 5);

    // Corrupt the full-content frame bytes inside all 4 sealed `.seg` files.
    for seg_num in 1..=4u64 {
        let seg_path = multi_dir.join(format!("events.{seg_num:06}.seg"));
        let idx_path = multi_dir.join(format!("events.{seg_num:06}.idx"));
        let idx_json: Value = serde_json::from_slice(&fs::read(&idx_path).unwrap()).unwrap();
        let full_frame = idx_json["body"]["frames"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["st"] == 4)
            .unwrap();
        let offset = full_frame["o"].as_u64().unwrap() as usize;
        let len = full_frame["l"].as_u64().unwrap() as usize;
        let mut seg_bytes = fs::read(&seg_path).unwrap();
        seg_bytes[offset + len / 2] ^= 0xff;
        fs::write(&seg_path, seg_bytes).unwrap();
    }

    let cold_multi = ConversationStore::new(multi_root.clone()).await.unwrap();
    let healed = cold_multi
        .user_messages(&multi_id, 0, None, 20, ReplayDetail::Full)
        .await
        .unwrap();
    assert_eq!(
        healed.events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![5]
    );
    assert_eq!(healed.sequences.as_ref(), &vec![5]);
    assert!(!healed.has_more);
    assert_eq!(healed.before_sequence, 0);
    assert_eq!(healed.events[0].payload["content"], "active-survivor");

    // 3. Budget estimate vs actual serialized JSON size comparison on an ~8 MiB
    //    budgeted `user_messages()` page.
    let budget_root = temp_dir("todex-store02-budget-est");
    let budget_store = ConversationStore::new(budget_root.clone()).await.unwrap();
    let budget_id = budget_store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            budget_root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let payload_chunk = "q".repeat(512 * 1024);
    for i in 0..20u64 {
        budget_store
            .append(
                &budget_id,
                "message.created",
                json!({ "role": "user", "content": format!("m-{i}"), "pad": payload_chunk }),
            )
            .await
            .unwrap();
    }
    let page = budget_store
        .user_messages(&budget_id, 0, None, 50, ReplayDetail::Full)
        .await
        .unwrap();
    assert!(page.has_more);
    let actual_json_bytes =
        serde_json::to_vec(&json!({ "events": page.events, "frames": page.frames }))
            .unwrap()
            .len() as u64;
    // Actual serialized JSON stays closely aligned with the ~8 MiB journal-byte
    // estimate (envelope + JSON field overhead is small compared to payload).
    assert!(
        (MAX_REPLAY_PAGE_BYTES / 2..=MAX_REPLAY_PAGE_BYTES + 2 * 1024 * 1024)
            .contains(&actual_json_bytes),
        "actual serialized JSON size {actual_json_bytes} drifted from ~8 MiB budget {MAX_REPLAY_PAGE_BYTES}"
    );

    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(multi_root).unwrap();
    fs::remove_dir_all(budget_root).unwrap();
}

#[tokio::test]
async fn missing_idx_with_partial_leftover_plain_preserves_seg_and_recovers_full_history() {
    let root = temp_dir("todex-store03-missing-idx-partial");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let dir = root.join("conversations").join(&id);

    // Build shard 1 (`1..=20`) and shard 2 (`21..=40`).
    for seq in 1..=20u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    let shard1_bytes = fs::read(dir.join("events.000001.jsonl")).unwrap();

    for seq in 21..=40u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();

    // Merge both shards (`1..=40`) into `events.000001.seg`.
    assert_eq!(store.seal_all_for_tests(&id).await.unwrap(), 1);
    assert!(dir.join("events.000001.seg").exists());
    assert!(dir.join("events.000001.idx").exists());
    assert!(!dir.join("events.000001.jsonl").exists());
    assert!(!dir.join("events.000002.jsonl").exists());

    // Simulate missing `.idx` while `events.000001.jsonl` (only `1..=20`)
    // remains on disk and `events.000002.jsonl` (`21..=40`) is gone.
    fs::remove_file(dir.join("events.000001.idx")).unwrap();
    fs::write(dir.join("events.000001.jsonl"), &shard1_bytes).unwrap();

    // Reopen and verify `.seg` is NOT deleted and `complete_history()`
    // recovers ALL `1..=40` events intact.
    let reopened = ConversationStore::new(root.clone()).await.unwrap();
    let history = reopened.complete_history(&id).await.unwrap();
    assert!(dir.join("events.000001.seg").exists());
    assert!(dir.join("events.000001.idx").exists());
    assert_eq!(history.len(), 40);
    for (idx, event) in history.iter().enumerate() {
        assert_eq!(event.sequence, (idx + 1) as u64);
        assert_eq!(event.payload["n"], (idx + 1) as u64);
    }

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn same_number_seg_and_newer_plain_preserve_all_events_end_to_end() {
    let root = temp_dir("todex-store03-same-number-order");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let dir = root.join("conversations").join(&id);

    // Create `events.000001.seg` holding sequences `1..=40`.
    for seq in 1..=20u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    for seq in 21..=40u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    assert_eq!(store.seal_all_for_tests(&id).await.unwrap(), 1);
    assert!(dir.join("events.000001.seg").exists());

    // Create a newer plaintext shard holding `41..=50`, then rename it to
    // `events.000001.jsonl` (same segment number as `events.000001.seg`).
    for seq in 41..=50u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    let newest_plain = dir.join("events.000003.jsonl");
    assert!(newest_plain.exists());
    fs::rename(&newest_plain, dir.join("events.000001.jsonl")).unwrap();

    // Cold reopen: both `complete_history()` (fast index path) AND
    // `recover_with_history()` (full `validate_journal_locked` path) MUST
    // preserve ALL `1..=50` events without quarantining `41..=50`.
    let reopened = ConversationStore::new(root.clone()).await.unwrap();
    let history = reopened.complete_history(&id).await.unwrap();
    assert_eq!(history.len(), 50);
    for (idx, event) in history.iter().enumerate() {
        assert_eq!(event.sequence, (idx + 1) as u64);
        assert_eq!(event.payload["n"], (idx + 1) as u64);
    }

    let full_check = ConversationStore::new(root.clone()).await.unwrap();
    let (manifest, validated_history) = full_check.recover_with_history(&id).await.unwrap();
    assert_eq!(manifest.last_sequence, 50);
    assert_eq!(validated_history.len(), 50);
    for (idx, event) in validated_history.iter().enumerate() {
        assert_eq!(event.sequence, (idx + 1) as u64);
        assert_eq!(event.payload["n"], (idx + 1) as u64);
    }

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn same_number_seg_and_newer_plain_seal_without_overwriting_existing_segment() {
    let root = temp_dir("todex-store03-same-number-seal");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let dir = root.join("conversations").join(&id);

    // Create `events.000001.seg` holding sequences `1..=40` (merged from shards 1 and 2).
    for seq in 1..=20u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    for seq in 21..=40u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    assert_eq!(store.seal_all_for_tests(&id).await.unwrap(), 1);
    assert!(dir.join("events.000001.seg").exists());
    let original_seg1 = fs::read(dir.join("events.000001.seg")).unwrap();

    // Create a newer plaintext shard holding `41..=50`, then rename it to
    // `events.000001.jsonl` (same number as existing `events.000001.seg`).
    for seq in 41..=50u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    let newest_plain = dir.join("events.000003.jsonl");
    assert!(newest_plain.exists());
    fs::rename(&newest_plain, dir.join("events.000001.jsonl")).unwrap();

    // Also verify `commit_prepared` itself refuses to clobber an existing `.seg`/`.idx`.
    let colliding = segment::build_from_plain(
        &dir,
        &id,
        1,
        &["events.000001.jsonl".to_owned()],
        41,
        &segment::SealPolicy::default(),
    )
    .unwrap();
    assert!(
        segment::commit_prepared(&dir, &colliding, None).is_err(),
        "commit_prepared must refuse to overwrite an existing segment"
    );
    colliding.discard();
    assert_eq!(
        fs::read(dir.join("events.000001.seg")).unwrap(),
        original_seg1
    );

    // Reopen and seal normally: must allocate a fresh unused segment number
    // instead of overwriting `events.000001.seg`.
    let sealer = ConversationStore::new(root.clone()).await.unwrap();
    assert_eq!(sealer.seal_all_for_tests(&id).await.unwrap(), 1);
    assert_eq!(
        fs::read(dir.join("events.000001.seg")).unwrap(),
        original_seg1
    );
    assert!(!dir.join("events.000001.jsonl").exists());
    assert!(dir.join("events.000003.seg").exists());
    assert!(dir.join("events.000003.idx").exists());

    // Recreate a brand-new ConversationStore from disk and verify ALL `1..=50`
    // sequences and their exact payloads are intact.
    let reopened = ConversationStore::new(root.clone()).await.unwrap();
    let history = reopened.complete_history(&id).await.unwrap();
    assert_eq!(history.len(), 50);
    for (idx, event) in history.iter().enumerate() {
        assert_eq!(event.sequence, (idx + 1) as u64);
        assert_eq!(event.event_type, "provider.event");
        assert_eq!(event.payload["n"], (idx + 1) as u64);
    }

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn colliding_plain_before_later_unsealed_plain_allocates_in_order_and_refuses_when_no_gap() {
    let root = temp_dir("todex-store03-order-preserving-seal");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let dir = root.join("conversations").join(&id);

    // 1) Create `events.000001.seg` holding sequences `1..=40` (merged from shards 1 & 2).
    for seq in 1..=20u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    for seq in 21..=40u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    assert_eq!(store.seal_all_for_tests(&id).await.unwrap(), 1);
    assert!(dir.join("events.000001.seg").exists());

    // 2) Create two ~80 KiB plaintext shards (`41..=50` and `51..=60`) so each
    // stays below the 128 KiB test segment limit, but together they exceed it
    // and `seal_next` seals `41..=50` in its own group before `51..=60`.
    let pad = "p".repeat(8 * 1024);
    for seq in 41..=50u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq, "pad": pad }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    for seq in 51..=60u64 {
        store
            .append(&id, "provider.event", json!({ "n": seq, "pad": pad }))
            .await
            .unwrap();
    }
    store.seal_active_for_tests(&id).await.unwrap();
    // Rename `events.000003.jsonl` (`41..=50`) -> `events.000001.jsonl` and
    // `events.000004.jsonl` (`51..=60`) -> `events.000003.jsonl`, giving:
    // `events.000001.seg (1..=40)`, `events.000001.jsonl (41..=50)`, `events.000003.jsonl (51..=60)`.
    fs::rename(
        dir.join("events.000003.jsonl"),
        dir.join("events.000001.jsonl"),
    )
    .unwrap();
    fs::rename(
        dir.join("events.000004.jsonl"),
        dir.join("events.000003.jsonl"),
    )
    .unwrap();

    // Sealing `41..=50` must pick `000002.seg` (strictly between `000001.seg`
    // and `000003.jsonl`), NOT `000004.seg`!
    let sealer = ConversationStore::new(root.clone()).await.unwrap();
    assert!(sealer.seal_next(&id).await.unwrap());
    assert!(dir.join("events.000002.seg").exists());
    assert!(!dir.join("events.000004.seg").exists());
    assert!(dir.join("events.000003.jsonl").exists());

    // Seal the remaining `000003.jsonl`, reopen from disk, and verify `1..=60`.
    assert!(sealer.seal_next(&id).await.unwrap());
    let reopened = ConversationStore::new(root.clone()).await.unwrap();
    let history = reopened.complete_history(&id).await.unwrap();
    assert_eq!(history.len(), 60);
    for (idx, event) in history.iter().enumerate() {
        assert_eq!(event.sequence, (idx + 1) as u64);
        assert_eq!(event.event_type, "provider.event");
        assert_eq!(event.payload["n"], (idx + 1) as u64);
    }

    // 3) Also verify that when NO unused number exists before the next numbered
    // `.jsonl` (e.g. `000001.seg`, `000001.jsonl`, `000002.jsonl`), `seal_next`
    // refuses with Conflict instead of jumping past `000002.jsonl`.
    let root2 = temp_dir("todex-store03-no-gap-refuses");
    let store2 = ConversationStore::new(root2.clone()).await.unwrap();
    let id2 = store2
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root2.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let dir2 = root2.join("conversations").join(&id2);
    for seq in 1..=20u64 {
        store2
            .append(&id2, "provider.event", json!({ "n": seq }))
            .await
            .unwrap();
    }
    store2.seal_active_for_tests(&id2).await.unwrap();
    assert_eq!(store2.seal_all_for_tests(&id2).await.unwrap(), 1);
    for seq in 21..=30u64 {
        store2
            .append(&id2, "provider.event", json!({ "n": seq, "pad": pad }))
            .await
            .unwrap();
    }
    store2.seal_active_for_tests(&id2).await.unwrap();
    for seq in 31..=40u64 {
        store2
            .append(&id2, "provider.event", json!({ "n": seq, "pad": pad }))
            .await
            .unwrap();
    }
    store2.seal_active_for_tests(&id2).await.unwrap();
    // `events.000001.seg (1..=20)`, `events.000002.jsonl (21..=30)`, `events.000003.jsonl (31..=40)`
    // -> rename to `000001.jsonl` + `000002.jsonl` leaving no free slot in `(1..2)`.
    fs::rename(
        dir2.join("events.000002.jsonl"),
        dir2.join("events.000001.jsonl"),
    )
    .unwrap();
    fs::rename(
        dir2.join("events.000003.jsonl"),
        dir2.join("events.000002.jsonl"),
    )
    .unwrap();
    let sealer2 = ConversationStore::new(root2.clone()).await.unwrap();
    let err = sealer2.seal_next(&id2).await.unwrap_err();
    assert!(
        matches!(err, AppError::Conflict(_)),
        "expected Conflict when no order-preserving slot exists, got {err:?}"
    );
    assert!(dir2.join("events.000001.jsonl").exists());
    assert!(!dir2.join("events.000003.seg").exists());

    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(root2).unwrap();
}

#[tokio::test]
async fn corrupted_merged_segment_recovers_from_readable_partial_leftover_plain() {
    let root = temp_dir("todex-store03-corrupt-seg-leftover");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;
    let dir = root.join("conversations").join(&id);

    // Build two plaintext shards (`1..=20` and `21..=40`) with ~52 KiB payloads
    // so `1..=20` (~1.04 MiB) lands in frame 1 and `21..=40` lands in frame 2
    // of `STREAM_FULL` when merged into one `events.000001.seg`.
    let pad = "p".repeat(52_000);
    let encode_shard = |range: std::ops::RangeInclusive<u64>| {
        let mut bytes = Vec::new();
        for seq in range {
            let event =
                ConversationEvent::new(&id, seq, "provider.event", json!({ "n": seq, "pad": pad }));
            bytes.extend(encode_record(&event).unwrap());
            bytes.push(b'\n');
        }
        bytes
    };
    let shard1_bytes = encode_shard(1..=20);
    let shard2_bytes = encode_shard(21..=40);
    fs::write(dir.join("events.000001.jsonl"), &shard1_bytes).unwrap();
    fs::write(dir.join("events.000002.jsonl"), &shard2_bytes).unwrap();

    // Merge both shards (`1..=40`) into `events.000001.seg`.
    let prepared = segment::build_from_plain(
        &dir,
        &id,
        1,
        &[
            "events.000001.jsonl".to_owned(),
            "events.000002.jsonl".to_owned(),
        ],
        1,
        &segment::SealPolicy::default(),
    )
    .unwrap();
    segment::commit_prepared(&dir, &prepared, None).unwrap();
    assert!(dir.join("events.000001.seg").exists());
    assert!(dir.join("events.000001.idx").exists());
    assert!(!dir.join("events.000001.jsonl").exists());
    assert!(!dir.join("events.000002.jsonl").exists());

    // Keep readable leftover `events.000002.jsonl` (`21..=40`) on disk.
    fs::write(dir.join("events.000002.jsonl"), &shard2_bytes).unwrap();

    // Corrupt the `21..=40` `STREAM_FULL` frame(s) in `events.000001.seg` with
    // an equal-length byte flip so length & outer headers stay intact while
    // frame CRC/inflate and whole-segment SHA-256 verification fail.
    let loaded = segment::load_index(&dir, 1).unwrap();
    let target_frames: Vec<_> = loaded
        .body
        .frames
        .iter()
        .filter(|frame| frame.stream == segment::STREAM_FULL && frame.first >= 21)
        .collect();
    assert!(
        !target_frames.is_empty(),
        "expected dedicated STREAM_FULL frame(s) covering 21..=40"
    );
    let seg_path = dir.join("events.000001.seg");
    let mut seg_bytes = fs::read(&seg_path).unwrap();
    let original_len = seg_bytes.len();
    for frame in &target_frames {
        let mid = frame.offset as usize + (frame.len as usize / 2);
        seg_bytes[mid] ^= 0xff;
    }
    assert_eq!(seg_bytes.len(), original_len);
    fs::write(&seg_path, &seg_bytes).unwrap();
    assert!(
        !segment::verify_segment_file(&seg_path, &loaded.body).unwrap(),
        "equal-length byte flip must fail whole-segment verification"
    );

    // Reopen ConversationStore and verify ALL `1..=40` events are recovered
    // with their original readable content (NO `journal.recordLost` placeholders).
    let reopened = ConversationStore::new(root.clone()).await.unwrap();
    let history = reopened.complete_history(&id).await.unwrap();
    assert_eq!(history.len(), 40);
    for (idx, event) in history.iter().enumerate() {
        assert_eq!(event.sequence, (idx + 1) as u64);
        assert_eq!(
            event.event_type,
            "provider.event",
            "sequence {} must not become a placeholder",
            idx + 1
        );
        assert_eq!(event.payload["n"], (idx + 1) as u64);
        assert_eq!(event.payload["pad"], pad);
    }
    assert!(
        !dir.join("events.000002.jsonl").exists(),
        "covered leftover plain file should be removed after verified salvage"
    );

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn ensure_digest_survives_deterministic_mid_build_lru_eviction() {
    let root = temp_dir("todex-store02-digest-evict");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;

    // Write > MAX_REPLAY_LIMIT (1000) events in plaintext so `ensure_digest_locked`
    // MUST paginate across multiple pages.
    let total_events = (MAX_REPLAY_LIMIT as u64) + 250;
    let mut expected_user_seqs = Vec::new();
    for seq in 1..=total_events {
        if seq % 25 == 1 {
            store
                .append(
                    &id,
                    "message.created",
                    json!({ "role": "user", "content": format!("u-{seq}") }),
                )
                .await
                .unwrap();
            expected_user_seqs.push(seq);
        } else {
            store
                .append(&id, "provider.event", json!({ "n": seq }))
                .await
                .unwrap();
        }
    }

    // Reopen cold and deterministically overflow/evict the 64-entry global
    // index LRU after EVERY plaintext page inside `ensure_digest_locked`.
    let cold = ConversationStore::new(root.clone()).await.unwrap();
    cold.set_evict_index_each_digest_page(true);

    let (digest_last_seq, digest_user_seqs) = cold
        .digest(&id, |digest| {
            (
                digest.last_sequence(),
                digest.user_messages().unwrap().to_vec(),
            )
        })
        .await
        .unwrap();
    // Confirm the global LRU entry for `id` actually got evicted mid-build.
    assert!(cold.index_get(&id, |_| ()).is_none());
    assert_eq!(digest_last_seq, total_events);
    assert_eq!(digest_user_seqs, expected_user_seqs);

    // Also run `recover()` under fresh cold eviction and verify
    // `manifest.last_sequence` never regresses.
    let cold_recover = ConversationStore::new(root.clone()).await.unwrap();
    cold_recover.set_evict_index_each_digest_page(true);
    let recovered = cold_recover.recover(&id).await.unwrap();
    assert_eq!(recovered.last_sequence, total_events);

    // And `user_messages().sequences` is 100% complete under cold eviction too.
    let cold_outline = ConversationStore::new(root.clone()).await.unwrap();
    cold_outline.set_evict_index_each_digest_page(true);
    let outline = cold_outline
        .user_messages(&id, 0, None, 200, ReplayDetail::Full)
        .await
        .unwrap();
    assert_eq!(outline.sequences.as_ref(), &expected_user_seqs);
    assert_eq!(
        outline
            .events
            .iter()
            .map(|e| e.sequence)
            .collect::<Vec<_>>(),
        expected_user_seqs
    );

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
// The held guard is the point: it parks the journal write.
#[allow(clippy::await_holding_lock)]
async fn replay_pending_delta_flush_completes_cleanly_when_caller_aborted() {
    let root = temp_dir("todex-store04-replay-abort");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;

    let hub = ConversationEventHub::default();
    let mut rx = hub.subscribe(&id);
    store
        .append_delta_and_publish(
            &id,
            "message.delta",
            json!({ "turnId": "t-abort", "delta": "must-not-drop" }),
            DeltaFragment::keyed("blk-abort", &["/delta"]),
            &hub,
        )
        .await
        .unwrap();

    // Pause blocking journal writes so the replay-triggered flush is caught
    // deterministically mid-I/O when the caller task is aborted.
    let writes_before = store.journal_writes_started();
    let hold = store.hold_journal_writes();

    let replay_store = store.clone();
    let replay_id = id.clone();
    let replay_task = tokio::spawn(async move { replay_store.replay(&replay_id, 0, 50).await });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while store.journal_writes_started() == writes_before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for replay-triggered delta flush to enter journal write"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    // Abort the replay caller while the flush's blocking journal write is held.
    replay_task.abort();
    let join_err = replay_task.await.unwrap_err();
    assert!(join_err.is_cancelled());

    // Release the hold: the detached flush must finish committing cleanly and
    // release the conversation lock with no dropped delta.
    drop(hold);

    let committed = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("detached flush must publish committed delta")
        .unwrap();
    assert_eq!(committed.sequence, 1);
    assert_eq!(committed.payload["delta"], "must-not-drop");

    // Subsequent writes/reads acquire the conversation lock cleanly (no dangling lock).
    let next = store
        .append(&id, "provider.event", json!({ "after": true }))
        .await
        .unwrap();
    assert_eq!(next.sequence, 2);

    let history = store.complete_history(&id).await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].payload["delta"], "must-not-drop");
    assert_eq!(history[1].sequence, 2);

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn timed_delta_flush_retries_after_clean_rollback() {
    let root = temp_dir("todex-store04-timed-retry");
    let store = ConversationStore::new(root.clone()).await.unwrap();
    let id = store
        .create(ConversationManifest::new(
            ProviderKind::Codex,
            root.clone(),
            None,
            None,
        ))
        .await
        .unwrap()
        .id;

    let hub = ConversationEventHub::default();
    let mut rx = hub.subscribe(&id);

    // Inject a single clean-rollback journal write fault before the timed flush fires.
    store.fail_next_journal_write(8);
    store
        .append_delta_and_publish(
            &id,
            "message.delta",
            json!({ "turnId": "t-retry", "delta": "retried-delta" }),
            DeltaFragment::keyed("blk-retry", &["/delta"]),
            &hub,
        )
        .await
        .unwrap();

    // Without calling any manual flush or follow-up append, the timed flush
    // fails once, restores the delta, and retries after backoff (~200ms).
    let ev = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
        .await
        .expect("timed delta flush must retry after rollback and publish")
        .unwrap();
    assert_eq!(ev.sequence, 1);
    assert_eq!(ev.payload["delta"], "retried-delta");

    let history = store.complete_history(&id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].payload["delta"], "retried-delta");

    fs::remove_dir_all(root).unwrap();
}

fn temp_dir(prefix: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()))
}
