use super::*;
use nacho_contracts::compute::ComputePin;
use serde_json::json;

fn manifest(provides: &[&str]) -> Manifest {
    Manifest {
        id: "native-plugin".into(),
        version: "test".into(),
        provides: provides.iter().map(|s| s.to_string()).collect(),
        requires: vec![],
    }
}

const SERVICE: &str = "service.compute.test";

#[test]
fn manifest_requires_one_identifiable_compute_service() {
    for bad in [
        &[][..],
        &["service.runtime.test"],
        &["service.compute."],
        &[SERVICE, "service.compute.other"],
    ] {
        assert!(NativeRoute::from_manifest(manifest(bad)).is_none());
    }
    assert!(
        NativeRoute::from_manifest(manifest(&["service.runtime.test", SERVICE]))
            .unwrap()
            .matches("test", SERVICE)
    );
}

fn provider() -> ComputeProvider {
    serde_json::from_value(json!({"id":"test","service":SERVICE,"plugin_id":"native-plugin","label":"test","description":"test","priority":0,"capabilities":[],"tier":"container","admission":"open"})).unwrap()
}

#[test]
fn offers_only_unambiguous_cold_routes_and_pin_takes_precedence() {
    let route = NativeRoute::from_manifest(manifest(&[SERVICE])).unwrap();
    let mut pool = ListComputeProvidersRes {
        providers: vec![provider()],
        ..Default::default()
    };
    let mut binding = SessionComputeRes {
        session_id: "session".into(),
        ..Default::default()
    };
    assert!(route.supported_route(&binding, &pool));
    pool.providers.push(ComputeProvider {
        id: "other".into(),
        tier: ComputeTier::Isolate,
        ..provider()
    });
    assert!(!route.supported_route(&binding, &pool));
    binding.override_provider_id = Some("test".into());
    assert!(route.supported_route(&binding, &pool));
    pool.policy.tiers =
        serde_json::from_value(json!([{"provider_id":"test","enabled":false}])).unwrap();
    assert!(!route.supported_route(&binding, &pool));
    binding.override_provider_id = Some("other".into());
    binding.pin = Some(ComputePin {
        session_id: "session".into(),
        provider_id: "test".into(),
        service: SERVICE.into(),
        tier: ComputeTier::Isolate,
        generation: None,
    });
    pool.providers[0].admission = ProviderAdmission::Draining;
    assert!(route.supported_route(&binding, &pool));
    pool.providers[0].admission = ProviderAdmission::Unavailable;
    assert!(!route.supported_route(&binding, &pool));
    pool.providers[0] = ComputeProvider {
        tier: ComputeTier::Isolate,
        ..provider()
    };
    assert!(!route.supported_route(&binding, &pool));
    pool.providers[0] = ComputeProvider {
        service: "service.compute.other".into(),
        ..provider()
    };
    assert!(!route.supported_route(&binding, &pool));
    pool.providers[0] = ComputeProvider {
        plugin_id: "other".into(),
        ..provider()
    };
    assert!(!route.supported_route(&binding, &pool));
}

#[test]
fn rejects_mismatched_or_unusable_admitted_identity() {
    let route = NativeRoute::from_manifest(manifest(&[SERVICE])).unwrap();
    for (field, value) in [
        ("session_id", "other"),
        ("tier", "isolate"),
        ("provider_id", "alias"),
        ("service", "other"),
        ("generation", " bad"),
        ("workspace_id", "non\nascii"),
    ] {
        let mut good = json!({"session_id":"sid","provider_id":"test","service":SERVICE,"generation":"gen","workspace_id":"ws","tier":"container"});
        good[field] = json!(value);
        assert!(
            admitted(&route, serde_json::from_value(good).unwrap(), "sid").is_none(),
            "{field}"
        );
    }
}
