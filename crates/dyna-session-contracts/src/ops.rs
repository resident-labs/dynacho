//! Execution-time decision for a tool owner holding its prepared effect. This is a
//! trusted host service call, never a model tool or a session link action.
use nacho_contracts::tools::InvokeToolRes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SERVICE: &str = "service.dyna_ops";
pub const METHOD_GATE_PREPARED: &str = "gate_prepared";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpClass {
    Auto,
    #[default]
    Owner,
    Delegated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpCard {
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub details: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifyGateSpec {
    pub kind: String,
    #[serde(default)]
    pub class: OpClass,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<OpCard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct PreparedToolGate {
    pub room_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub arguments: Value,
    pub gate: ClassifyGateSpec,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGateOutcome {
    Allow,
    Halt(InvokeToolRes),
}
