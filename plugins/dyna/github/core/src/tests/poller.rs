use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::client::GitHubClient;
use crate::poller::{PollStore, Poller};
use crate::tests::fake_github::{FAKE_TOKEN, FakeGitHub, FakePull, InterceptTransport};
use crate::tests::memory_store::MemoryPollStore;
use crate::time::HOUR_MS;

#[tokio::test]
async fn test_poll_discards_old_registration_and_resets_its_memory() {
    let store = MemoryPollStore::new();
    let server = FakeGitHub::new();
    let repo = "owner/work";
    store.add_room_repo("r", "owner/default", false);
    store.add_room_repo("r", repo, false);
    server.add(FakePull {
        repo: repo.to_string(),
        number: 1,
        ..FakePull::default()
    });
    let ran = Arc::new(AtomicBool::new(false));
    let ran_hook = Arc::clone(&ran);
    let store_hook = store.clone();
    let hook_enabled = Arc::new(AtomicBool::new(false));
    let enabled_hook = Arc::clone(&hook_enabled);
    let transport = InterceptTransport {
        inner: Arc::clone(&server),
        hook: Arc::new(move |req, _| {
            if enabled_hook.load(Ordering::SeqCst)
                && !ran_hook.load(Ordering::SeqCst)
                && req.path == "/repos/owner/work/git/ref/heads/main"
            {
                ran_hook.store(true, Ordering::SeqCst);
                store_hook.remove_room_repo("r", repo);
                store_hook.add_room_repo("r", repo, false);
                assert!(store_hook.pr_poll_status(repo).is_empty());
            }
            None
        }),
    };
    let poller = Poller::new(store.clone(), GitHubClient::new(FAKE_TOKEN, transport));
    poller.pass().await.unwrap();
    let original = store.head_for(repo);
    assert!(store.set_pr_poll_status(repo, &original.registration, "old failure"));
    server.set_poll_interval(15 * 60);
    server.set_main(repo, "old-poll-new-head");
    server.edit(repo, 1, |pr| pr.title = "old poll edit".to_string());
    hook_enabled.store(true, Ordering::SeqCst);
    poller.pass().await.unwrap();
    assert!(ran.load(Ordering::SeqCst));
    assert!(store.head_for(repo).head.is_empty());
    assert!(store.feeds_for(repo).is_empty());
    poller
        .github()
        .note_rest_quota(100, 1, server.now_ms() + HOUR_MS);
    server.set_main(repo, "new-registration-head");
    poller.pass().await.unwrap();
    assert_eq!(store.head_for(repo).head, "new-registration-head");
}
