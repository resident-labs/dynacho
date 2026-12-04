use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding<'a> {
    pub provider: &'a str,
    pub account: &'a str,
    pub model: &'a str,
    pub reasoning_effort: Option<&'a str>,
    pub runtime: &'a str,
    pub workspace: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerMatch {
    Confirmed,
    Unproven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelChange {
    InSession,
    RestartAndResume,
    NewConversation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmittedTarget<'a> {
    Available(Binding<'a>),
    Unavailable(Unavailable),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    Provider,
    Account,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Provider => "The target provider is unavailable.",
            Self::Account => "The target account is unavailable.",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Reuse,
    SwitchModelInSession,
    RestartAndResume,
    CreateWithHandoff,
    Reject(Unavailable),
}

pub fn decide_transition(
    current: Option<Binding<'_>>,
    target: AdmittedTarget<'_>,
    owner: OwnerMatch,
    on_model_change: ModelChange,
) -> Transition {
    let target = match target {
        AdmittedTarget::Available(binding) => binding,
        AdmittedTarget::Unavailable(reason) => return Transition::Reject(reason),
    };
    let Some(current) = current else {
        return Transition::CreateWithHandoff;
    };
    if owner == OwnerMatch::Unproven
        || current.provider != target.provider
        || current.account != target.account
    {
        return Transition::CreateWithHandoff;
    }
    let model_changed =
        (current.model, current.reasoning_effort) != (target.model, target.reasoning_effort);
    if model_changed && on_model_change == ModelChange::NewConversation {
        return Transition::CreateWithHandoff;
    }
    if (current.runtime, current.workspace) != (target.runtime, target.workspace)
        || (model_changed && on_model_change == ModelChange::RestartAndResume)
    {
        return Transition::RestartAndResume;
    }
    if model_changed {
        Transition::SwitchModelInSession
    } else {
        Transition::Reuse
    }
}

#[cfg(test)]
#[path = "transition_tests.rs"]
mod tests;
