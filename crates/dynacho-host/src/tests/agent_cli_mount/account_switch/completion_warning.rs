use std::time::{SystemTime, UNIX_EPOCH};

use super::*;

#[tokio::test]
async fn agy_completion_warning_records_quota_without_an_alternate() {
    let mut room = SwitchRoom::boot(AGY, false).await;
    let before = unix_secs();
    room.dm("Please run the request marked Quota-Warning-74.")
        .await;
    let failed = room.settled().await;
    assert_failure(
        &failed,
        "individual quota was reached and will reset in 131h52m30s",
    );
    assert_ne!(failed["continuation_committed"], true, "{failed}");

    let account = room.account(A).await;
    let after = unix_secs();
    assert_eq!(account.state, "spent", "{account:?}");
    assert_eq!(account.reason.as_deref(), Some("quota_spent"));
    let reset_after = 131 * 3600 + 52 * 60 + 30;
    assert!(
        (before + reset_after..=after + reset_after).contains(&account.deadline.unwrap()),
        "{account:?}"
    );
    assert_eq!(room.switches.count(), 0);
    assert_eq!(prompts(&room.wire()).len(), 1);
    room.finish().await;
}

fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
