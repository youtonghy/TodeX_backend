//! Native provider drivers for TodeX 2.0.

mod acp;
pub(crate) mod antigravity;
mod claude;
pub(crate) mod claude_region;
mod cli_manager;
pub(crate) mod codex;
pub(crate) mod deepseek_harness;
mod devin;
mod discovery;
mod doctor;
mod grok;
pub(crate) mod mcp_injection;
mod omp;
mod opencode;
mod pi;
mod plan;
pub(crate) mod process;
pub(crate) mod process_registry;
pub(crate) mod profile;
mod resident;
mod rpc;
mod supervisor;
pub(crate) mod types;

pub(crate) use cli_manager::{
    read_current_version, run_install, run_upgrade, CliLocks, CliManager, CliOperationAction,
    CliUpgradeOperation, CliVersionsResponse, ManagedCli,
};
pub(crate) use devin::devin_cli_environment;
pub(crate) use doctor::inspect_providers;
pub(crate) use grok::{grok_cli_environment, inspect_grok};
pub(crate) use supervisor::{
    plan_policy_deletions, refuse_private, CleanupSkip, ConversationHooks, NativeSessionRef,
    PolicyCandidate, PolicyRule,
};
pub use supervisor::{
    CancelOutcome, CleanupReport, CleanupThresholds, ConversationPrompt, ConversationSupervisor,
    FollowUpAddOutcome, PromptContentRef, PromptSkillRef, RollbackMode,
};
pub use types::{AfterPlan, PermissionDecision, PermissionOutcome, PermissionPolicy, Replan};

#[cfg(test)]
mod control_tests;
#[cfg(test)]
pub(crate) mod golden_support;
