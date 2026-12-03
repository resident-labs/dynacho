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
            "kv_get dyna_skills/room/a pack/fix"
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
        "kv_put dyna_skills/room/a pack/fix".into(),
        header_write.into()
    ]));
    assert!(!tool(&k, "root", read.clone()).await.ok);
    assert!(tool(&k, "root", public).await.ok);
    *spy.fail_once.lock().unwrap() = Some(header_write.into());
    assert!(!tool(&k, "root", secret).await.ok);
    let denied = tool(&k, "child", read.clone()).await;
    assert!(!denied.ok);
    assert!(!denied.output.contains("Secret body"));
    assert!(
        tool(&k, "root", read.clone())
            .await
            .output
            .contains("Secret body")
    );
    *spy.fail_once.lock().unwrap() = Some("kv_delete dyna_skills/room/a pack/fix".into());
    assert!(
        !tool(&k, "root", json!({"action":"remove","name":"fix"}))
            .await
            .ok
    );
    assert!(!prompt(&k, "root").await.contains("fix:"));
    assert!(!tool(&k, "root", read).await.ok);
}
