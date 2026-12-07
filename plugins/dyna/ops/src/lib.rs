#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod api;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod authority;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod boxed_request;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod decide;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod domain;
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
mod guest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod host;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod integrations;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod manifest;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod models;
#[cfg(feature = "native")]
mod native;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod pre_invoke;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod question_climb;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod store;
#[cfg(test)]
mod tests;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod tools;
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
mod ui;

#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use manifest::{
    ID, SERVICE, TOPIC_OP_DECIDED, TOPIC_OP_RAN, TOPIC_OPS_CLASSIFY, TOPIC_QUESTION_ANSWERED,
    TOPIC_QUESTION_WITHDRAWN, TOPIC_SESSION_CLOSED, TOPIC_TICK,
};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
pub use models::{
    ApprovalMode, CLIENT_ID_LIMIT, ChainEntry, ClassifyDecision, ClassifyGateSpec, ClassifyPayload,
    ClassifyRefuse, DEFAULT_EXPIRES_IN_MS, Decision, ExecuteApprovedReq, GrantEntry, OpCard,
    OpClass, OpDecideReq, OpDecideRes, OpExpireReq, OpExpireRes, OpGetReq, OpGetRes, OpListReq,
    OpListRes, OpResult, OpState, OpSubmitReq, OpSubmitRes, OpWithdrawReq, OpWithdrawRes,
    Operation, QUESTION_ANSWERED_LIST_LIMIT, QUESTION_TEXT_LIMIT, QuestionAnswerReq,
    QuestionAnswerRes, QuestionAskReq, QuestionAskRes, QuestionListReq, QuestionListRes,
    QuestionRecord, QuestionState,
};
#[cfg(any(target_arch = "wasm32", feature = "native", test))]
#[cfg(feature = "native")]
pub use native::DynaOpsNativePlugin;
