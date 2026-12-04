use std::sync::Arc;

use serde_json::json;

use super::{FakeAcpLog, FakeHost, FakeVendor, seed_account, test_state};
use crate::api;
use crate::supervisor::{persisted_acp_session, save_acp_session};

#[tokio::test]
async fn resume_failure_preserves_the_handle_and_does_not_start_or_prompt_a_session() {
    for (code, message) in [
        (403, "Account restricted"),
        (-32002, "Resource not found"),
        (-32602, "Invalid params"),
    ] {
        let host = FakeHost::new();
        seed_account(&host, "a1", "fake-agy", true).await;
        save_acp_session(&host, "ses_resume", "a1", "saved_handle")
            .await
            .unwrap();
        let saved = persisted_acp_session(&host, "ses_resume").await.unwrap();
        let log = Arc::new(FakeAcpLog {
            resume_rpc_error: Some(json!({ "code": code, "message": message })),
            ..FakeAcpLog::default()
        });
        let state = test_state(
            "resume-error",
            vec![FakeVendor::arc("fake-agy", true)],
            Arc::clone(&log),
        );
        let error = api::dispatch(
            &state,
            &host,
            "run_external_turn",
            json!({
                "session_id": "ses_resume",
                "turn_id": 2,
                "prompt": "continue",
                "model_config": { "provider": "fake-agy", "model": "m", "account_id": "a1" },
            }),
        )
        .await
        .unwrap_err();

        assert_eq!(error.code, format!("acp_{code}"));
        assert_eq!(error.message, message);
        let resumes = log.params_for("session/resume");
        assert_eq!(resumes.len(), 1);
        assert_eq!(resumes[0]["sessionId"], "saved_handle");
        assert!(log.params_for("session/new").is_empty());
        assert!(log.params_for("session/prompt").is_empty());
        assert_eq!(
            persisted_acp_session(&host, "ses_resume").await.unwrap(),
            saved,
        );
    }
}
