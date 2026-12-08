//! Latest account-level plan quota snapshot per provider.
//!
//! Provider drivers emit `quota.updated` events during turns (Claude's
//! `rate_limit_event`, Codex's `account/rateLimits/updated`); the REST endpoint
//! `/v2/providers/quota` additionally refreshes Codex on demand. Both paths
//! land here so clients always read the newest known snapshot.

use std::sync::Arc;

use dashmap::DashMap;
use jiff::Timestamp;
use serde_json::{json, Value};

/// Milliseconds since epoch; matches the timestamp style used elsewhere in
/// event payloads.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Default)]
pub struct QuotaStore {
    entries: Arc<DashMap<String, Value>>,
    /// Reset instant of an exhausted window, per turn that observed it. Kept
    /// per turn rather than read from `entries`: conversations sharing the
    /// account hit the limit together, and each overwrites the provider's
    /// latest snapshot. The turn's end takes its entry.
    exhausted_turns: Arc<DashMap<String, Timestamp>>,
}

impl QuotaStore {
    /// Records a provider's newest quota snapshot, stamping it with the
    /// daemon's fetch time, and returns the stamped snapshot as clients read
    /// it. Payloads without a `provider` string are ignored — they cannot be
    /// keyed.
    pub fn record(&self, payload: &Value) -> Option<Value> {
        self.record_sampled(payload, now_ms())
    }

    /// [`Self::record`] for a snapshot taken at `sampled_at` (epoch ms), such
    /// as an on-demand fetch that started then. A snapshot recorded since
    /// (a turn's `quota.updated` while the fetch ran) is newer and stays; it
    /// is returned instead.
    pub fn record_sampled(&self, payload: &Value, sampled_at: u64) -> Option<Value> {
        let provider = payload.get("provider").and_then(Value::as_str)?;
        if let Some(turn_id) = payload.get("turnId").and_then(Value::as_str) {
            match exhausted_until(payload) {
                Some(until) => {
                    self.exhausted_turns.insert(turn_id.to_owned(), until);
                }
                None => {
                    self.exhausted_turns.remove(turn_id);
                }
            }
        }
        let mut entry = payload.clone();
        entry["fetchedAt"] = json!(sampled_at);
        entry["state"] = json!("ok");
        match self.entries.entry(provider.to_owned()) {
            dashmap::mapref::entry::Entry::Occupied(existing)
                if existing.get()["fetchedAt"].as_u64().unwrap_or(0) > sampled_at =>
            {
                Some(existing.get().clone())
            }
            slot => {
                if let dashmap::mapref::entry::Entry::Occupied(previous) = &slot {
                    keep_unreported_windows(&mut entry, previous.get(), sampled_at);
                }
                slot.insert(entry.clone());
                Some(entry)
            }
        }
    }

    pub fn get(&self, provider: &str) -> Option<Value> {
        self.entries.get(provider).map(|entry| entry.clone())
    }

    /// Removes and returns when the plan window that `turn_id` last saw
    /// exhausted resets; `None` when the turn's latest snapshot had room left.
    pub fn take_turn_exhaustion(&self, turn_id: &str) -> Option<Timestamp> {
        self.exhausted_turns.remove(turn_id).map(|(_, until)| until)
    }
}

