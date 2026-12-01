use nacho_contracts::agent::{PreModelMessage, PreModelPayload};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Baseline {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StepAnswer {
    pub turn_id: u64,
    pub step: u32,
    pub update: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LinkEnvelope {
    pub session_id: String,
    pub payload: PreModelPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgePreModelRes {
    pub append: Vec<PreModelMessage>,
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
