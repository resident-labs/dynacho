use dyna_machines_contracts::{ExecStatus, ExpectedPeer, SshProfile};
use dyna_room::types::Principal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetRoomEligibilityReq {
    pub room_id: String,
    pub enrollment_id: String,
    pub eligible: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SetRoomEligibilityRes {
    pub ok: bool,
    pub room_id: String,
    pub enrollment_id: String,
    pub eligible: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ListRoomEligibilityReq {
    pub room_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ListRoomEligibilityRes {
    pub enrollment_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ApprovedExecArgs {
    pub enrollment_id: String,
    pub slug: String,
    pub expected_peer: ExpectedPeer,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SafeReceipt {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub truncated: bool,
    pub status: ExecStatus,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ExecuteApprovedReq {
    pub op_id: String,
    pub kind: String,
    pub room_id: String,
    pub actor: Principal,
    pub args: Value,
    pub requested_by: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OpSubmitRes {
    pub operation: OperationView,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OperationView {
    pub id: String,
    pub state: String,
    #[serde(default)]
    pub result: Option<OpResultView>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OpResultView {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub cause: String,
    #[serde(default)]
    pub output: Value,
}

pub(crate) fn expected_peer_from_profile(profile: &SshProfile) -> ExpectedPeer {
    ExpectedPeer {
        destination: profile.destination.clone(),
        port: profile.port,
        user: profile.user.clone(),
        host_key: profile.host_key.clone(),
    }
}

pub(crate) fn peer_matches_profile(expected: &ExpectedPeer, profile: &SshProfile) -> bool {
    expected.destination == profile.destination
        && expected.port == profile.port
        && expected.user == profile.user
        && expected.host_key == profile.host_key
}