/// Reset instant of a snapshot whose plan limit is reached. A snapshot that
/// reports a `status` (Claude) is exhausted only when it is `"rejected"`: a
/// window at 100 % with `allowed` / `allowed_warning` still serves requests,
/// for example from extra usage. Without a status (Codex), some window must be
/// at 100 % and the account must not be drawing on overage. The latest reset
/// among the full windows decides, unless a rejection names its own reset in
/// the top-level `resetsAt` (Antigravity, whose model groups have separate
/// windows); a rejection without either falls back to `raw.resetsAt`. `None` when nothing is exhausted or no reset time is
/// known.
fn exhausted_until(payload: &Value) -> Option<Timestamp> {
    let windows = payload
        .get("windows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let full_window_reset = windows
        .iter()
        .filter(|window| {
            window
                .get("usedPercent")
                .and_then(Value::as_f64)
                .is_some_and(|percent| percent >= 100.0)
        })
        .filter_map(|window| reset_instant(window.get("resetsAt")?))
        .max();
    match payload.get("status").and_then(Value::as_str) {
        Some("rejected") => payload
            .get("resetsAt")
            .and_then(reset_instant)
            .or(full_window_reset)
            .or_else(|| payload.pointer("/raw/resetsAt").and_then(reset_instant)),
        Some(_) => None,
        None if payload.get("isUsingOverage").and_then(Value::as_bool) == Some(true) => None,
        None => full_window_reset,
    }
}

/// A rejection names only the window that ran out (Claude reports no usage
/// with it), so it keeps the previous snapshot's other windows that have not
/// reset yet. Other snapshots report every window and replace the old ones.
fn keep_unreported_windows(entry: &mut Value, previous: &Value, now_ms: u64) {
    if entry.get("status").and_then(Value::as_str) != Some("rejected") {
        return;
    }
    let Some(windows) = entry.get_mut("windows").and_then(Value::as_array_mut) else {
        return;
    };
    let reported: Vec<String> = windows
        .iter()
        .filter_map(|window| window.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let still_open = |window: &Value| {
        window
            .get("resetsAt")
            .and_then(reset_instant)
            .is_some_and(|reset| u64::try_from(reset.as_millisecond()).is_ok_and(|ms| ms > now_ms))
    };
    let kept = previous
        .get("windows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|window| {
            window
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !reported.iter().any(|seen| seen == id))
                && still_open(window)
        })
        .cloned()
        .collect::<Vec<_>>();
    if kept.is_empty() {
        return;
    }
    windows.extend(kept);
    windows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
}

