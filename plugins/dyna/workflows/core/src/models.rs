use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

pub const MAX_SCRIPT_BYTES: usize = 1 << 20;
pub const MAX_STEP_RESULT_BYTES: usize = 1 << 20;
pub const MAX_STEP_DETAIL_BYTES: usize = 64 << 10;
pub const MAX_COMMAND_OUTPUT_BYTES: usize = 64 << 10;
pub const MAX_STATE_BYTES: usize = 64 << 10;
pub const MAX_INLINE_DATA_BYTES: usize = 1024;
pub const MAX_STEP_NAME_RUNES: usize = 80;
pub const MAX_LANE_RUNES: usize = 80;
pub const MAX_STATUS_LINE_RUNES: usize = 200;
pub const MAX_STATUS_LINES: usize = 20;
pub const MAX_FAILED_STEPS_SUMMARY: usize = 20;
pub const MAX_META_NAME_LEN: usize = 57;
pub const MAX_MENTION_NAME_LEN: usize = 64;
pub const DEFAULT_WORKFLOW_TIMEOUT_SECS: u32 = 5 * 60 * 60;
pub const MIN_WORKFLOW_TIMEOUT_SECS: u32 = 1;
pub const MAX_WORKFLOW_TIMEOUT_SECS: u32 = 30 * 24 * 60 * 60;
pub const MIN_WORKFLOW_COUNT: u32 = 0;
pub const MAX_WORKFLOW_COUNT: u32 = 10_000;
pub const WORKER_MEMORY_BYTES: u64 = 512 << 20;
pub const SERVICE_MAX_HANDOVERS: u32 = 3;
pub const LEASE_MS: i64 = 30_000;
pub const LEASE_RENEW_MS: i64 = 10_000;
pub const SERVICE_BACKOFF_SECS: [u64; 3] = [60, 300, 1800];
pub const STEP_BRANCH_RETENTION_MS: i64 = 14 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowState {
    #[default]
    Running,
    Done,
    Failed,
    Stopped,
}

impl WorkflowState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Agent,
    #[serde(rename = "run")]
    Command,
    Post,
    Workflow,
    Log,
}

impl StepKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Command => "run",
            Self::Post => "post",
            Self::Workflow => "workflow",
            Self::Log => "log",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    #[default]
    Running,
    Done,
    Failed,
    Stopped,
}

