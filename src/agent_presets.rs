//! Agent presets: named sub-agents an agent can start through the
//! `todex_agents` MCP server (`agent_run` with `preset`). A preset carries a
//! system prompt and may fix the agent, model and reasoning effort; a field
//! it fixes cannot be changed by the calling agent, one it leaves empty is
//! the calling agent's choice. Kept in `<data_dir>/agent-presets.json`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::conversation::ProviderKind;
use crate::error::AppError;

pub(crate) const MAX_PRESETS: usize = 50;
pub(crate) const MAX_NAME_CHARS: usize = 80;
pub(crate) const MAX_DESCRIPTION_CHARS: usize = 500;
pub(crate) const MAX_SYSTEM_PROMPT_BYTES: usize = 64 * 1024;
/// The avatar a client draws for a preset, as serialized JSON.
pub(crate) const MAX_AVATAR_BYTES: usize = 4 * 1024;
const STORE_FILE: &str = "agent-presets.json";
/// Claude reads a preset's system prompt from a file here
/// (`--append-system-prompt-file`), named by the text's hash.
const PROMPTS_DIR: &str = "agent-presets";
const STORE_VERSION: u32 = 1;
/// Prompt files no preset uses any more are removed once this old, so a
/// launch that just wrote one is never left without it.
const STALE_PROMPT_AGE: Duration = Duration::from_secs(60 * 60);

static LOCK: Mutex<()> = Mutex::new(());

/// The preset library, in `<data_dir>/agent-presets.json`.
#[derive(Clone, Debug)]
pub(crate) struct AgentPresetStore {
    path: PathBuf,
    prompts_dir: PathBuf,
}

