#![forbid(unsafe_code)]

pub mod format;
pub mod meta;
pub mod models;
pub mod prelude;
pub mod rules;
pub mod runtime;
pub mod step_key;

#[cfg(test)]
mod tests;

pub use format::{
    DataDelivery, NoopMasker, RunReply, RunReplyInput, SecretMasker, check_step_result_size,
    decide_data_delivery, extract_json_candidates, extract_json_value, format_run_reply,
    last_fenced_block, last_json_container, mask_status_lines, mask_step_output, mask_step_summary,
    normalize_lane, normalize_status_line, step_display_name, truncate_raw_text,
    truncate_step_detail, truncate_utf8_bytes, unwrap_structured_output_result,
};
pub use meta::{
    MetaError, WorkflowMeta, check_reload_immutability, is_valid_mention_name, is_valid_meta_name,
    meta_text, parse_meta,
};
pub use models::{
    DEFAULT_WORKFLOW_TIMEOUT_SECS, HandlerEvent, LEASE_MS, LEASE_RENEW_MS, Lease, LinkEnvelope,
    MAX_COMMAND_OUTPUT_BYTES, MAX_FAILED_STEPS_SUMMARY, MAX_INLINE_DATA_BYTES, MAX_LANE_RUNES,
    MAX_MENTION_NAME_LEN, MAX_META_NAME_LEN, MAX_SCRIPT_BYTES, MAX_STATE_BYTES,
    MAX_STATUS_LINE_RUNES, MAX_STATUS_LINES, MAX_STEP_DETAIL_BYTES, MAX_STEP_NAME_RUNES,
    MAX_STEP_RESULT_BYTES, MAX_WORKFLOW_COUNT, MAX_WORKFLOW_TIMEOUT_SECS, MIN_WORKFLOW_COUNT,
    MIN_WORKFLOW_TIMEOUT_SECS, SERVICE_BACKOFF_SECS, SERVICE_MAX_HANDOVERS,
    STEP_BRANCH_RETENTION_MS, ScriptEnd, ScriptFailure, ServedStats, ServiceEventRow,
    ServiceKeyCount, ServiceMode, ServiceRunState, StatusLine, StepKind, StepState, StepUsage,
    WORKER_MEMORY_BYTES, WorkflowConflict, WorkflowEffective, WorkflowFeature,
    WorkflowFeatureFlags, WorkflowMergeRecord, WorkflowRunRecord, WorkflowSetting,
    WorkflowSettings, WorkflowStarters, WorkflowState, WorkflowStepRecord,
};
pub use prelude::{CREW_API, CREW_PRELUDE, build_script_envelope, rewrite_meta_export};
pub use rules::{
    ClaimOutcome, ClaimRequest, EnqueueOutcome, ExpiredStepBranch, PauseState, RuleError,
    StartContext, StepBranchCandidate, StepBranchExpiryInput, ack_service_event,
    apply_pause_transition, can_manage_workflow, check_can_manage_workflow, check_can_start,
    check_feature_allowed, check_profiles_allowed, claim_service_events, effective_timeout_secs,
    effective_worker_limit, enqueue_service_event, filter_deletable_remote_branches,
    is_step_branch_name, is_step_paused, is_valid_oid, render_workflow_context_section,
    renew_service_lease, resolve_running_worker, select_expired_step_branches, service_key_counts,
    service_restart_backoff_secs, settings_changed, settings_named, settings_over,
    validate_settings_change,
};
pub use runtime::{
    BoxFuture, CancelFlag, HostBridge, RuntimeError, ScriptCall, ScriptReply, ScriptRequest,
    ScriptRuntime,
};
pub use step_key::{
    StepKeyInput, StepKeyTracker, base_step_key, canonical_json, sha256_hex, strip_lane,
};
