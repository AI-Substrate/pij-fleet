//! `pij-harnesses` — per-harness discovery, binding, readiness, busy-state,
//! and interaction-safety quirks. Drift belongs here, once per harness.

mod adapter;
pub mod alts;
mod claude_settings;
pub mod codex;
pub mod codex_setup;
mod composer;
mod interaction;
mod models;
mod spawn;
mod usage_limit;

pub mod copilot_turn;
pub mod modal;
pub mod proc;
pub mod trust;

pub use adapter::{
    BindObservation, ClaudeHarness, CodexHarness, CopilotHarness, HarnessRegistry,
    ObservedBindFacts, OmpHarness, PiHarness,
};
pub use claude_settings::{
    ClaudeHookState, ClaudeInboundState, ClaudeStatuslineState, EnsurePlan, EnsureReport,
    ModelRestore, RestorePlan, SavedModel, claude_homes, claude_homes_from,
    claude_script_is_current, claude_session_homes, claude_session_homes_from, copilot_home,
    ensure_claude_inbound_accept, ensure_claude_message_display_hook,
    ensure_claude_session_start_hook, ensure_claude_statusline, ensure_claude_stop_failure_hook,
    ensure_claude_stop_hook, ensure_claude_user_prompt_submit_hook, ensure_copilot_statusline,
    inspect_claude_inbound, inspect_claude_message_display_hook, inspect_claude_session_start_hook,
    inspect_claude_statusline, inspect_claude_stop_failure_hook, inspect_claude_stop_hook,
    inspect_claude_user_prompt_submit_hook, install_claude_message_display_script,
    install_claude_session_start_script, install_claude_statusline_script,
    install_claude_stop_script, install_claude_user_prompt_submit_script,
    install_copilot_statusline_script, plan_claude_message_display_hook,
    plan_claude_session_start_hook, plan_claude_statusline, plan_claude_stop_failure_hook,
    plan_claude_stop_hook, plan_claude_user_prompt_submit_hook, plan_inbound_accept,
    plan_model_restore, plan_remove_claude_hooks, remove_claude_hooks, restore_claude_models,
    save_claude_models,
};
pub use composer::{
    CodexFooter, ComposerRegion, codex_footer_model, composer_region, parse_codex_footer,
};
pub use interaction::{
    InjectionVerdict, InteractionGate, ObservedComposer, StagedSubmission, TapDrains,
};
pub use models::{ModelCatalog, omp_model_shows, resolve_omp_model};
pub use spawn::{
    CopilotProviderWiring, SpawnPlan, SpawnPlanInput, SpawnedChild, build_spawn_plan,
    observed_launch_command, pane_env_args, usable_observer_executable,
    validate_executable_override,
};
pub use usage_limit::{ClaudeUsageLimits, TAIL_BYTES, local_clock_text};
