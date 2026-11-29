//! Workspace checkpoints of conversations: the snapshots taken around turns
//! and rolling a conversation's files back to one (`conversation.rollback`).
//! The Git side is [`crate::checkpoints`].

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{refuse_private, ConversationSupervisor};
use crate::checkpoints::{ChangeSet, CheckpointId, CheckpointInfo};
use crate::conversation::ConversationManifest;
use crate::error::AppError;

/// Put ahead of the first prompt after an in-place rollback, so the agent
/// does not edit from its memory of files that changed under it.
pub(super) const RESTORE_NOTE: &str = "[TodeX] Since your last turn the user rolled the workspace files back to an earlier checkpoint. Files may differ from what you remember: re-read a file before you edit it.\n\n";

/// How `conversation.rollback` treats the conversation.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RollbackMode {
    /// Restore the files and continue in this conversation.
    FilesOnly,
    /// Restore the files and fork the conversation through the checkpoint's
    /// turn (`forkAt`), so the agent's context matches them.
    Fork,
}

/// Result of [`ConversationSupervisor::rollback_owned`].
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RollbackOutcome {
    /// The conversation to continue in: the fork, or the rolled-back one.
    pub conversation_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    pub mode: RollbackMode,
    pub checkpoint_id: String,
    /// Restores the files as they were before this rollback (on the
    /// rolled-back conversation).
    pub undo_checkpoint_id: String,
    pub changed_files: usize,
}

/// `GET /v2/conversations/{id}/checkpoints/{checkpointId}/preview`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointPreview {
    pub checkpoint_id: String,
    #[serde(flatten)]
    pub changes: ChangeSet,
    /// Why a rollback would be refused now: `running` (this conversation)
    /// or `workspaceBusy` (another conversation runs in the workspace).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<&'static str>,
}

impl ConversationSupervisor {
    /// Whether this daemon takes checkpoints (`/v2/version` `checkpoints`).
    pub(crate) fn checkpoints_available(&self) -> bool {
        self.checkpoints.available()
    }

    /// Runs the checkpoint maintenance pass periodically.
    pub(crate) fn spawn_checkpoint_maintenance(&self) -> tokio::task::JoinHandle<()> {
        self.checkpoints.spawn_maintenance()
    }

    fn checkpointed(&self, manifest: &ConversationManifest) -> bool {
        // Private conversations leave nothing on disk.
        self.checkpoints.available() && !manifest.ephemeral
    }

