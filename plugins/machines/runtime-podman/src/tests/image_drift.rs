use super::{FakeHost, SAME_IMAGE, call, turn_input};

fn starts_with(host: &FakeHost, word: &str) -> Vec<Vec<String>> {
    host.exec_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.argv.first().map(String::as_str) == Some(word))
        .map(|e| e.argv.clone())
        .collect()
}

fn running_box_on(image: &str) -> FakeHost {
    let host = FakeHost::default();
    *host.container_running.lock().unwrap() = true;
    *host.container_image.lock().unwrap() = Some(image.to_owned());
    host
}

#[test]
fn a_box_on_another_image_is_recreated_and_its_volume_is_kept() {
    let host = running_box_on("sha256:old");
    call(&host, "run_turn", turn_input("s-drift", None)).expect("turn");
    let podman = starts_with(&host, "podman");
    let stop = podman
        .iter()
        .position(|argv| argv.get(1).map(String::as_str) == Some("stop"));
    let rm = podman
        .iter()
        .position(|argv| argv.get(1).map(String::as_str) == Some("rm"));
    let run = starts_with(&host, "sh").len();
    assert!(stop.is_some_and(|at| rm.is_some_and(|rm_at| at < rm_at)));
    let rm = &podman[rm.unwrap()];
    assert!(
        rm.iter().all(|arg| arg != "-v"),
        "rm must keep the volume: {rm:?}"
    );
    assert_eq!(run, 1);
    let logs = host.logs.lock().unwrap();
    assert!(
        logs.iter()
            .any(|line| line.contains("recreated box nacho-box-s-drift")
                && line.contains("was sha256:old")),
        "{logs:?}"
    );
}

#[test]
fn a_box_on_the_configured_image_is_reused() {
    let host = running_box_on(SAME_IMAGE);
    call(&host, "run_turn", turn_input("s-same", None)).expect("turn");
    assert!(starts_with(&host, "podman").iter().all(|argv| {
        !matches!(
            argv.get(1).map(String::as_str),
            Some("stop" | "rm" | "start")
        )
    }));
    assert!(starts_with(&host, "sh").is_empty());
    assert!(
        host.logs
            .lock()
            .unwrap()
            .iter()
            .all(|line| !line.contains("recreated"))
    );
}

#[test]
fn a_stopped_box_on_another_image_is_recreated_without_a_stop() {
    let host = stopped_box_on("sha256:old");
    call(&host, "run_turn", turn_input("s-stopped", None)).expect("turn");
    let podman = starts_with(&host, "podman");
    assert!(
        podman
            .iter()
            .all(|argv| argv.get(1).map(String::as_str) != Some("stop"))
    );
    assert!(
        podman
            .iter()
            .any(|argv| argv.get(1).map(String::as_str) == Some("rm"))
    );
    assert_eq!(starts_with(&host, "sh").len(), 1);
    let logs = host.logs.lock().unwrap();
    assert!(
        logs.iter().any(|line| line.contains("was sha256:old")),
        "{logs:?}"
    );
}

#[test]
fn a_stopped_box_on_the_configured_image_is_started_not_recreated() {
    let host = stopped_box_on(SAME_IMAGE);
    call(&host, "run_turn", turn_input("s-wake", None)).expect("turn");
    let podman = starts_with(&host, "podman");
    assert!(
        podman
            .iter()
            .any(|argv| argv.get(1).map(String::as_str) == Some("start"))
    );
    assert!(
        podman
            .iter()
            .all(|argv| argv.get(1).map(String::as_str) != Some("rm"))
    );
    assert!(starts_with(&host, "sh").is_empty());
}

fn stopped_box_on(image: &str) -> FakeHost {
    let host = FakeHost::default();
    *host.container_stopped.lock().unwrap() = true;
    *host.container_image.lock().unwrap() = Some(image.to_owned());
    host
}

#[test]
fn a_missing_configured_image_fails_the_turn_and_keeps_the_box() {
    let host = running_box_on("sha256:old");
    *host.image_missing.lock().unwrap() = true;
    let error =
        call(&host, "run_turn", turn_input("s-missing", None)).expect_err("the turn must fail");
    assert_eq!(error.code, "box_image_missing");
    assert!(error.message.contains("box image") && error.message.contains("no such image"));
    assert!(starts_with(&host, "podman").iter().all(|argv| {
        !matches!(
            argv.get(1).map(String::as_str),
            Some("stop" | "rm" | "start")
        )
    }));
    assert!(starts_with(&host, "sh").is_empty());
    let events = host.appended_events.lock().unwrap();
    assert!(
        events.iter().any(|event| event["kind"] == "error"
            && event["payload"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("box image"))),
        "{events:?}"
    );
}
