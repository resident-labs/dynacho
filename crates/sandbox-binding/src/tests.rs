use std::future::ready;

use serde_json::{Value, json};

use super::{LookupError, RUNTIMES, bound_service};

#[tokio::test]
async fn local_or_unbound_sessions_do_not_read_registered_runtimes() {
    for runtime_id in [None, Some("local"), Some("")] {
        let service = bound_service(
            |svc, method, input| {
                assert_eq!((svc, method), (RUNTIMES, "get_thread_sandbox"));
                let binding = json!({ "session_id": "s", "runtime_id": runtime_id });
                assert_eq!(input, json!({ "session_id": "s" }));
                ready(Ok::<_, ()>(binding))
            },
            "s",
        )
        .await
        .unwrap();
        assert_eq!(service, None);
    }
}

#[tokio::test]
async fn uses_the_explicit_binding_not_the_default() {
    for (runtime_id, expected) in [("box", Some("service.box")), ("missing", None)] {
        let service = bound_service(
            |svc, method, input| {
                assert_eq!(svc, RUNTIMES);
                ready(Ok::<_, ()>(match method {
                    "get_thread_sandbox" => json!({ "session_id": "s", "runtime_id": runtime_id }),
                    "list" => {
                        assert_eq!(input, Value::Null);
                        json!({
                            "runtimes": [{"id": "box", "service": "service.box", "plugin_id": "test.box",
                                "label": "Box", "icon": "", "description": ""}],
                            "default_runtime_id": "box"
                        })
                    }
                    _ => panic!("unexpected runtime method {method}"),
                }))
            },
            "s",
        )
        .await
        .unwrap();
        assert_eq!(service.as_deref(), expected);
    }
}

#[tokio::test]
async fn separates_call_and_decode_errors_from_absent_bindings() {
    let failed = bound_service(|_, _, _| ready(Err("registry unavailable")), "s").await;
    assert!(matches!(
        failed,
        Err(LookupError::Call("registry unavailable"))
    ));
    let invalid = bound_service(|_, _, _| ready(Ok::<_, ()>(Value::Null)), "s").await;
    assert!(matches!(invalid, Err(LookupError::Decode(_))));
}
