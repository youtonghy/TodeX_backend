//! Plan mode for Pi, which has none of its own.
//!
//! Every Pi runtime loads TodeX's extension (`plan_extension.js`). A turn in
//! `workMode: "plan"` switches it on with `/todex-plan on` before the prompt:
//! the extension then blocks every tool it does not know to be read-only and
//! offers Pi an `ExitPlanMode` tool. Calling that tool opens a dialog
//! ([`REVIEW_TITLE`]) holding the plan, which goes out as the shared plan
//! review (`kind: "plan"`). The decision comes back to the turn's read loop as
//! a [`DECISION_FRAME`]: reading a frame cannot itself send RPC commands and
//! wait for their answers.
//!
//! On approval the turn selects the prompt's `afterPlan` model and thinking
//! level before it answers the dialog, so Pi's next model request already runs
//! on them, and reports `plan_handoff`. When Pi refuses that model the plan
//! stays approved but Pi stops: the next implement prompt starts it, rather
//! than the plan model implementing it.
//!
//! The gate fails closed: a plan prompt is refused when the extension did not
//! load. It is a tool gate, not an OS sandbox.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tokio::sync::watch;

use crate::conversation::ProviderKind;
use crate::error::AppError;
use crate::provider::types::{
    plan_rejection_message, plan_review_options, AfterPlan, DriverEventSink, DriverPrompt,
    PermissionOutcome, TurnModeHandle,
};

use super::{pi_configuration, pi_configure, pi_model_id, PiRpc};

const EXTENSION_SOURCE: &str = include_str!("plan_extension.js");
const EXTENSION_FILE: &str = "todex-plan.mjs";

/// The extension's command; an implementation detail, kept out of catalogs.
pub(super) const COMMAND: &str = "todex-plan";
/// Title of the `editor` dialog whose `prefill` is the plan to review.
const REVIEW_TITLE: &str = "todex:plan-review";
/// Type of the frame carrying a review's decision to the turn's read loop.
pub(super) const DECISION_FRAME: &str = "todex_plan_decision";

/// Where the daemon keeps the extension Pi loads.
pub(super) fn extension_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join("providers")
        .join(ProviderKind::Pi.as_str())
        .join(EXTENSION_FILE)
}

/// Writes the extension, restoring an edited or outdated copy.
pub(super) fn write_extension(path: &Path) -> Result<(), AppError> {
    let parent = path.parent().ok_or_else(|| {
        AppError::ProviderUnavailable("Pi plan extension path has no parent".to_owned())
    })?;
    crate::secure_fs::ensure_owner_only_dir(parent)?;
    crate::secure_fs::write_owner_only_atomic_if_changed(path, EXTENSION_SOURCE.as_bytes())?;
    Ok(())
}

/// Whether an `extension_ui_request` hands in a plan.
pub(super) fn is_review(message: &Value) -> bool {
    message.get("method").and_then(Value::as_str) == Some("editor")
        && message.get("title").and_then(Value::as_str) == Some(REVIEW_TITLE)
}

/// Turns the runtime's plan gate on or off when it differs from `planning`.
pub(super) async fn set_gate(rpc: &mut PiRpc<'_>, planning: bool) -> Result<(), AppError> {
    if rpc.plan_gate == planning {
        return Ok(());
    }
    if planning {
        // Without the extension, Pi would take the command for a prompt.
        rpc.process
            .send(&json!({"id":"plan-commands","type":"get_commands"}))
            .await?;
        let response = rpc.wait_response("plan-commands").await?;
        let loaded = response
            .pointer("/data/commands")
            .and_then(Value::as_array)
            .is_some_and(|commands| {
                commands
                    .iter()
                    .any(|command| command.get("name").and_then(Value::as_str) == Some(COMMAND))
            });
        if !loaded {
            return Err(AppError::ProviderUnavailable(
                "Pi did not load TodeX's plan extension, so Plan mode cannot keep it read-only; the prompt was not sent".to_owned(),
            ));
        }
    }
    let mode = if planning { "on" } else { "off" };
    rpc.process
        .send(&json!({"id":"plan-gate","type":"prompt","message":format!("/{COMMAND} {mode}")}))
        .await?;
    rpc.wait_response("plan-gate").await?;
    rpc.plan_gate = planning;
    Ok(())
}