impl StepState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StepUsage {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl StepUsage {
    pub fn plus(&self, other: &Self) -> Self {
        Self {
            model: if self.model.is_empty() {
                other.model.clone()
            } else {
                self.model.clone()
            },
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            cache_read_tokens: self
                .cache_read_tokens
                .saturating_add(other.cache_read_tokens),
            cache_write_tokens: self
                .cache_write_tokens
                .saturating_add(other.cache_write_tokens),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLine {
    pub text: String,
    pub at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceRunState {
    #[default]
    Starting,
    Serving,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceKeyCount {
    pub key: String,
    pub waiting: usize,
    pub in_flight: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ServedStats {
    #[serde(default)]
    pub state: ServiceRunState,
    #[serde(default)]
    pub handled: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_ms: Option<i64>,
    #[serde(default)]
    pub usage: StepUsage,
}

const fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Lease {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub claimed_by: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub lease_until_ms: i64,
}

impl Lease {
    pub fn is_claimed(&self) -> bool {
        !self.claimed_by.is_empty()
    }

    pub fn is_live(&self, now_ms: i64) -> bool {
        self.is_claimed() && self.lease_until_ms > now_ms
    }

    pub fn take(&mut self, owner: &str, now_ms: i64) {
        owner.clone_into(&mut self.claimed_by);
        self.lease_until_ms = now_ms.saturating_add(LEASE_MS);
    }

    pub fn renew(&mut self, owner: &str, now_ms: i64) -> bool {
        if self.claimed_by != owner {
            return false;
        }
        self.lease_until_ms = now_ms.saturating_add(LEASE_MS);
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceEventRow {
    pub row_id: i64,
    pub key: String,
    pub event: Value,
    #[serde(default)]
    pub attempts: u32,
    #[serde(flatten)]
    pub lease: Lease,
    #[serde(default)]
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowConflict {
    pub step: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowMergeRecord {
    pub branch: String,
    pub commit: String,
    #[serde(default)]
    pub merged: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<WorkflowConflict>,
    #[serde(default)]
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkflowRunRecord {
    pub id: String,
    pub room_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub starter: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subscription_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub script: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub commit_sha: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default)]
    pub state: WorkflowState,
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused_steps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub released_steps: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resume_of: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub status_lines: Vec<StatusLine>,
    #[serde(default)]
    pub served: ServedStats,
    #[serde(default)]
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    #[serde(flatten)]
    pub lease: Lease,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStepRecord {
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent: String,
    pub kind: StepKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phase: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lane: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub profile: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub state: StepState,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub worker_session_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub raw_text: String,
    #[serde(default)]
    pub tool_calls: u32,
    #[serde(default)]
    pub usage: StepUsage,
    #[serde(default)]
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStarters {
    #[default]
    Any,
    Leads,
    Root,
    Off,
}

impl WorkflowStarters {
    pub const ALL: [Self; 4] = [Self::Any, Self::Leads, Self::Root, Self::Off];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Leads => "leads",
            Self::Root => "root",
            Self::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "any" => Some(Self::Any),
            "leads" => Some(Self::Leads),
            "root" => Some(Self::Root),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowFeature {
    Worktree,
    Merge,
    Run,
    Workflow,
    Post,
    Resume,
}

impl WorkflowFeature {
    pub const ALL: [Self; 6] = [
        Self::Worktree,
        Self::Merge,
        Self::Run,
        Self::Workflow,
        Self::Post,
        Self::Resume,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Worktree => "worktree",
            Self::Merge => "merge",
            Self::Run => "run",
            Self::Workflow => "workflow",
            Self::Post => "post",
            Self::Resume => "resume",
        }
    }

    pub const fn as_setting(self) -> WorkflowSetting {
        match self {
            Self::Worktree => WorkflowSetting::Worktree,
            Self::Merge => WorkflowSetting::Merge,
            Self::Run => WorkflowSetting::Run,
            Self::Workflow => WorkflowSetting::Workflow,
            Self::Post => WorkflowSetting::Post,
            Self::Resume => WorkflowSetting::Resume,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "worktree" => Some(Self::Worktree),
            "merge" => Some(Self::Merge),
            "run" => Some(Self::Run),
            "workflow" => Some(Self::Workflow),
            "post" => Some(Self::Post),
            "resume" => Some(Self::Resume),
            _ => None,
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Worktree => 1 << 0,
            Self::Merge => 1 << 1,
            Self::Run => 1 << 2,
            Self::Workflow => 1 << 3,
            Self::Post => 1 << 4,
            Self::Resume => 1 << 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkflowSetting {
    #[serde(rename = "start")]
    Start,
    #[serde(rename = "maxRuns")]
    MaxRuns,
    #[serde(rename = "maxWorkers")]
    MaxWorkers,
    #[serde(rename = "profiles")]
    Profiles,
    #[serde(rename = "size")]
    Size,
    #[serde(rename = "timeout")]
    Timeout,
    #[serde(rename = "worktree")]
    Worktree,
    #[serde(rename = "merge")]
    Merge,
    #[serde(rename = "run")]
    Run,
    #[serde(rename = "workflow")]
    Workflow,
    #[serde(rename = "post")]
    Post,
    #[serde(rename = "resume")]
    Resume,
}

impl WorkflowSetting {
    pub const ALL: [Self; 12] = [
        Self::Start,
        Self::MaxRuns,
        Self::MaxWorkers,
        Self::Profiles,
        Self::Size,
        Self::Timeout,
        Self::Worktree,
        Self::Merge,
        Self::Run,
        Self::Workflow,
        Self::Post,
        Self::Resume,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::MaxRuns => "maxRuns",
            Self::MaxWorkers => "maxWorkers",
            Self::Profiles => "profiles",
            Self::Size => "size",
            Self::Timeout => "timeout",
            Self::Worktree => "worktree",
            Self::Merge => "merge",
            Self::Run => "run",
            Self::Workflow => "workflow",
            Self::Post => "post",
            Self::Resume => "resume",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "start" => Some(Self::Start),
            "maxRuns" => Some(Self::MaxRuns),
            "maxWorkers" => Some(Self::MaxWorkers),
            "profiles" => Some(Self::Profiles),
            "size" => Some(Self::Size),
            "timeout" => Some(Self::Timeout),
            "worktree" => Some(Self::Worktree),
            "merge" => Some(Self::Merge),
            "run" => Some(Self::Run),
            "workflow" => Some(Self::Workflow),
            "post" => Some(Self::Post),
            "resume" => Some(Self::Resume),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WorkflowFeatureFlags {
    bits: u8,
}

impl Default for WorkflowFeatureFlags {
    fn default() -> Self {
        Self::all_enabled()
    }
}

impl WorkflowFeatureFlags {
    const ALL_BITS: u8 = 0b0011_1111;

    pub const fn all_enabled() -> Self {
        Self {
            bits: Self::ALL_BITS,
        }
    }

    pub const fn allows(self, feature: WorkflowFeature) -> bool {
        (self.bits & feature.bit()) != 0
    }

    pub fn set(&mut self, feature: WorkflowFeature, on: bool) {
        if on {
            self.bits |= feature.bit();
        } else {
            self.bits &= !feature.bit();
        }
    }
}

impl Serialize for WorkflowFeatureFlags {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(WorkflowFeature::ALL.len()))?;
        for feature in WorkflowFeature::ALL {
            map.serialize_entry(feature.as_str(), &self.allows(feature))?;
        }
        map.end()
    }
}

#[derive(Deserialize)]
struct FeatureFlagsHelper {
    worktree: Option<bool>,
    merge: Option<bool>,
    run: Option<bool>,
    workflow: Option<bool>,
    post: Option<bool>,
    resume: Option<bool>,
}

impl<'de> Deserialize<'de> for WorkflowFeatureFlags {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let helper = FeatureFlagsHelper::deserialize(deserializer)?;
        let mut flags = Self::all_enabled();
        let pairs = [
            (WorkflowFeature::Worktree, helper.worktree),
            (WorkflowFeature::Merge, helper.merge),
            (WorkflowFeature::Run, helper.run),
            (WorkflowFeature::Workflow, helper.workflow),
            (WorkflowFeature::Post, helper.post),
            (WorkflowFeature::Resume, helper.resume),
        ];
        for (feature, val) in pairs {
            if let Some(on) = val {
                flags.set(feature, on);
            }
        }
        Ok(flags)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<WorkflowStarters>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_workers: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowEffective {
    pub start: WorkflowStarters,
    pub max_runs: u32,
    pub max_workers: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub size: String,
    pub timeout: u32,
    #[serde(flatten)]
    pub features: WorkflowFeatureFlags,
}

impl Default for WorkflowEffective {
    fn default() -> Self {
        Self {
            start: WorkflowStarters::Any,
            max_runs: 0,
            max_workers: 0,
            profiles: Vec::new(),
            size: String::new(),
            timeout: DEFAULT_WORKFLOW_TIMEOUT_SECS,
            features: WorkflowFeatureFlags::all_enabled(),
        }
    }
}

impl WorkflowEffective {
    pub const fn allows(&self, feature: WorkflowFeature) -> bool {
        self.features.allows(feature)
    }

    pub fn set_feature(&mut self, feature: WorkflowFeature, on: bool) {
        self.features.set(feature, on);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptFailure {
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub report: String,
    #[serde(default)]
    pub step: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub raw_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScriptEnd {
    #[serde(default)]
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<ScriptFailure>,
    #[serde(default)]
    pub served: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandlerEvent {
    pub row: i64,
    pub key: String,
    pub event: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ServiceMode {
    pub scope: String,
    #[serde(default)]
    pub row: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler: Option<HandlerEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkEnvelope {
    pub session_id: String,
    pub room_id: String,
    #[serde(default)]
    pub payload: Value,
}
