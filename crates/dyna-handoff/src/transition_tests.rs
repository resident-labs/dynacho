use super::*;

const CURRENT: Binding<'_> = Binding {
    provider: "provider",
    account: "account-a",
    model: "model",
    reasoning_effort: None,
    runtime: "runtime",
    workspace: "workspace",
};

#[test]
fn admission_is_checked_before_first_turn_or_existing_conversation() {
    for current in [None, Some(CURRENT)] {
        for reason in [Unavailable::Provider, Unavailable::Account] {
            assert_eq!(
                decide_transition(
                    current,
                    AdmittedTarget::Unavailable(reason),
                    OwnerMatch::Confirmed,
                    ModelChange::InSession
                ),
                Transition::Reject(reason),
            );
        }
    }
    assert_eq!(
        decide_transition(
            None,
            AdmittedTarget::Available(CURRENT),
            OwnerMatch::Unproven,
            ModelChange::InSession
        ),
        Transition::CreateWithHandoff,
    );
}

#[test]
fn changed_or_unproven_owners_never_resume_the_old_conversation() {
    for (target, owner) in [
        (
            Binding {
                account: "account-b",
                ..CURRENT
            },
            OwnerMatch::Confirmed,
        ),
        (
            Binding {
                provider: "other",
                ..CURRENT
            },
            OwnerMatch::Confirmed,
        ),
        (CURRENT, OwnerMatch::Unproven),
    ] {
        assert_eq!(
            decide_transition(
                Some(CURRENT),
                AdmittedTarget::Available(target),
                owner,
                ModelChange::RestartAndResume
            ),
            Transition::CreateWithHandoff,
        );
    }
}

#[test]
fn provider_capability_determines_a_same_owner_model_or_options_change() {
    let switched = [
        Binding {
            model: "different",
            ..CURRENT
        },
        Binding {
            reasoning_effort: Some("high"),
            ..CURRENT
        },
    ];
    for binding in switched {
        for (capability, expected) in [
            (ModelChange::InSession, Transition::SwitchModelInSession),
            (ModelChange::RestartAndResume, Transition::RestartAndResume),
            (ModelChange::NewConversation, Transition::CreateWithHandoff),
        ] {
            assert_eq!(
                decide_transition(
                    Some(CURRENT),
                    AdmittedTarget::Available(binding),
                    OwnerMatch::Confirmed,
                    capability
                ),
                expected,
            );
        }
    }
}

#[test]
fn compatible_runtime_or_workspace_change_restarts_unless_model_requires_handoff() {
    for (binding, capability, expected) in [
        (CURRENT, ModelChange::NewConversation, Transition::Reuse),
        (
            Binding {
                runtime: "other",
                ..CURRENT
            },
            ModelChange::InSession,
            Transition::RestartAndResume,
        ),
        (
            Binding {
                workspace: "other",
                ..CURRENT
            },
            ModelChange::InSession,
            Transition::RestartAndResume,
        ),
        (
            Binding {
                model: "other",
                runtime: "other",
                ..CURRENT
            },
            ModelChange::NewConversation,
            Transition::CreateWithHandoff,
        ),
    ] {
        assert_eq!(
            decide_transition(
                Some(CURRENT),
                AdmittedTarget::Available(binding),
                OwnerMatch::Confirmed,
                capability
            ),
            expected
        );
    }
}