/// Asks the user to review the plan in `request` and returns the
/// [`DECISION_FRAME`]. Waits as long as the turn does; `closing` ends it with
/// the turn's other dialogs.
pub(super) async fn review(
    request: Value,
    sink: DriverEventSink,
    parent_cancel: Option<watch::Receiver<bool>>,
    mut closing: watch::Receiver<bool>,
) -> Result<Value, AppError> {
    let Some(id) = request.get("id").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    let plan = request
        .get("prefill")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (cancel_tx, mut cancel) = watch::channel(false);
    let decision = sink.request_permission(
        id.to_owned(),
        "plan",
        "Approve Pi's plan?",
        json!({
            "provider": "pi",
            "tool_name": "ExitPlanMode",
            "input": { "plan": plan },
            "plan": plan,
        }),
        plan_review_options(),
        &mut cancel,
    );
    tokio::pin!(decision);
    let ended = async {
        let mut parent = parent_cancel;
        tokio::select! {
            () = signalled(&mut closing) => {}
            () = async {
                match parent.as_mut() {
                    Some(parent) => signalled(parent).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
    };
    let decision = tokio::select! {
        decision = &mut decision => match decision {
            Ok(decision) => decision,
            Err(AppError::InvalidRequest(_)) => return Ok(cancelled(id)),
            Err(error) => return Err(error),
        },
        () = ended => {
            cancel_tx.send_replace(true);
            let _ = decision.await;
            return Ok(cancelled(id));
        }
    };
    let approved = matches!(
        decision.outcome,
        PermissionOutcome::AllowOnce | PermissionOutcome::AllowAlways
    );
    Ok(json!({
        "type": DECISION_FRAME,
        "id": id,
        "approved": approved,
        "message": (!approved).then(|| plan_rejection_message(&decision)),
    }))
}

async fn signalled(signal: &mut watch::Receiver<bool>) {
    // A dropped sender ends the turn as well.
    let _ = signal.wait_for(|set| *set).await;
}

fn cancelled(id: &str) -> Value {
    json!({"type":"extension_ui_response","id":id,"cancelled":true})
}

fn answer(id: &Value, decision: Value) -> Value {
    json!({"type":"extension_ui_response","id":id,"value":decision.to_string()})
}

/// What goes to Pi for a finished dialog task when no turn reads its frames
/// anymore: a decision nobody can act on is withdrawn.
pub(super) fn settle_unread(answer: Value) -> Value {
    if answer.get("type").and_then(Value::as_str) == Some(DECISION_FRAME) {
        return cancelled(answer.get("id").and_then(Value::as_str).unwrap_or_default());
    }
    answer
}

/// The answer to a plan Pi hands in outside a TodeX turn.
pub(super) fn refuse_between_turns(request: &Value) -> Value {
    answer(
        request.get("id").unwrap_or(&Value::Null),
        json!({
            "decision": "reject",
            "message": "No one can review the plan right now. Stop and submit it again after the user's next message.",
        }),
    )
}

/// Moves `prompt`, the settings of a plan turn, on to implementing.
pub(super) fn leave_plan(prompt: &mut DriverPrompt, after_plan: Option<&AfterPlan>) {
    prompt.work_mode = Some("implement".to_owned());
    if let Some(after_plan) = after_plan {
        prompt.model = Some(after_plan.model.clone());
        prompt
            .reasoning_effort
            .clone_from(&after_plan.reasoning_effort);
        prompt.permission_mode = Some(after_plan.permission_mode.clone());
    }
    prompt.after_plan = None;
}

/// Applies a plan review's decision to the running turn and answers Pi. After
/// an approval that takes effect now, `prompt` holds the execute settings.
pub(super) async fn apply_decision(
    rpc: &mut PiRpc<'_>,
    prompt: &mut DriverPrompt,
    sink: &DriverEventSink,
    mode: Option<&TurnModeHandle>,
    decision: &Value,
) -> Result<(), AppError> {
    let id = decision.get("id").cloned().unwrap_or(Value::Null);
    if decision.get("approved").and_then(Value::as_bool) != Some(true) {
        let reply = json!({"decision":"reject","message":decision.get("message")});
        return rpc.process.send(&answer(&id, reply)).await;
    }
    let after_plan = prompt.after_plan.clone();
    if let Some(after_plan) = &after_plan {
        let failure = select_execute_model(rpc, prompt, sink, after_plan).await?;
        sink.emit(
            "provider.event",
            handoff_event(after_plan, failure.as_deref()),
        )
        .await?;
        if failure.is_some() {
            // Still gated; the next implement prompt opens the gate.
            return rpc
                .process
                .send(&answer(&id, json!({"decision":"approve_later"})))
                .await;
        }
    }
    leave_plan(prompt, after_plan.as_ref());
    if let Some(mode) = mode {
        mode.switch_to(
            prompt.permission_mode.as_deref().unwrap_or("full-access"),
            "implement",
        );
    }
    // The extension opens the gate itself once it reads the approval.
    rpc.plan_gate = false;
    rpc.plan_exit = Some(after_plan);
    rpc.process
        .send(&answer(&id, json!({"decision":"approve"})))
        .await
}

/// Selects the execute model and thinking level for Pi's next model request.
/// Returns why Pi refused the model; an exchange that broke down is an error.
async fn select_execute_model(
    rpc: &mut PiRpc<'_>,
    prompt: &DriverPrompt,
    sink: &DriverEventSink,
    after_plan: &AfterPlan,
) -> Result<Option<String>, AppError> {
    match pi_configure(rpc, "plan-handoff", Some(&after_plan.model), None).await {
        Ok(()) => {}
        Err(AppError::InvalidRequest(error)) => return Ok(Some(error)),
        Err(error) => return Err(error),
    }
    if let Some(level) = after_plan.reasoning_effort.as_deref() {
        match pi_configure(rpc, "plan-handoff", None, Some(level)).await {
            Ok(()) => {}
            Err(AppError::InvalidRequest(error)) => {
                tracing::warn!(%error, "Pi did not take the execute thinking level");
            }
            Err(error) => return Err(error),
        }
    }
    rpc.process
        .send(&json!({"id":"plan-handoff-state","type":"get_state"}))
        .await?;
    let state = rpc.wait_response("plan-handoff-state").await?;
    let mut requested = prompt.clone();
    leave_plan(&mut requested, Some(after_plan));
    sink.emit("turn.configuration", pi_configuration(&state, &requested))
        .await?;
    let model = state.pointer("/data/model").and_then(pi_model_id);
    Ok(
        (model.as_deref() != Some(after_plan.model.as_str())).then(|| {
            format!(
                "Pi runs {} instead",
                model.as_deref().unwrap_or("an unknown model")
            )
        }),
    )
}

/// The `provider.event` reporting the handoff, shaped like Claude Code's.
fn handoff_event(after_plan: &AfterPlan, failure: Option<&str>) -> Value {
    let reason = match failure {
        None => "Plan approved; Pi continues this turn with the execute model.".to_owned(),
        Some(failure) => format!(
            "Plan approved, but Pi did not switch to the execute model ({failure}); implementation starts with the next prompt."
        ),
    };
    json!({
        "provider": "pi",
        "providerMethod": "plan_handoff",
        "metadata": {
            "workMode": "implement",
            "model": after_plan.model,
            "reasoningEffort": after_plan.reasoning_effort,
            "permissionMode": after_plan.permission_mode,
            "applied": if failure.is_none() { "now" } else { "next_turn" },
            "reason": reason,
        },
    })
}
