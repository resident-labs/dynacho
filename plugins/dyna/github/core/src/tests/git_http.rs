use crate::git_http::{
    PushPolicyInput, ReceivePackError, check_push_refs, constant_time_eq,
    frame_receive_pack_refusal, parse_receive_pack_commands, ref_safe, sha256_hex, takes_name,
};

fn pkt(s: &str) -> Vec<u8> {
    let mut out = format!("{:04x}", s.len() + 4).into_bytes();
    out.extend_from_slice(s.as_bytes());
    out
}

#[test]
fn parses_normal_shallow_and_sideband_receive_pack_commands() {
    let zero = "0".repeat(40);
    let head = "a".repeat(40);
    let mut body = Vec::new();
    body.extend_from_slice(&pkt(&format!("shallow {head}\n")));
    body.extend_from_slice(&pkt(&format!(
        "{zero} {head} refs/heads/boxes-lead\0report-status side-band-64k\n"
    )));
    body.extend_from_slice(&pkt(&format!("{head} {zero} refs/heads/boxes-lead-old\n")));
    body.extend_from_slice(b"0000PACKdata");

    let parsed = parse_receive_pack_commands(&body).unwrap();
    assert_eq!(
        parsed.refs,
        vec!["refs/heads/boxes-lead", "refs/heads/boxes-lead-old"]
    );
    assert!(parsed.sideband);
    assert_eq!(&body[parsed.consumed..], b"PACKdata");
}

#[test]
fn rejects_malformed_or_truncated_receive_pack_headers() {
    assert_eq!(
        parse_receive_pack_commands(b"001"),
        Err(ReceivePackError::Truncated)
    );
    assert_eq!(
        parse_receive_pack_commands(b"zzzz"),
        Err(ReceivePackError::BadHeader)
    );
    assert_eq!(
        parse_receive_pack_commands(b"0003"),
        Err(ReceivePackError::BadHeader)
    );
    let bad_cmd = [pkt("not-an-oid 123 refs/heads/x"), b"0000".to_vec()].concat();
    assert_eq!(
        parse_receive_pack_commands(&bad_cmd),
        Err(ReceivePackError::BadCommand)
    );
}

#[test]
fn frames_refusal_for_plain_and_sideband_clients() {
    let refs = vec!["refs/heads/main".to_owned()];
    let plain = frame_receive_pack_refusal(&refs, "protected", false);
    let plain_text = String::from_utf8(plain).unwrap();
    assert!(plain_text.contains("unpack ok\n"));
    assert!(plain_text.contains("ng refs/heads/main protected\n"));
    assert!(plain_text.ends_with("0000"));

    let sb = frame_receive_pack_refusal(&refs, "protected", true);
    assert_eq!(sb[4], 0x01);
    assert!(sb.ends_with(b"0000"));
}

#[test]
fn branch_policy_enforces_ownership_and_protects_default_branches() {
    let policy = PushPolicyInput {
        session_id: "ses_1",
        session_name: "boxes",
        other_sessions: &[("ses_2", "boxes-lead")],
        owned_pr_branches: &["pr-branch"],
        default_branch: Some("trunk"),
    };
    assert!(check_push_refs(&["refs/heads/boxes".to_owned()], &policy).is_ok());
    assert!(check_push_refs(&["refs/heads/boxes-fix".to_owned()], &policy).is_ok());
    assert!(check_push_refs(&["refs/heads/pr-branch".to_owned()], &policy).is_ok());
    assert!(check_push_refs(&["refs/heads/main".to_owned()], &policy).is_err());
    assert!(check_push_refs(&["refs/heads/master".to_owned()], &policy).is_err());
    assert!(check_push_refs(&["refs/heads/HEAD".to_owned()], &policy).is_err());
    assert!(check_push_refs(&["refs/heads/trunk".to_owned()], &policy).is_err());
    assert!(check_push_refs(&["refs/tags/v1".to_owned()], &policy).is_err());
    let stolen = check_push_refs(&["refs/heads/boxes-lead".to_owned()], &policy).unwrap_err();
    assert!(stolen.contains("boxes-lead"));
}

#[test]
fn helpers_validate_ref_names_and_hashing() {
    assert!(ref_safe("topic-1.2_a"));
    assert!(!ref_safe("a..b"));
    assert!(!ref_safe("a.lock"));
    assert!(takes_name("root-fix", "root"));
    assert!(!takes_name("root-a..b", "root"));
    let digest = sha256_hex(b"hello");
    assert_eq!(digest.len(), 64);
    assert!(constant_time_eq(digest.as_bytes(), digest.as_bytes()));
    assert!(!constant_time_eq(digest.as_bytes(), b"other"));
}
