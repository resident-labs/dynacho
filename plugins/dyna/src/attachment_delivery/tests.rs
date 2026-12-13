use super::*;

fn item(id: &str, size_bytes: u64) -> AttachmentRef {
    AttachmentRef {
        id: id.into(),
        name: "file".into(),
        mime_type: "text/plain".into(),
        size_bytes,
    }
}

fn claims(state: &mut DeliveryFiles, seq: u64, files: &[AttachmentRef]) {
    state.retain_claims(std::iter::once((seq, files)));
}

fn ids(state: &DeliveryFiles) -> Vec<&str> {
    state.files.iter().map(|f| f.id.as_str()).collect()
}

#[test]
fn budgets_protect_pending_and_choose_newest_complete_fitting_posts() {
    const MIB: u64 = 1024 * 1024;
    let mut state = DeliveryFiles::default();
    claims(&mut state, 1, &[item("pinned", 6 * MIB)]);
    state.files[0].pending = true;
    claims(
        &mut state,
        2,
        &[item("older", 5 * MIB), item("sibling", 5 * MIB)],
    );
    claims(&mut state, 4, &[item("newest", 7 * MIB)]);
    claims(&mut state, 3, &[item("deferred", 3 * MIB)]);
    assert_eq!(ids(&state), ["pinned", "newest", "deferred"]);
    claims(
        &mut state,
        5,
        &[item("small", 1), item("oversize", 10 * MIB + 1)],
    );
    claims(
        &mut state,
        6,
        &[item("excess", 10 * MIB), item("other", 7 * MIB)],
    );
    assert_eq!(ids(&state), ["pinned", "newest", "deferred"]);
    claims(
        &mut state,
        7,
        &[item("exact", 10 * MIB), item("exact", 10 * MIB)],
    );
    assert_eq!(ids(&state), ["pinned", "exact"]);
}

#[test]
fn count_limit_counts_distinct_ids_and_rejects_entire_overflowing_posts() {
    let mut state = DeliveryFiles::default();
    let mut many: Vec<_> = (0..20).map(|i| item(&format!("id{i}"), 0)).collect();
    many.push(many[0].clone());
    claims(&mut state, 10, &many);
    assert_eq!(state.files.len(), 20);
    many.push(item("extra", 0));
    claims(&mut state, 11, &many);
    assert_eq!(state.files.len(), 20);
    assert!(state.files.iter().all(|f| f.seq == 10));
    claims(&mut state, 12, &[item("latest", 0)]);
    assert_eq!(ids(&state), ["latest"]);
}

#[test]
fn consumed_deliveries_do_not_accumulate_replay_history() {
    let mut state = DeliveryFiles::default();
    for seq in 0..1000 {
        claims(&mut state, seq, &[item("reposted", 1)]);
        assert_eq!(state.claimed.len(), 1);
        state.finish_turn(&[]);
        assert!(state.claimed.is_empty());
        assert_eq!(state.files.len(), 1);
    }
    assert_eq!(state.files[0].seq, 999);
    assert!(serde_json::to_vec(&state).unwrap().len() < 200);
}
