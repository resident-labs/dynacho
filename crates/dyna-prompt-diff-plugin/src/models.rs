use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Baseline {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PreModelPayload {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default)]
    pub append: Vec<Value>,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

impl PreModelPayload {
    pub(crate) fn is_before_step(&self) -> bool {
        matches!(self.phase.as_deref(), None | Some("before_step"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusRes {
    pub tracked: bool,
    pub baseline_bytes: usize,
}