    /// Before a conversation's first turn: snapshots the workspace it starts
    /// from. Best effort; a failure only means there is no `base`.
    pub(super) async fn checkpoint_baseline(&self, manifest: &ConversationManifest) {
        if !self.checkpointed(manifest) {
            return;
        }
        match self
            .checkpoints
            .has_any(&manifest.workspace, &manifest.id)
            .await
        {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(conversation_id = %manifest.id, %error, "cannot read the conversation's checkpoints");
                return;
            }
        }
        if let Err(error) = self
            .checkpoints
            .record(&manifest.workspace, &manifest.id, &CheckpointId::Base, None)
            .await
        {
            tracing::info!(conversation_id = %manifest.id, %error, "no checkpoint before the first turn");
        }
    }

    /// After a turn's terminal event, while it still holds the conversation:
    /// snapshots the workspace and journals `checkpoint.created`. A failure
    /// is logged; the turn has no checkpoint then.
    pub(super) async fn checkpoint_turn(
        &self,
        conversation_id: &str,
        workspace: &Path,
        ephemeral: bool,
        turn_id: &str,
        terminal: &str,
    ) {
        if ephemeral
            || !self.checkpoints.available()
            || self.shutting_down.load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let id = CheckpointId::Turn(turn_id.to_owned());
        match self
            .checkpoints
            .record(workspace, conversation_id, &id, Some(terminal))
            .await
        {
            Ok(info) => {
                if let Err(error) = self
                    .emit(
                        conversation_id,
                        "checkpoint.created",
                        json!({
                            "turnId": turn_id,
                            "checkpointId": info.checkpoint_id,
                            "skippedCount": info.skipped_count,
                        }),
                    )
                    .await
                {
                    tracing::warn!(conversation_id, %error, "cannot journal a checkpoint");
                }
            }
            Err(error) => {
                tracing::warn!(conversation_id, turn_id, %error, "no checkpoint after this turn")
            }
        }
    }

    pub(super) async fn remove_checkpoints(&self, manifest: &ConversationManifest) {
        if manifest.ephemeral {
            return;
        }
        if let Err(error) = self
            .checkpoints
            .remove_conversation(&manifest.workspace, &manifest.id)
            .await
        {
            tracing::warn!(conversation_id = %manifest.id, %error, "cannot remove the checkpoints of a removed conversation");
        }
    }

    /// Gives a fork the checkpoints of the turns it kept.
    pub(super) async fn copy_checkpoints(
        &self,
        source: &ConversationManifest,
        fork: &ConversationManifest,
    ) {
        if !self.checkpointed(source) {
            return;
        }
        let listed = match self.checkpoints.list(&source.workspace, &source.id).await {
            Ok(listed) => listed,
            Err(error) => {
                tracing::warn!(conversation_id = %source.id, %error, "cannot list checkpoints to copy into a fork");
                return;
            }
        };
        let mut kept = Vec::new();
        for info in listed {
            let Some(turn_id) = info.turn_id else {
                continue;
            };
            if matches!(self.turn_terminal(&fork.id, &turn_id).await, Ok(Some(_))) {
                kept.push(turn_id);
            }
        }
        let copied = self
            .checkpoints
            .copy(&source.workspace, &source.id, &fork.id, |id| match id {
                CheckpointId::Base => true,
                CheckpointId::Turn(turn_id) => kept.contains(turn_id),
                CheckpointId::Undo(_) => false,
            })
            .await;
        if let Err(error) = copied {
            tracing::warn!(conversation_id = %fork.id, %error, "cannot copy checkpoints into a fork");
        }
    }

    pub async fn list_checkpoints_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
    ) -> Result<Vec<CheckpointInfo>, AppError> {
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        if !self.checkpointed(&manifest) {
            return Ok(Vec::new());
        }
        self.checkpoints
            .list(&manifest.workspace, &manifest.id)
            .await
    }

    pub async fn preview_checkpoint_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        checkpoint_id: &str,
    ) -> Result<CheckpointPreview, AppError> {
        let id = CheckpointId::parse(checkpoint_id)?;
        let manifest = self.get_owned(owner_id, conversation_id).await?;
        refuse_private(&manifest, "rolled back")?;
        self.validate_workspace(&manifest.workspace)?;
        let changes = self
            .checkpoints
            .preview(&manifest.workspace, &manifest.id, &id)
            .await?;
        let blocked = if self.active.contains_key(conversation_id) {
            Some("running")
        } else if self.workspace_busy(&manifest).await {
            Some("workspaceBusy")
        } else {
            None
        };
        Ok(CheckpointPreview {
            checkpoint_id: id.as_str().to_owned(),
            changes,
            blocked,
        })
    }

    /// Whether a conversation other than `manifest`'s runs in a directory
    /// that contains, or is inside, its workspace.
    async fn workspace_busy(&self, manifest: &ConversationManifest) -> bool {
        let others = self
            .active
            .iter()
            .map(|entry| entry.key().clone())
            .filter(|id| *id != manifest.id)
            .collect::<Vec<_>>();
        for id in others {
            if let Ok(other) = self.store.get(&id).await {
                if other.workspace.starts_with(&manifest.workspace)
                    || manifest.workspace.starts_with(&other.workspace)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Rolls the conversation's workspace files back to a checkpoint. With
    /// [`RollbackMode::Fork`] the conversation is first forked through the
    /// checkpoint's turn; when the files then cannot be written, the fork is
    /// removed again. The files as they were before are kept as an undo
    /// checkpoint of this conversation.
    pub async fn rollback_owned(
        &self,
        owner_id: &str,
        conversation_id: &str,
        checkpoint_id: &str,
        mode: RollbackMode,
    ) -> Result<RollbackOutcome, AppError> {
        let id = CheckpointId::parse(checkpoint_id)?;
        if !self.checkpoints.available() {
            return Err(AppError::Unsupported(
                "Workspace checkpoints are turned off on this server.".to_owned(),
            ));
        }
        let through_turn = match (&id, mode) {
            (CheckpointId::Turn(turn_id), RollbackMode::Fork) => Some(turn_id.clone()),
            (_, RollbackMode::Fork) => {
                return Err(AppError::InvalidRequest(
                    "Only a turn checkpoint can be rolled back with a fork.".to_owned(),
                ))
            }
            (_, RollbackMode::FilesOnly) => None,
        };
        let _request_guard = self.request_gate(conversation_id).lock_owned().await;
        let source = self.writable_owned(owner_id, conversation_id).await?;
        refuse_private(&source, "rolled back")?;
        let driver = match through_turn {
            Some(_) => Some(self.fork_driver(&source, true).await?),
            None => None,
        };
        let _cli_permit = match driver {
            Some(_) => Some(
                self.start_permits(source.provider, source.provider_profile.as_deref())
                    .await,
            ),
            None => None,
        };
        let cleanup = self.reserve(
            &source,
            "rollback",
            "Wait for the active turn to finish before rolling back.",
        )?;
        self.validate_workspace(&source.workspace)?;
        if self.workspace_busy(&source).await {
            return Err(AppError::Conflict(
                "Another conversation is running in this workspace; wait for it to finish before rolling back.".to_owned(),
            ));
        }
        let prepared = self
            .checkpoints
            .prepare_restore(&source.workspace, &source.id, &id)
            .await?;
        let undo_checkpoint_id = prepared.undo_id.clone();
        let changed_files = prepared.changes.total_changes;
        let fork = match (driver, through_turn) {
            (Some(driver), Some(turn_id)) => Some(
                self.fork_reserved(owner_id, &source, driver, None, Some(turn_id))
                    .await?,
            ),
            _ => None,
        };
        if let Err(error) = self.checkpoints.apply(prepared).await {
            if let Some(fork) = &fork {
                if let Err(remove) = self.store.delete(&fork.id).await {
                    tracing::warn!(conversation_id = %fork.id, error = %remove, "cannot remove the fork of a failed rollback");
                } else {
                    self.release_removed(fork, Some("rollback_failed")).await;
                }
            }
            return Err(error);
        }
        let mut payload = json!({
            "checkpointId": id.as_str(),
            "mode": mode,
            "undoCheckpointId": undo_checkpoint_id,
            "changedFiles": changed_files,
        });
        if let CheckpointId::Turn(turn_id) = &id {
            payload["turnId"] = json!(turn_id);
        }
        if let Some(fork) = &fork {
            payload["forkConversationId"] = json!(fork.id);
        }
        if let Err(error) = self
            .emit(conversation_id, "checkpoint.restored", payload.clone())
            .await
        {
            tracing::warn!(conversation_id, %error, "cannot journal a rollback");
        }
        if let Some(fork) = &fork {
            self.copy_checkpoints(&source, fork).await;
            payload["sourceConversationId"] = json!(conversation_id);
            if let Err(error) = self.emit(&fork.id, "checkpoint.restored", payload).await {
                tracing::warn!(conversation_id = %fork.id, %error, "cannot journal a rollback");
            }
        } else {
            self.restore_notes.insert(conversation_id.to_owned(), ());
        }
        drop(cleanup);
        Ok(RollbackOutcome {
            conversation_id: fork
                .as_ref()
                .map_or_else(|| conversation_id.to_owned(), |fork| fork.id.clone()),
            forked_from: fork.as_ref().map(|_| conversation_id.to_owned()),
            mode,
            checkpoint_id: id.as_str().to_owned(),
            undo_checkpoint_id,
            changed_files,
        })
    }
}
