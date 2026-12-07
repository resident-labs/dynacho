use std::time::Duration;

use dyna_accounts_contracts::{
    self as api, AccountState, AcquireAccountRes, AuthKind, BalanceState, ProviderCapability,
    QuotaReading, QuotaWindow, RoutingSnapshotRes, StartAvailability,
};
use serde_json::{Value, json};

use super::support::{TestHost, sample_provider};
use crate::DynaAccountsPlugin;
use crate::quota::now_unix_secs;
use crate::store::StoredLimit;

#[derive(Clone, Copy)]
enum Account {
    Ready,
    Dated(i64),
    Undated,
    Cooldown,
    Paused,
    SignedOut,
    Missing,
    AgedSpend,
    AgedEmpty,
}

#[derive(Clone, Copy)]
struct Route {
    handoff: bool,
    continuing: bool,
    previous: Option<&'static str>,
    requested: Option<&'static str>,
    soft: Option<&'static str>,
    affinity: Option<&'static str>,
    exclude: Option<&'static str>,
}

impl Route {
    fn request(self) -> Value {
        json!({ "provider_id": "cli", "model": "model", "session_id": "s", "continuing": self.continuing,
            "previous_account_id": self.previous, "requested_account_id": self.requested })
    }
}

#[derive(Debug, PartialEq)]
enum Admission<'a> {
    Use(&'a str),
    Switch(&'a str),
    Cool,
    Denied(&'a str),
}

struct Row(
    &'static str,
    Route,
    [Account; 2],
    Admission<'static>,
    Option<i64>,
);

async fn prepare_account(
    host: &TestHost,
    plugin: &DynaAccountsPlugin,
    id: &str,
    account: Account,
    now: i64,
) {
    let state = match account {
        Account::Paused => AccountState::Quarantined,
        Account::SignedOut => AccountState::SignInExpired,
        Account::Missing => return,
        _ => AccountState::Active,
    };
    host.upsert_account(id, "cli", id, state).await;
    match account {
        Account::Dated(after) => plugin
            .quota()
            .record_refusal(id, Some("model"), Some(now + after), now)
            .await
            .unwrap(),
        Account::Cooldown => plugin
            .quota()
            .record_cooldown(id, None, Duration::from_secs(120), now * 1000)
            .unwrap(),
        Account::Undated | Account::AgedSpend | Account::AgedEmpty => {
            let aged = matches!(account, Account::AgedSpend | Account::AgedEmpty);
            let reading = QuotaReading {
                observed_at: now - if aged { 1200 } else { 0 },
                windows: vec![QuotaWindow {
                    model: None,
                    window_secs: 604800,
                    used_percent: 100.0,
                    reset_at: aged.then_some(now + 900),
                }],
                balance: if matches!(account, Account::AgedEmpty) {
                    BalanceState::Empty
                } else {
                    BalanceState::Subscription
                },
            };
            plugin.quota().publish_reading(id, reading).unwrap();
            if aged {
                plugin
                    .store()
                    .set_limit(
                        id,
                        StoredLimit {
                            until: now + 60,
                            observed_at: now,
                            model: None,
                        },
                    )
                    .await
                    .unwrap();
            }
        }
        _ => {}
    }
}

#[derive(Debug, PartialEq)]
struct State {
    affinity: Option<String>,
    pin: Option<String>,
    limits: [Option<StoredLimit>; 2],
    readings: [Option<QuotaReading>; 2],
    cooldowns: std::collections::HashMap<(String, Option<String>), i64>,
    switches: Vec<Value>,
}

fn state(host: &TestHost, plugin: &DynaAccountsPlugin, now: i64) -> State {
    State {
        affinity: plugin.store().get_session_affinity("s", "cli").unwrap(),
        pin: plugin.quota().get_soft_pin("s", "cli").unwrap(),
        limits: ["a", "b"].map(|id| plugin.store().get_limit(id).unwrap()),
        readings: ["a", "b"].map(|id| plugin.quota().get_reading(id, now).unwrap()),
        cooldowns: plugin.quota().state.read().unwrap().cooldowns.clone(),
        switches: host.events.events_on(api::TOPIC_ACCOUNT_SWITCH),
    }
}

async fn setup(
    host: &TestHost,
    plugin: &DynaAccountsPlugin,
    route: Route,
    accounts: [Account; 2],
    now: i64,
) {
    let mut provider = sample_provider("cli", "CLI", "service.test_cli", AuthKind::SignIn);
    if route.handoff {
        provider.capabilities.push(ProviderCapability::QuotaHandoff);
    }
    host.register_provider("test.cli", provider).await;
    for (account, id) in accounts.into_iter().zip(["a", "b"]) {
        prepare_account(host, plugin, id, account, now).await;
    }
    if let Some(pin) = route.soft {
        plugin.quota().set_soft_pin("s", "cli", pin).unwrap();
    }
    if let Some(id) = route.affinity {
        plugin
            .store()
            .set_session_affinity("s", "cli", id, now)
            .await
            .unwrap();
    }
}

async fn check_admission(host: &TestHost, route: Route, expected: &Admission<'_>, name: &str) {
    if !route.handoff
        && let Some(pin) = route.requested
    {
        let snapshot: RoutingSnapshotRes = host
            .call(api::ROUTING_SNAPSHOT, route.request())
            .await
            .parse_json()
            .unwrap();
        let accepted = snapshot
            .accounts
            .iter()
            .any(|account| account.account_id == pin && account.rank.is_some());
        let result = if accepted {
            Admission::Use(pin)
        } else {
            Admission::Denied("account_pin_unavailable")
        };
        assert_eq!(&result, expected, "{name}: pin gate");
        return;
    }
    let mut req = route.request();
    req["tried"] = json!(route.exclude.into_iter().collect::<Vec<_>>());
    let actual: AcquireAccountRes = host
        .call(api::ACQUIRE_ACCOUNT, req)
        .await
        .parse_json()
        .unwrap();
    assert_eq!(&admission(&actual), expected, "{name}: actual admission");
}

fn admission(actual: &AcquireAccountRes) -> Admission<'_> {
    match actual {
        AcquireAccountRes::Use { account_id } => Admission::Use(account_id),
        AcquireAccountRes::Switch { from_account_id } => Admission::Switch(from_account_id),
        AcquireAccountRes::Cooldown { retry_after_ms } if *retry_after_ms > 0 => Admission::Cool,
        AcquireAccountRes::Unavailable { code, .. } => Admission::Denied(code),
        other => panic!("unexpected {other:?}"),
    }
}

async fn run_row(row: Row) {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let now = now_unix_secs();
    setup(&host, &plugin, row.1, row.2, now).await;
    let Row(name, route, _, expected, after) = row;
    let mut req = route.request();
    req["excluded_account_id"] = json!(route.exclude);
    let before = state(&host, &plugin, now);
    let should_start = matches!(expected, Admission::Use(_) | Admission::Switch(_));
    let answer = if should_start {
        StartAvailability::Usable
    } else {
        StartAvailability::Wait {
        provider_name: "CLI".into(),
            retry_at_ms: after.map(|s| (now + s) * 1000),
        }
    };
    for _ in 0..2 {
        let probe: StartAvailability = host
            .call(api::START_AVAILABILITY, req.clone())
            .await
            .parse_json()
            .unwrap();
        assert_eq!(probe, answer, "{name}: probe");
        assert_eq!(
            before,
            state(&host, &plugin, now),
            "{name}: probe mutated routing state"
        );
    }
    check_admission(&host, route, &expected, name).await;
    let mut expected_state = before;
    if !route.handoff
        && let Admission::Switch(from) = expected
    {
        expected_state
            .switches
            .push(json!({"provider_id":"cli", "session_id":"s", "from_account_id":from}));
        if route.soft == Some(from) {
            expected_state.pin = None;
        }
    }
    assert_eq!(
        state(&host, &plugin, now),
        expected_state,
        "{name}: acquire effects"
    );
}

const POOL: Route = Route {
    handoff: true,
    ..LEGACY
};
const LEGACY: Route = Route {
    handoff: false,
    continuing: false,
    previous: None,
    requested: None,
    soft: None,
    affinity: None,
    exclude: None,
};
const OWNER: Route = Route {
    previous: Some("a"),
    continuing: true,
    ..POOL
};
const PIN: Route = Route {
    requested: Some("a"),
    ..POOL
};
const LEGACY_OWNER: Route = Route {
    continuing: true,
    affinity: Some("a"),
    ..LEGACY
};
const LEGACY_PIN: Route = Route {
    requested: Some("a"),
    ..LEGACY
};
use Account::*;
use Admission::*;
const SPENT: Admission<'static> = Denied("quota_spent");
const PIN_UNAVAILABLE: Admission<'static> = Denied("account_pin_unavailable");

const POOL_CASES: [Row; 6] = [
    Row(
        "fresh pool can dispatch aged window after hard limit",
        POOL,
        [AgedSpend, Missing],
        SPENT,
        Some(60),
    ),
    Row(
        "mixed cooldown and spent",
        POOL,
        [Cooldown, Dated(60)],
        Cool,
        Some(60),
    ),
    Row("free alternate", POOL, [Dated(900), Ready], Use("b"), None),
    Row(
        "all limited",
        POOL,
        [Dated(900), Dated(300)],
        SPENT,
        Some(300),
    ),
    Row("undated pool", POOL, [Undated, Undated], SPENT, None),
    Row(
        "no accounts",
        POOL,
        [Missing, Missing],
        Denied("no_accounts"),
        None,
    ),
];

const OWNER_CASES: [Row; 7] = [
    Row("switch", OWNER, [Dated(900), Ready], Switch("a"), None),
    Row(
        "earlier alternate",
        OWNER,
        [Dated(900), Dated(300)],
        SPENT,
        Some(300),
    ),
    Row(
        "undated owner",
        OWNER,
        [Undated, Dated(300)],
        SPENT,
        Some(300),
    ),
    Row(
        "missing owner cannot switch",
        OWNER,
        [Missing, Dated(300)],
        Denied("no_accounts"),
        None,
    ),
    Row(
        "cooldown cannot switch",
        OWNER,
        [Cooldown, Ready],
        Cool,
        Some(120),
    ),
    Row(
        "paused owner",
        OWNER,
        [Paused, Dated(300)],
        Denied("account_paused"),
        None,
    ),
    Row(
        "signed-out owner",
        OWNER,
        [SignedOut, Ready],
        Denied("account_paused"),
        None,
    ),
];

const PIN_CASES: [Row; 6] = [
    Row(
        "aged empty balance with dated window",
        PIN,
        [AgedEmpty, Ready],
        PIN_UNAVAILABLE,
        None,
    ),
    Row(
        "honor requested pin",
        PIN,
        [Dated(900), Ready],
        PIN_UNAVAILABLE,
        Some(900),
    ),
    Row(
        "no alternate for undated pin",
        PIN,
        [Undated, Dated(300)],
        PIN_UNAVAILABLE,
        None,
    ),
    Row(
        "aged reading outlasts pin limit",
        PIN,
        [AgedSpend, Ready],
        PIN_UNAVAILABLE,
        Some(900),
    ),
    Row(
        "soft pin wins",
        Route {
            soft: Some("b"),
            ..PIN
        },
        [Ready, Dated(300)],
        PIN_UNAVAILABLE,
        Some(300),
    ),
    Row(
        "excluded exact pin",
        Route {
            exclude: Some("a"),
            ..PIN
        },
        [Dated(900), Ready],
        PIN_UNAVAILABLE,
        None,
    ),
];

const SWITCH_CASES: [Row; 4] = [
    Row(
        "excluded soft pin drops out",
        Route {
            soft: Some("a"),
            exclude: Some("a"),
            ..POOL
        },
        [Ready, Ready],
        Use("b"),
        None,
    ),
    Row(
        "excluded alternate",
        Route {
            exclude: Some("b"),
            ..OWNER
        },
        [Dated(900), Dated(300)],
        SPENT,
        Some(900),
    ),
    Row(
        "legacy switch clears soft pin",
        Route {
            soft: Some("a"),
            ..LEGACY_OWNER
        },
        [Undated, Ready],
        Switch("a"),
        None,
    ),
    Row(
        "legacy undated owner",
        LEGACY_OWNER,
        [Undated, Dated(300)],
        SPENT,
        Some(300),
    ),
];

const LEGACY_PIN_CASES: [Row; 4] = [
    Row(
        "missing pin",
        LEGACY_PIN,
        [Missing, Ready],
        PIN_UNAVAILABLE,
        None,
    ),
    Row(
        "signed-out pin",
        LEGACY_PIN,
        [SignedOut, Dated(300)],
        PIN_UNAVAILABLE,
        None,
    ),
    Row(
        "pin wins over free soft pin",
        Route {
            soft: Some("b"),
            ..LEGACY_PIN
        },
        [AgedSpend, Ready],
        PIN_UNAVAILABLE,
        Some(900),
    ),
    Row(
        "pin gate precedes exclusion",
        Route {
            exclude: Some("a"),
            ..LEGACY_PIN
        },
        [Ready, Dated(300)],
        Use("a"),
        None,
    ),
];

#[tokio::test]
async fn start_probe_matches_acquire_and_only_acquire_applies_switch() {
    for row in POOL_CASES
        .into_iter()
        .chain(OWNER_CASES)
        .chain(PIN_CASES)
        .chain(SWITCH_CASES)
    {
        run_row(row).await;
    }
}

#[tokio::test]
async fn legacy_start_probe_matches_routing_snapshot_pin_gate() {
    for row in LEGACY_PIN_CASES {
        run_row(row).await;
    }
}

#[tokio::test]
async fn start_probe_propagates_routing_lookup_errors() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let quota = plugin.quota().clone();
    assert!(
        std::thread::spawn(move || {
            let _guard = quota.state.write().unwrap();
            panic!("simulate poisoned routing state");
        })
        .join()
        .is_err()
    );
    let err = host
        .kernel
        .call_service(
            crate::SERVICE_NAME,
            api::START_AVAILABILITY,
            nacho_kernel::Payload::json(&POOL.request()).unwrap(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("lock_poisoned"), "{err}");
}

const START_MS: i64 = 1_700_000_000_000;

async fn check_boundary(
    host: &TestHost,
    plugin: &DynaAccountsPlugin,
    route: Route,
    offset: i64,
    expected: (StartAvailability, Admission<'_>),
) {
    let now_ms = START_MS + offset;
    let req = serde_json::from_value(route.request()).unwrap();
    let mut before = state(host, plugin, now_ms / 1000);
    let answer = plugin
        .quota()
        .start_availability(&req, route.handoff, "CLI", now_ms)
        .unwrap();
    assert_eq!(answer, expected.0, "probe at +{offset}ms");
    assert_eq!(
        state(host, plugin, now_ms / 1000),
        before,
        "probe had effects"
    );

    let req = serde_json::from_value(route.request()).unwrap();
    let actual = plugin
        .quota()
        .acquire_account(plugin.ctx.get().as_ref(), req, now_ms, route.handoff)
        .await
        .unwrap();
    assert_eq!(admission(&actual), expected.1, "acquire at +{offset}ms");
    if !route.handoff
        && let Admission::Switch(from) = expected.1
    {
        before
            .switches
            .push(json!({"provider_id":"cli", "session_id":"s", "from_account_id":from}));
    }
    assert_eq!(
        state(host, plugin, now_ms / 1000),
        before,
        "acquire effects"
    );
}

#[tokio::test]
async fn cooling_owner_must_also_clear_its_model_refusal() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let now = START_MS / 1000;
    prepare_account(&host, &plugin, "a", Dated(900), now).await;
    plugin
        .quota()
        .record_cooldown("a", None, Duration::from_secs(60), START_MS)
        .unwrap();
    let wait = StartAvailability::Wait {
        provider_name: "CLI".into(),
        retry_at_ms: Some(START_MS + 900_000),
    };
    for (offset, expected) in [
        (0, (wait.clone(), Cool)),
        (59_999, (wait.clone(), Cool)),
        (60_000, (wait.clone(), SPENT)),
        (899_999, (wait.clone(), SPENT)),
        (900_000, (StartAvailability::Usable, Use("a"))),
    ] {
        check_boundary(&host, &plugin, OWNER, offset, expected).await;
    }
}

#[tokio::test]
async fn legacy_soft_pin_can_switch_before_owner_cooldown_ends() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let route = Route {
        soft: Some("b"),
        ..LEGACY_OWNER
    };
    setup(&host, &plugin, route, [Cooldown, Ready], START_MS / 1000).await;
    plugin
        .quota()
        .record_cooldown("b", None, Duration::from_secs(60), START_MS)
        .unwrap();
    let wait = StartAvailability::Wait {
        provider_name: "CLI".into(),
        retry_at_ms: Some(START_MS + 60_000),
    };
    for (offset, expected) in [
        (0, (wait.clone(), Cool)),
        (59_999, (wait.clone(), Cool)),
        (60_000, (StartAvailability::Usable, Switch("a"))),
    ] {
        check_boundary(&host, &plugin, route, offset, expected).await;
    }
}

