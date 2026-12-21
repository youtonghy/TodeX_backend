use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::conversation::ProviderKind;
use crate::error::AppError;
use crate::secure_fs::AtomicJsonSnapshot;

use super::{now_millis, AGENT_PROVIDERS_FILE, MAX_PROVIDER_SETTINGS_BYTES};

/// One account/provider profile as managed by TodeX, modeled on cc-switch's
/// `Provider` record. `settings_config` is opaque per-agent data: the whole
/// `settings.json` object for Claude Code, `{auth, config}` for Codex and
/// Grok Build, and the
/// native provider node for the additive agents (Pi `models.json`, OpenCode
/// `opencode.json`).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProviderProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub settings_config: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_index: Option<i64>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProviderBucket {
    #[serde(default)]
    pub providers: BTreeMap<String, AgentProviderProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProviderSnapshot {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentProviderBucket>,
    #[serde(default)]
    pub updated_at: u64,
}

/// File-backed store for managed agent providers. Provider credentials live in
/// this file, so it is written owner-only like the kanban snapshot.
#[derive(Clone)]
pub struct AgentProviderStore {
    snapshot: AtomicJsonSnapshot<AgentProviderSnapshot>,
}

impl AgentProviderStore {
    pub async fn new(data_dir: PathBuf) -> Result<Self, AppError> {
        tokio::fs::create_dir_all(&data_dir).await?;
        let path = data_dir.join(AGENT_PROVIDERS_FILE);
        let snapshot = load_snapshot(&path).await?;
        Ok(Self {
            snapshot: AtomicJsonSnapshot::new(path, snapshot),
        })
    }

    pub async fn snapshot(&self) -> AgentProviderSnapshot {
        (*self.snapshot.load()).clone()
    }

    pub async fn profile(&self, agent: ProviderKind, id: &str) -> Option<AgentProviderProfile> {
        self.snapshot
            .load()
            .agents
            .get(agent.as_str())
            .and_then(|bucket| bucket.providers.get(id))
            .cloned()
    }

    pub async fn upsert(
        &self,
        agent: ProviderKind,
        profile: AgentProviderProfile,
    ) -> Result<(), AppError> {
        self.upsert_many(agent, vec![profile]).await
    }

    /// Upserts a batch of profiles for `agent` in one atomic disk write,
    /// leaving in-memory state unchanged if persistence fails.
    pub async fn upsert_many(
        &self,
        agent: ProviderKind,
        profiles: Vec<AgentProviderProfile>,
    ) -> Result<(), AppError> {
        if profiles.is_empty() {
            return Ok(());
        }
        self.snapshot
            .update(|current| {
                let mut next = current.clone();
                let bucket = next.agents.entry(agent.as_str().to_owned()).or_default();
                for profile in profiles {
                    bucket.providers.insert(profile.id.clone(), profile);
                }
                next.updated_at = now_millis();
                Ok(Some((next, ())))
            })
            .await?;
        Ok(())
    }

    /// Rewrites only `settings_config` of an existing profile, preserving the
    /// timestamps and metadata the user set. Used by activate's backfill step.
    pub async fn backfill_settings(
        &self,
        agent: ProviderKind,
        id: &str,
        settings_config: Value,
    ) -> Result<bool, AppError> {
        let mut found_unchanged = false;
        let updated = self
            .snapshot
            .update(|current| {
                let Some(existing) = current
                    .agents
                    .get(agent.as_str())
                    .and_then(|bucket| bucket.providers.get(id))
                else {
                    return Ok(None);
                };
                if existing.settings_config == settings_config {
                    found_unchanged = true;
                    return Ok(None);
                }
                if serialized_len(&settings_config)? > MAX_PROVIDER_SETTINGS_BYTES {
                    return Err(AppError::InvalidRequest(format!(
                        "live config for {} exceeds the {} byte limit",
                        agent.as_str(),
                        MAX_PROVIDER_SETTINGS_BYTES
                    )));
                }
                let mut next = current.clone();
                let profile = next
                    .agents
                    .get_mut(agent.as_str())
                    .and_then(|bucket| bucket.providers.get_mut(id))
                    .expect("profile checked above");
                profile.settings_config = settings_config;
                profile.updated_at = now_millis();
                next.updated_at = now_millis();
                Ok(Some((next, ())))
            })
            .await?;
        Ok(updated.is_some() || found_unchanged)
    }

    pub async fn remove(
        &self,
        agent: ProviderKind,
        id: &str,
    ) -> Result<Option<AgentProviderProfile>, AppError> {
        let updated = self
            .snapshot
            .update(|current| {
                let exists = current
                    .agents
                    .get(agent.as_str())
                    .is_some_and(|bucket| bucket.providers.contains_key(id));
                if !exists {
                    return Ok(None);
                }
                let mut next = current.clone();
                let bucket = next
                    .agents
                    .get_mut(agent.as_str())
                    .expect("bucket checked above");
                let removed = bucket.providers.remove(id);
                if bucket.current_provider_id.as_deref() == Some(id) {
                    bucket.current_provider_id = None;
                }
                next.updated_at = now_millis();
                Ok(Some((next, removed)))
            })
            .await?;
        Ok(updated.and_then(|(_, removed)| removed))
    }

    pub async fn set_current(
        &self,
        agent: ProviderKind,
        id: Option<String>,
    ) -> Result<(), AppError> {
        self.snapshot
            .update(|current| {
                if current
                    .agents
                    .get(agent.as_str())
                    .map(|bucket| &bucket.current_provider_id)
                    == Some(&id)
                {
                    return Ok(None);
                }
                let mut next = current.clone();
                let bucket = next.agents.entry(agent.as_str().to_owned()).or_default();
                if bucket.current_provider_id == id {
                    return Ok(None);
                }
                bucket.current_provider_id = id;
                next.updated_at = now_millis();
                Ok(Some((next, ())))
            })
            .await?;
        Ok(())
    }
}

fn serialized_len(value: &Value) -> Result<usize, AppError> {
    Ok(serde_json::to_vec(value)?.len())
}

async fn load_snapshot(path: &std::path::Path) -> Result<AgentProviderSnapshot, AppError> {
    let text = match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AgentProviderSnapshot {
                schema_version: 1,
                ..AgentProviderSnapshot::default()
            });
        }
        Err(error) => return Err(error.into()),
    };
    if text.trim().is_empty() {
        return Ok(AgentProviderSnapshot {
            schema_version: 1,
            ..AgentProviderSnapshot::default()
        });
    }
    let mut snapshot: AgentProviderSnapshot = serde_json::from_str(&text)?;
    snapshot.schema_version = 1;
    Ok(snapshot)
}
