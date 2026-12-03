use super::*;

#[tokio::test]
async fn room_shadows_global_before_audience_and_companion_selection() {
    let (k, _) = setup().await;
    let mut global = save("fix", "Global procedure", "GLOBAL", false);
    global["companions"] = json!({"sample.txt":"GLOBAL COMPANION"});
    let _: Value = call_json(&k, SERVICE, "owner_save_global", global)
        .await
        .unwrap();
    let mut room = save("fix", "Room procedure", "ROOM", true);
    room["action"] = json!("save");
    assert!(tool(&k, "root", room.clone()).await.ok);
    let read = json!({"action":"read","name":"fix"});
    assert!(tool(&k, "root", read.clone()).await.output.contains("ROOM"));
    assert!(!tool(&k, "child", read.clone()).await.ok);
    let listed = tool(&k, "child", json!({"action":"list"})).await;
    let rows: Vec<Value> = serde_json::from_str(&listed.output).unwrap();
    assert!(!rows.iter().any(|h| h["name"] == "fix"));
    assert!(!prompt(&k, "child").await.contains("fix:"));
    assert!(prompt(&k, "root").await.contains("fix: Room procedure"));
    assert!(
        tool(&k, "visitor", read.clone())
            .await
            .output
            .contains("GLOBAL")
    );
    assert!(
        !tool(
            &k,
            "root",
            json!({"action":"read","name":"fix","path":"sample.txt"})
        )
        .await
        .ok
    );
    assert!(!tool(&k, "child", room).await.ok);
    let remove = json!({"action":"remove","name":"fix"});
    assert!(!tool(&k, "child", remove.clone()).await.ok);
    assert!(tool(&k, "root", remove).await.ok);
    assert!(
        tool(&k, "child", read.clone())
            .await
            .output
            .contains("GLOBAL")
    );
    let _: Value = call_json(&k, SERVICE, "owner_remove_global", json!({"name":"fix"}))
        .await
        .unwrap();
    assert!(!tool(&k, "child", read).await.ok);
}

#[tokio::test]
async fn forged_tool_fields_and_actions_cannot_select_another_scope() {
    let (k, _) = setup().await;
    let _: Value = call_json(
        &k,
        SERVICE,
        "owner_save_global",
        save("fix", "Public", "Original", false),
    )
    .await
    .unwrap();
    let mut write = save("fix", "Changed", "Leaked", false);
    write["action"] = json!("save");
    let delete = json!({"action":"remove","name":"fix"});
    for (key, value) in [
        ("scope", json!("global")),
        ("global", json!(true)),
        ("actor", json!("owner")),
        ("room", json!("b")),
        ("method", json!("owner_save_global")),
        ("session_id", json!("root")),
        ("root", json!(true)),
    ] {
        for mut args in [write.clone(), delete.clone()] {
            args[key] = value.clone();
            assert!(!tool(&k, "root", args).await.ok, "{key}");
        }
    }
    for method in ["owner_save_global", "owner_remove_global"] {
        assert!(
            !tool(&k, "root", json!({"action":method,"name":"fix"}))
                .await
                .ok
        );
    }
    assert!(tool(&k, "root", write).await.ok);
    assert!(
        tool(&k, "visitor", json!({"action":"read","name":"fix"}))
            .await
            .output
            .contains("Original")
    );
    assert!(tool(&k, "root", delete).await.ok);
    assert!(
        tool(&k, "root", json!({"action":"read","name":"fix"}))
            .await
            .output
            .contains("Original")
    );
}

#[tokio::test]
async fn missing_inactive_or_wrong_identity_never_gets_a_catalog() {
    let (k, _) = setup().await;
    for sid in ["", "unknown", "closed", "mismatch"] {
        assert!(prompt(&k, sid).await.is_empty());
        for action in [
            json!({"action":"list"}),
            json!({"action":"read","name":"pull-requests"}),
            json!({"action":"remove","name":"fix"}),
        ] {
            assert!(!tool(&k, sid, action).await.ok);
        }
    }
    let mut private = save("room-only", "Use in A", "for A", false);
    private["action"] = json!("save");
    assert!(tool(&k, "root", private).await.ok);
    assert!(
        !tool(&k, "visitor", json!({"action":"read","name":"room-only"}))
            .await
            .ok
    );
    assert!(!prompt(&k, "visitor").await.contains("room-only"));
}

#[tokio::test]
async fn builtins_are_reserved_and_scope_capacity_allows_replacements() {
    let (k, _) = setup().await;
    for name in ["pull-requests", "session-briefing", "stuck-session"] {
        assert!(
            tool(&k, "child", json!({"action":"read","name":name}))
                .await
                .ok
        );
        let req = save(name, "Override", "Body", false);
        assert!(
            call_json::<Value>(&k, SERVICE, "owner_save_global", req)
                .await
                .is_err()
        );
        assert!(
            !tool(&k, "root", json!({"action":"remove","name":name}))
                .await
                .ok
        );
    }
    for i in 0..32 {
        let _: Value = call_json(
            &k,
            SERVICE,
            "owner_save_global",
            save(&format!("skill-{i}"), "Guide", "Body", false),
        )
        .await
        .unwrap();
    }
    assert!(
        call_json::<Value>(
            &k,
            SERVICE,
            "owner_save_global",
            save("overflow", "Guide", "Body", false)
        )
        .await
        .is_err()
    );
    let _: Value = call_json(
        &k,
        SERVICE,
        "owner_save_global",
        save("skill-0", "Replacement", "Edited", false),
    )
    .await
    .unwrap();
}