#[tokio::test]
async fn ordinary_alternate_waits_for_owner_cooldown_but_not_its_refusal() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    setup(&host, &plugin, OWNER, [Dated(900), Ready], START_MS / 1000).await;
    plugin
        .quota()
        .record_cooldown("a", None, Duration::from_secs(60), START_MS)
        .unwrap();
    let wait = StartAvailability::Wait {
        provider_name: "CLI".into(),
        retry_at_ms: Some(START_MS + 60_000),
    };
    for (offset, expected) in [
        (0, (wait.clone(), Cool)),
        (59_999, (wait.clone(), Cool)),
        (60_000, (StartAvailability::Usable, Switch("a"))),
    ] {
        check_boundary(&host, &plugin, OWNER, offset, expected).await;
    }
}

#[tokio::test]
async fn legacy_pin_waits_for_its_preference_gate_as_well_as_its_cooldown() {
    let host = TestHost::new().await;
    let plugin = host.mount_accounts().await;
    let route = Route {
        soft: Some("b"),
        ..LEGACY_OWNER
    };
    let now = START_MS / 1000;
    setup(&host, &plugin, route, [Cooldown, Ready], now).await;
    plugin
        .quota()
        .record_cooldown("b", None, Duration::from_secs(60), START_MS)
        .unwrap();
    plugin
        .quota()
        .publish_reading(
            "b",
            QuotaReading {
                observed_at: now,
                balance: BalanceState::Subscription,
                windows: vec![QuotaWindow {
                    model: None,
                    used_percent: 95.0,
                    window_secs: 18000,
                    reset_at: Some(now + 90),
                }],
            },
        )
        .unwrap();
    let wait = StartAvailability::Wait {
        provider_name: "CLI".into(),
        retry_at_ms: Some(START_MS + 90_000),
    };
    for (offset, expected) in [
        (0, (wait.clone(), Cool)),
        (60_000, (wait.clone(), Cool)),
        (89_999, (wait.clone(), Cool)),
        (90_000, (StartAvailability::Usable, Switch("a"))),
    ] {
        check_boundary(&host, &plugin, route, offset, expected).await;
    }
}