/// Providers report epoch seconds; accept milliseconds as well.
fn reset_instant(value: &Value) -> Option<Timestamp> {
    let raw = value.as_i64()?;
    let millis = if raw > 100_000_000_000 {
        raw
    } else {
        raw.checked_mul(1000)?
    };
    Timestamp::from_millisecond(millis).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_keys_by_provider_and_stamps_fetch_time() {
        let store = QuotaStore::default();
        let returned = store
            .record(&json!({"provider": "claude-code", "windows": []}))
            .expect("keyed payload is recorded");
        let entry = store.get("claude-code").expect("entry recorded");
        assert_eq!(entry, returned);
        assert_eq!(entry["state"], "ok");
        assert!(entry["fetchedAt"].as_u64().unwrap_or(0) > 0);
        assert!(store.get("codex").is_none());
    }

    #[test]
    fn an_older_sample_does_not_replace_a_newer_snapshot() {
        let store = QuotaStore::default();
        let sampled_at = now_ms();
        // A turn reports while the on-demand fetch is still running.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let event = store
            .record(&json!({"provider": "codex", "windows": [], "source": "event"}))
            .unwrap();
        let returned = store
            .record_sampled(
                &json!({"provider": "codex", "windows": [], "source": "fetch"}),
                sampled_at,
            )
            .unwrap();
        assert_eq!(returned, event);
        assert_eq!(store.get("codex").unwrap()["source"], "event");
        // A sample newer than the stored snapshot replaces it.
        let later = store
            .record_sampled(
                &json!({"provider": "codex", "windows": [], "source": "fetch"}),
                now_ms() + 1,
            )
            .unwrap();
        assert_eq!(later["source"], "fetch");
        assert_eq!(store.get("codex").unwrap(), later);
    }

    #[test]
    fn exhausted_windows_are_remembered_per_turn() {
        let store = QuotaStore::default();
        let snapshot = |turn: &str, status: &str, five_hour: f64| {
            json!({
                "provider": "claude-code",
                "turnId": turn,
                "status": status,
                "windows": [
                    { "id": "five_hour", "usedPercent": five_hour, "resetsAt": 1791279000 },
                    { "id": "seven_day", "usedPercent": 41.0, "resetsAt": 1791493200 },
                ],
                "raw": { "resetsAt": 1791279000 },
            })
        };
        store.record(&snapshot("turn-a", "rejected", 101.0));
        // Another conversation's snapshot replaces the provider entry but
        // not turn-a's exhaustion.
        store.record(&snapshot("turn-b", "rejected", 101.0));
        store.record(&snapshot("turn-c", "allowed_warning", 99.0));
        let reset = Timestamp::new(1791279000, 0).ok();
        assert_eq!(store.take_turn_exhaustion("turn-a"), reset);
        assert_eq!(store.take_turn_exhaustion("turn-a"), None);
        assert_eq!(store.take_turn_exhaustion("turn-c"), None);
        // A later snapshot with room left clears the turn's entry.
        store.record(&snapshot("turn-b", "allowed", 10.0));
        assert_eq!(store.take_turn_exhaustion("turn-b"), None);
    }

    #[test]
    fn a_rejection_keeps_the_other_windows_that_have_not_reset() {
        let store = QuotaStore::default();
        let now_s = now_ms() / 1000;
        store.record(&json!({
            "provider": "claude-code",
            "status": "allowed",
            "windows": [
                { "id": "five_hour", "usedPercent": 97.0, "resetsAt": now_s + 600 },
                { "id": "seven_day", "usedPercent": 41.0, "resetsAt": now_s + 86_400 },
                { "id": "seven_day_opus", "usedPercent": 5.0, "resetsAt": now_s - 60 },
            ],
        }));
        let rejected = json!({
            "provider": "claude-code",
            "status": "rejected",
            "windows": [{ "id": "five_hour", "usedPercent": 100.0, "resetsAt": now_s + 600 }],
        });
        let stored = store.record(&rejected).unwrap();
        let windows = stored["windows"].as_array().unwrap();
        // The rejected window is replaced, the open 7-day one kept, the
        // already reset one dropped.
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0]["id"], "five_hour");
        assert_eq!(windows[0]["usedPercent"], 100.0);
        assert_eq!(windows[1]["id"], "seven_day");
        assert_eq!(windows[1]["usedPercent"], 41.0);

        // A full snapshot replaces the windows outright.
        let stored = store
            .record(&json!({
                "provider": "claude-code",
                "status": "allowed",
                "windows": [{ "id": "five_hour", "usedPercent": 1.0, "resetsAt": now_s + 18_000 }],
            }))
            .unwrap();
        assert_eq!(stored["windows"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn exhaustion_reads_full_windows_and_rejections() {
        let full_codex = json!({
            "windows": [{ "id": "primary", "usedPercent": 100.0, "resetsAt": 1792694011 }],
        });
        assert_eq!(
            exhausted_until(&full_codex),
            Timestamp::new(1792694011, 0).ok()
        );
        let bare_rejection = json!({
            "status": "rejected",
            "windows": [{ "id": "five_hour", "resetsAt": 1791279000 }],
            "raw": { "resetsAt": 1_791_279_000_000_i64 },
        });
        assert_eq!(
            exhausted_until(&bare_rejection),
            Timestamp::new(1791279000, 0).ok()
        );
        // Another model group's full window does not outlast the named reset.
        assert_eq!(
            exhausted_until(&json!({
                "status": "rejected",
                "resetsAt": 1791279000,
                "windows": [{ "id": "3p-weekly", "usedPercent": 100.0, "resetsAt": 1792694011 }],
            })),
            Timestamp::new(1791279000, 0).ok()
        );
        assert_eq!(
            exhausted_until(&json!({ "status": "rejected", "windows": [] })),
            None
        );
        assert_eq!(
            exhausted_until(&json!({
                "windows": [{ "id": "five_hour", "usedPercent": 99.0, "resetsAt": 1 }],
            })),
            None
        );
    }

    #[test]
    fn a_reported_status_decides_and_overage_is_not_exhaustion() {
        let full = json!([{ "id": "five_hour", "usedPercent": 100.0, "resetsAt": 1791279000 }]);
        // Claude still serves requests past 100 % unless it says rejected.
        for status in ["allowed", "allowed_warning"] {
            assert_eq!(
                exhausted_until(&json!({ "status": status, "windows": full })),
                None,
                "{status}"
            );
        }
        // Without a status, a full window drawing on overage keeps going.
        assert_eq!(
            exhausted_until(&json!({ "isUsingOverage": true, "windows": full })),
            None
        );
        let reset = Timestamp::new(1791279000, 0).ok();
        for payload in [
            json!({ "isUsingOverage": false, "windows": full }),
            json!({ "status": null, "isUsingOverage": null, "windows": full }),
            // A rejection counts even while overage was in use.
            json!({ "status": "rejected", "isUsingOverage": true, "windows": full }),
        ] {
            assert_eq!(exhausted_until(&payload), reset, "{payload}");
        }
    }

    #[test]
    fn reset_units_preserve_seconds_milliseconds_and_negative_seconds() {
        for (raw, millis) in [
            (1_791_279_000_i64, 1_791_279_000_000),
            (1_791_279_000_123, 1_791_279_000_123),
            (-1, -1000),
        ] {
            assert_eq!(
                reset_instant(&json!(raw)),
                Timestamp::from_millisecond(millis).ok()
            );
        }
    }

    #[test]
    fn record_ignores_unkeyed_payloads() {
        let store = QuotaStore::default();
        assert!(store.record(&json!({"windows": []})).is_none());
        assert!(store.get("claude-code").is_none());
    }
}