impl AgentPresetStore {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(STORE_FILE),
            prompts_dir: data_dir.join(PROMPTS_DIR),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoreData {
    version: u32,
    presets: Vec<AgentPreset>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentPreset {
    pub id: String,
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    /// The agent the preset runs on; `None` leaves it to the caller.
    pub agent: Option<ProviderKind>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    /// How clients draw the preset (an avatar recipe); opaque to the daemon.
    /// Always present, `null` when unset, so clients can tell a daemon that
    /// stores it from an older one.
    #[serde(default)]
    pub avatar: Option<serde_json::Value>,
    /// Bumped on every edit; updates name the revision they were based on.
    pub revision: u64,
    pub updated_at: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentPresetList {
    pub presets: Vec<AgentPreset>,
}

/// What a create or update sets.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AgentPresetInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub system_prompt: String,
    #[serde(default)]
    pub agent: Option<ProviderKind>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub avatar: Option<serde_json::Value>,
}

pub(crate) fn list(store: &AgentPresetStore) -> Result<AgentPresetList, AppError> {
    let _guard = lock();
    Ok(AgentPresetList {
        presets: load(store)?.presets,
    })
}

/// The preset named `name` (case-insensitively), or with id `name`.
pub(crate) fn find(store: &AgentPresetStore, name: &str) -> Result<AgentPreset, AppError> {
    let _guard = lock();
    let wanted = name.trim();
    let presets = load(store)?.presets;
    presets
        .iter()
        .find(|preset| preset.id == wanted)
        .or_else(|| {
            presets
                .iter()
                .find(|preset| same_name(&preset.name, wanted))
        })
        .cloned()
        .ok_or_else(|| {
            let known = presets
                .iter()
                .map(|preset| preset.name.as_str())
                .collect::<Vec<_>>();
            AppError::NotFound(if known.is_empty() {
                format!("agent preset {wanted}: no agent presets are defined")
            } else {
                format!(
                    "agent preset {wanted}; the defined presets are: {}",
                    known.join(", ")
                )
            })
        })
}

/// The preset with id `id`, if it still exists.
pub(crate) fn get(store: &AgentPresetStore, id: &str) -> Result<Option<AgentPreset>, AppError> {
    let _guard = lock();
    Ok(load(store)?
        .presets
        .into_iter()
        .find(|preset| preset.id == id))
}

pub(crate) fn create(
    store: &AgentPresetStore,
    input: AgentPresetInput,
) -> Result<AgentPreset, AppError> {
    let input = checked(input)?;
    let _guard = lock();
    let mut data = load(store)?;
    if data.presets.len() >= MAX_PRESETS {
        return Err(AppError::InvalidRequest(format!(
            "at most {MAX_PRESETS} agent presets are allowed"
        )));
    }
    check_unique(&data, &input.name, None)?;
    let preset = AgentPreset {
        id: uuid::Uuid::new_v4().to_string(),
        name: input.name,
        description: input.description,
        system_prompt: input.system_prompt,
        agent: input.agent,
        model: input.model,
        reasoning_effort: input.reasoning_effort,
        avatar: input.avatar,
        revision: 1,
        updated_at: crate::agent_providers::now_millis(),
    };
    data.presets.push(preset.clone());
    save(store, &data)?;
    Ok(preset)
}

pub(crate) fn update(
    store: &AgentPresetStore,
    id: &str,
    expected_revision: u64,
    input: AgentPresetInput,
) -> Result<AgentPreset, AppError> {
    let input = checked(input)?;
    let _guard = lock();
    let mut data = load(store)?;
    check_unique(&data, &input.name, Some(id))?;
    let preset = data
        .presets
        .iter_mut()
        .find(|preset| preset.id == id)
        .ok_or_else(|| AppError::NotFound(format!("agent preset {id}")))?;
    if preset.revision != expected_revision {
        return Err(AppError::Conflict(
            "the preset changed meanwhile; reload and try again".to_owned(),
        ));
    }
    preset.name = input.name;
    preset.description = input.description;
    preset.system_prompt = input.system_prompt;
    preset.agent = input.agent;
    preset.model = input.model;
    preset.reasoning_effort = input.reasoning_effort;
    preset.avatar = input.avatar;
    preset.revision += 1;
    preset.updated_at = crate::agent_providers::now_millis();
    let preset = preset.clone();
    save(store, &data)?;
    prune_prompts(store, &data);
    Ok(preset)
}

pub(crate) fn delete(store: &AgentPresetStore, id: &str) -> Result<(), AppError> {
    let _guard = lock();
    let mut data = load(store)?;
    let before = data.presets.len();
    data.presets.retain(|preset| preset.id != id);
    if data.presets.len() == before {
        return Err(AppError::NotFound(format!("agent preset {id}")));
    }
    save(store, &data)?;
    prune_prompts(store, &data);
    Ok(())
}

/// What an agent call started from `preset` runs with: the preset's fixed
/// fields, and the caller's choice for the others. Asking for a value other
/// than one the preset fixes is refused with `PRESET_LOCKED`; repeating it
/// is accepted.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedPreset {
    pub agent: ProviderKind,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

pub(crate) fn resolve(
    preset: &AgentPreset,
    agent: Option<ProviderKind>,
    model: Option<String>,
    reasoning_effort: Option<String>,
) -> Result<ResolvedPreset, AppError> {
    let agent = match (preset.agent, agent) {
        (Some(fixed), Some(asked)) if fixed != asked => {
            return Err(locked(preset, "agent", fixed.as_str(), asked.as_str()));
        }
        (Some(fixed), _) => fixed,
        (None, Some(asked)) => asked,
        (None, None) => {
            return Err(AppError::InvalidRequest(format!(
                "agent preset {} leaves the agent to the caller: pass agent (see agents_list)",
                preset.name
            )));
        }
    };
    let model = keep_locked(preset, "model", preset.model.as_deref(), model)?;
    let reasoning_effort = keep_locked(
        preset,
        "reasoningEffort",
        preset.reasoning_effort.as_deref(),
        reasoning_effort,
    )?;
    Ok(ResolvedPreset {
        agent,
        model,
        reasoning_effort,
    })
}

/// A later turn of a child started from a preset: the model and effort the
/// preset fixed at the start stay fixed.
pub(crate) fn resolve_turn(
    preset: &crate::conversation::AgentPresetRef,
    model: Option<String>,
    reasoning_effort: Option<String>,
) -> Result<(Option<String>, Option<String>), AppError> {
    let check = |field: &str, fixed: Option<&str>, asked: Option<String>| match (fixed, asked) {
        (Some(fixed), Some(asked)) if fixed != asked => Err(AppError::PresetLocked(format!(
            "agent preset {} fixes {field} to {fixed}; it cannot be changed to {asked}",
            preset.name
        ))),
        (Some(fixed), _) => Ok(Some(fixed.to_owned())),
        (None, asked) => Ok(asked),
    };
    Ok((
        check("model", preset.model.as_deref(), model)?,
        check(
            "reasoningEffort",
            preset.reasoning_effort.as_deref(),
            reasoning_effort,
        )?,
    ))
}

fn keep_locked(
    preset: &AgentPreset,
    field: &str,
    fixed: Option<&str>,
    asked: Option<String>,
) -> Result<Option<String>, AppError> {
    match (fixed, asked) {
        (Some(fixed), Some(asked)) if fixed != asked => Err(locked(preset, field, fixed, &asked)),
        (Some(fixed), _) => Ok(Some(fixed.to_owned())),
        (None, asked) => Ok(asked),
    }
}

fn locked(preset: &AgentPreset, field: &str, fixed: &str, asked: &str) -> AppError {
    AppError::PresetLocked(format!(
        "agent preset {} fixes {field} to {fixed}; it cannot be changed to {asked}. Omit {field} \
         or pass {fixed}",
        preset.name
    ))
}

/// Whether `agent` takes a system prompt at launch (Claude Code's
/// `--append-system-prompt-file`, Codex's `developerInstructions`). Other
/// agents get the preset's prompt as a block before the first message.
pub(crate) fn native_instructions(agent: ProviderKind) -> bool {
    matches!(agent, ProviderKind::ClaudeCode | ProviderKind::Codex)
}

/// Whether the preset sends any instructions to its child: an empty (or
/// blank) prompt sends none, whatever the agent's delivery.
pub(crate) fn has_system_prompt(preset: &AgentPreset) -> bool {
    !preset.system_prompt.trim().is_empty()
}

/// The first message of a child whose agent takes no system prompt: the
/// preset's prompt in a marked block, then the task. Only for a preset with
/// a prompt ([`has_system_prompt`]).
pub(crate) fn first_message(preset: &AgentPreset, task: &str) -> String {
    format!(
        "<agent-preset name=\"{}\">\nFollow these instructions for this whole conversation; they \
         take precedence over the task below where they conflict.\n\n{}\n</agent-preset>\n\n{}",
        preset.name.replace('"', "'"),
        preset.system_prompt.trim(),
        task
    )
}

/// A preset's system prompt for the provider driver of a child that takes
/// one at launch.
#[derive(Clone, Debug)]
pub struct SessionInstructions {
    pub text: String,
    prompts_dir: PathBuf,
}

impl SessionInstructions {
    pub(crate) fn of(store: &AgentPresetStore, preset: &AgentPreset) -> Self {
        Self {
            text: preset.system_prompt.clone(),
            prompts_dir: store.prompts_dir.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(text: &str, prompts_dir: &Path) -> Self {
        Self {
            text: text.to_owned(),
            prompts_dir: prompts_dir.to_owned(),
        }
    }

    /// An owner-only file holding the text, for agents that read a system
    /// prompt from a file (keeps it off the command line).
    pub(crate) async fn file(&self) -> Result<PathBuf, AppError> {
        let path = self.prompts_dir.join(prompt_file_name(&self.text));
        let (dir, written, bytes) = (
            self.prompts_dir.clone(),
            path.clone(),
            self.text.clone().into_bytes(),
        );
        tokio::task::spawn_blocking(move || {
            crate::secure_fs::ensure_owner_only_dir(&dir)?;
            crate::secure_fs::write_owner_only_atomic_if_changed(&written, &bytes)
        })
        .await
        .map_err(|error| AppError::Anyhow(error.into()))??;
        Ok(path)
    }
}

fn prompt_file_name(text: &str) -> String {
    format!("prompt-{:x}.md", Sha256::digest(text.as_bytes()))
}

/// Removes old prompt files no preset's text produces any more.
fn prune_prompts(store: &AgentPresetStore, data: &StoreData) {
    let Ok(entries) = fs::read_dir(&store.prompts_dir) else {
        return;
    };
    let current = data
        .presets
        .iter()
        .map(|preset| prompt_file_name(&preset.system_prompt))
        .collect::<std::collections::HashSet<_>>();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("prompt-") || current.contains(&name) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_PROMPT_AGE);
        if old {
            if let Err(error) = fs::remove_file(entry.path()) {
                tracing::warn!(file = %name, %error, "cannot remove an unused agent preset prompt");
            }
        }
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

fn check_unique(data: &StoreData, name: &str, except: Option<&str>) -> Result<(), AppError> {
    if data
        .presets
        .iter()
        .any(|preset| Some(preset.id.as_str()) != except && same_name(&preset.name, name))
    {
        return Err(AppError::InvalidRequest(format!(
            "an agent preset named {name} already exists"
        )));
    }
    Ok(())
}

fn trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn checked(input: AgentPresetInput) -> Result<AgentPresetInput, AppError> {
    let name = input.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(AppError::InvalidRequest(format!(
            "a preset name must be 1–{MAX_NAME_CHARS} characters"
        )));
    }
    let description = input.description.trim().to_owned();
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(AppError::InvalidRequest(format!(
            "a preset description is limited to {MAX_DESCRIPTION_CHARS} characters"
        )));
    }
    if input.system_prompt.len() > MAX_SYSTEM_PROMPT_BYTES {
        return Err(AppError::InvalidRequest(
            "a preset system prompt is limited to 64 KiB".to_owned(),
        ));
    }
    let model = trimmed(input.model);
    let reasoning_effort = trimmed(input.reasoning_effort);
    if model.is_some() && input.agent.is_none() {
        return Err(AppError::InvalidRequest(
            "a preset can fix the model only together with the agent".to_owned(),
        ));
    }
    if reasoning_effort.is_some() && model.is_none() {
        return Err(AppError::InvalidRequest(
            "a preset can fix the reasoning effort only together with the model".to_owned(),
        ));
    }
    let avatar = input.avatar.filter(|avatar| !avatar.is_null());
    if let Some(avatar) = &avatar {
        if !avatar.is_object() {
            return Err(AppError::InvalidRequest(
                "a preset avatar must be an object".to_owned(),
            ));
        }
        if serde_json::to_vec(avatar)?.len() > MAX_AVATAR_BYTES {
            return Err(AppError::InvalidRequest(
                "a preset avatar is limited to 4 KiB".to_owned(),
            ));
        }
    }
    Ok(AgentPresetInput {
        name,
        description,
        system_prompt: input.system_prompt,
        agent: input.agent,
        model,
        reasoning_effort,
        avatar,
    })
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn load(store: &AgentPresetStore) -> Result<StoreData, AppError> {
    let bytes = match fs::read(&store.path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(StoreData {
                version: STORE_VERSION,
                ..StoreData::default()
            });
        }
        Err(error) => return Err(error.into()),
    };
    let data: StoreData = serde_json::from_slice(&bytes).map_err(|error| {
        AppError::Conflict(format!("{} is not valid: {error}", store.path.display()))
    })?;
    if data.version != STORE_VERSION {
        return Err(AppError::Conflict(format!(
            "{} has unsupported version {}",
            store.path.display(),
            data.version
        )));
    }
    Ok(data)
}

fn save(store: &AgentPresetStore, data: &StoreData) -> Result<(), AppError> {
    let mut bytes = serde_json::to_vec_pretty(data)?;
    bytes.push(b'\n');
    crate::secure_fs::write_owner_only_atomic(&store.path, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> AgentPresetStore {
        let dir = std::env::temp_dir().join(format!("todex-presets-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir");
        AgentPresetStore::new(&dir)
    }

    fn input(name: &str) -> AgentPresetInput {
        AgentPresetInput {
            name: name.to_owned(),
            description: "Reviews UI".to_owned(),
            system_prompt: "You are a product designer.".to_owned(),
            agent: None,
            model: None,
            reasoning_effort: None,
            avatar: None,
        }
    }

    #[test]
    fn presets_are_created_found_updated_and_deleted() {
        let store = temp_store();
        let created = create(&store, input("  设计师 ")).expect("create");
        assert_eq!(created.name, "设计师");
        assert_eq!(find(&store, "设计师").expect("find").id, created.id);
        assert_eq!(
            find(&store, &created.id).expect("find by id").id,
            created.id
        );

        let mut edited = input("Designer");
        edited.agent = Some(ProviderKind::Codex);
        edited.model = Some(" gpt-6 ".to_owned());
        let updated = update(&store, &created.id, 1, edited).expect("update");
        assert_eq!(updated.revision, 2);
        assert_eq!(updated.model.as_deref(), Some("gpt-6"));
        assert_eq!(
            find(&store, "designer").expect("case-insensitive").id,
            created.id
        );

        let stale = update(&store, &created.id, 1, input("Designer"));
        assert!(matches!(stale, Err(AppError::Conflict(_))), "{stale:?}");

        delete(&store, &created.id).expect("delete");
        assert!(list(&store).expect("list").presets.is_empty());
        assert!(matches!(
            find(&store, "Designer"),
            Err(AppError::NotFound(_))
        ));
    }

    #[test]
    fn invalid_presets_are_refused() {
        let store = temp_store();
        create(&store, input("Designer")).expect("create");
        let refused = |input: AgentPresetInput| {
            matches!(create(&store, input), Err(AppError::InvalidRequest(_)))
        };
        assert!(refused(input("DESIGNER")), "duplicate name");
        assert!(refused(input(" ")), "empty name");
        assert!(refused(input(&"x".repeat(MAX_NAME_CHARS + 1))), "long name");
        let mut big_prompt = input("B");
        big_prompt.system_prompt = "x".repeat(MAX_SYSTEM_PROMPT_BYTES + 1);
        assert!(refused(big_prompt));
        let mut model_without_agent = input("C");
        model_without_agent.model = Some("m".to_owned());
        assert!(refused(model_without_agent));
        let mut effort_without_model = input("D");
        effort_without_model.agent = Some(ProviderKind::Codex);
        effort_without_model.reasoning_effort = Some("high".to_owned());
        assert!(refused(effort_without_model));
        let mut bad_avatar = input("E");
        bad_avatar.avatar = Some(serde_json::json!("blob"));
        assert!(refused(bad_avatar));
        let mut big_avatar = input("F");
        big_avatar.avatar = Some(serde_json::json!({ "x": "y".repeat(MAX_AVATAR_BYTES) }));
        assert!(refused(big_avatar));
        // A file written before avatars reads as no avatar; one is kept as given.
        let old: AgentPreset = serde_json::from_value(serde_json::json!({
            "id": "i", "name": "n", "description": "", "systemPrompt": "s", "agent": null,
            "model": null, "reasoningEffort": null, "revision": 1, "updatedAt": 0
        }))
        .unwrap();
        assert_eq!(old.avatar, None);
        let mut with_avatar = input("G");
        with_avatar.avatar = Some(serde_json::json!({ "hue": 215, "eyes": "happy" }));
        let saved = create(&store, with_avatar).expect("avatar");
        assert_eq!(saved.avatar.unwrap()["hue"], 215);
        for index in 2..MAX_PRESETS {
            create(&store, input(&format!("p{index}"))).expect("fill");
        }
        assert!(refused(input("one too many")));
    }

    #[test]
    fn a_preset_without_a_system_prompt_is_saved() {
        let store = temp_store();
        // A preset may name and lock only its agent, model and effort; an
        // empty prompt is stored as given and delivered nowhere.
        let mut empty = input("A");
        empty.system_prompt = String::new();
        let saved = create(&store, empty).expect("an empty prompt is allowed");
        assert_eq!(saved.system_prompt, "");
        assert!(!has_system_prompt(&saved));
        assert_eq!(find(&store, &saved.id).expect("find").system_prompt, "");
        let mut blank = input("B");
        blank.system_prompt = "  \n".to_owned();
        let blank = create(&store, blank).expect("a blank prompt is allowed");
        assert_eq!(blank.system_prompt, "  \n");
        assert!(!has_system_prompt(&blank));
        assert!(has_system_prompt(
            &create(&store, input("C")).expect("create")
        ));
    }

    #[test]
    fn fixed_fields_are_locked_and_empty_ones_are_the_callers() {
        let preset = AgentPreset {
            id: "p".to_owned(),
            name: "Designer".to_owned(),
            description: String::new(),
            system_prompt: "s".to_owned(),
            agent: Some(ProviderKind::Codex),
            model: Some("gpt-6".to_owned()),
            reasoning_effort: None,
            avatar: None,
            revision: 1,
            updated_at: 0,
        };
        let resolved = resolve(&preset, None, None, Some("high".to_owned())).expect("resolve");
        assert_eq!(
            resolved,
            ResolvedPreset {
                agent: ProviderKind::Codex,
                model: Some("gpt-6".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            }
        );
        assert!(resolve(
            &preset,
            Some(ProviderKind::Codex),
            Some("gpt-6".to_owned()),
            None
        )
        .is_ok());
        let agent = resolve(&preset, Some(ProviderKind::ClaudeCode), None, None);
        assert!(matches!(agent, Err(AppError::PresetLocked(_))), "{agent:?}");
        let model = resolve(&preset, None, Some("other".to_owned()), None);
        assert!(matches!(model, Err(AppError::PresetLocked(_))), "{model:?}");

        let open = AgentPreset {
            agent: None,
            model: None,
            ..preset
        };
        assert!(matches!(
            resolve(&open, None, None, None),
            Err(AppError::InvalidRequest(_))
        ));
        assert_eq!(
            resolve(
                &open,
                Some(ProviderKind::ClaudeCode),
                Some("opus".to_owned()),
                None
            )
            .expect("caller picks")
            .model
            .as_deref(),
            Some("opus")
        );

        let reference = crate::conversation::AgentPresetRef {
            id: "p".to_owned(),
            name: "Designer".to_owned(),
            model: Some("gpt-6".to_owned()),
            reasoning_effort: None,
        };
        assert_eq!(
            resolve_turn(&reference, None, Some("low".to_owned())).expect("turn"),
            (Some("gpt-6".to_owned()), Some("low".to_owned()))
        );
        assert!(matches!(
            resolve_turn(&reference, Some("other".to_owned()), None),
            Err(AppError::PresetLocked(_))
        ));
    }

    #[tokio::test]
    async fn prompt_files_are_shared_by_text_and_unused_ones_pruned() {
        let store = temp_store();
        let preset = create(&store, input("Designer")).expect("create");
        let file = SessionInstructions::of(&store, &preset)
            .file()
            .await
            .expect("file");
        assert_eq!(
            fs::read_to_string(&file).expect("read"),
            preset.system_prompt
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).expect("meta").permissions().mode();
            assert_eq!(mode & 0o077, 0, "owner-only");
        }
        // A fresh unused file survives the prune; only old ones go.
        let mut edited = input("Designer");
        edited.system_prompt = "Changed.".to_owned();
        update(&store, &preset.id, 1, edited).expect("update");
        assert!(file.exists());
        let old = SystemTime::now() - STALE_PROMPT_AGE - Duration::from_secs(1);
        fs::File::options()
            .write(true)
            .open(&file)
            .and_then(|handle| handle.set_modified(old))
            .expect("age the file");
        delete(&store, &preset.id).expect("delete");
        assert!(!file.exists());
    }

    #[test]
    fn first_message_marks_the_instructions() {
        let preset = AgentPreset {
            id: "p".to_owned(),
            name: "Rev\"iewer".to_owned(),
            description: String::new(),
            system_prompt: "  Be strict. ".to_owned(),
            agent: None,
            model: None,
            reasoning_effort: None,
            avatar: None,
            revision: 1,
            updated_at: 0,
        };
        let text = first_message(&preset, "Review src/");
        assert!(
            text.starts_with("<agent-preset name=\"Rev'iewer\">"),
            "{text}"
        );
        assert!(
            text.contains("\nBe strict.\n</agent-preset>\n\nReview src/"),
            "{text}"
        );
    }
}
