use super::*;

#[tokio::test]
async fn probes_only_read_identity_and_two_header_prefixes_even_after_remount() {
    let (k, spy) = setup().await;
    let mut req = save("fix", "Use when stuck", "secret", false);
    req["companions"] = json!({"examples/log.txt":"X".repeat(64*1024)});
    req["action"] = json!("save");
    assert!(tool(&k, "root", req.clone()).await.ok);
    let initial = prompt(&k, "child").await;
    assert!(initial.contains("fix: Use when stuck"));
    assert!(!initial.contains("secret"));
    req["skill_md"] = json!(
        req["skill_md"]
            .as_str()
            .unwrap()
            .replace("secret", "edited body")
    );
    assert!(tool(&k, "root", req).await.ok);
    k.unload(dyna_skills::ID).await.unwrap();
    k.register_plugin(
        Arc::new(DynaSkillsNativePlugin::default()),
        Payload::empty(),
    )
    .await
    .unwrap();
    spy.take_trace();
    for _ in 0..2 {
        assert_eq!(prompt(&k, "child").await, initial);
        assert_eq!(
            spy.take_trace(),
            [
                "get_node \"child\"",
                "kv_list dyna_skills/global header/",
                "kv_list dyna_skills/room/a header/"
            ]
        );
    }
    let body = tool(&k, "child", json!({"action":"read","name":"fix"})).await;
    assert!(body.output.contains("edited body"));
    let output: Value = serde_json::from_str(&body.output).unwrap();
    assert_eq!(output["companions"], json!(["examples/log.txt"]));
    assert_eq!(
        spy.take_trace(),
        [
            "get_node \"child\"",
            "kv_get dyna_skills/room/a header/fix",
            "kv_get dyna_skills/room/a pack/all/fix"
        ]
    );
    let file = tool(
        &k,
        "child",
        json!({"action":"read","name":"fix","path":"examples/log.txt"}),
    )
    .await;
    let output: Value = serde_json::from_str(&file.output).unwrap();
    assert_eq!(output["text"], "X".repeat(64 * 1024));
}

#[tokio::test]
async fn interrupted_publication_and_removal_never_serve_an_unpublished_or_restricted_body() {
    let (k, spy) = setup().await;
    let read = json!({"action":"read","name":"fix"});
    let mut public = save("fix", "Public", "Public body", false);
    public["action"] = json!("save");
    let mut secret = save("fix", "Root only", "Secret body", true);
    secret["action"] = json!("save");
    let header_write = "kv_put dyna_skills/room/a header/fix";
    *spy.fail_once.lock().unwrap() = Some(header_write.into());
    assert!(!tool(&k, "root", public.clone()).await.ok);
    assert!(spy.take_trace().ends_with(&[
        "kv_put dyna_skills/room/a pack/all/fix".into(),
        header_write.into()
    ]));
    assert!(!tool(&k, "root", read.clone()).await.ok);
    assert!(tool(&k, "root", public).await.ok);
    *spy.fail_once.lock().unwrap() = Some(header_write.into());
    assert!(!tool(&k, "root", secret).await.ok);
    assert!(spy.take_trace().ends_with(&[
        "kv_put dyna_skills/room/a pack/root/fix".into(),
        header_write.into()
    ]));
    for sid in ["child", "root"] {
        let still_public = tool(&k, sid, read.clone()).await;
        assert!(still_public.ok);
        assert!(still_public.output.contains("Public body"));
        assert!(!still_public.output.contains("Secret body"));
    }
    *spy.fail_once.lock().unwrap() = Some("kv_delete dyna_skills/room/a pack/all/fix".into());
    assert!(
        !tool(&k, "root", json!({"action":"remove","name":"fix"}))
            .await
            .ok
    );
    assert!(!prompt(&k, "root").await.contains("fix:"));
    assert!(!tool(&k, "root", read).await.ok);
    assert!(
        tool(&k, "root", json!({"action":"remove","name":"fix"}))
            .await
            .ok
    );
    assert!(spy.take_trace().ends_with(&[
        "kv_delete dyna_skills/room/a header/fix".into(),
        "kv_delete dyna_skills/room/a pack/all/fix".into(),
        "kv_delete dyna_skills/room/a pack/root/fix".into(),
    ]));
}

#[tokio::test]
async fn header_list_failure_preserves_the_original_prompt() {
    let (k, spy) = setup().await;
    let input = json!({"session_id":"child", "base":"System", "sections":[{"id":"other", "priority":10, "content":"Existing"}], "opaque":"preserve"});
    for scope in ["global", "room/a"] {
        *spy.fail_once.lock().unwrap() = Some(format!("kv_list dyna_skills/{scope} header/"));
        let result: Value = k
            .emit(
                nacho_contracts::topics::AGENT_SYSTEM_PROMPT,
                Payload::json(&input).unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(result, input);
    }
    assert!(prompt(&k, "child").await.contains("pull-requests:"));
}
