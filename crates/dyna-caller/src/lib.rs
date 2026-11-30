#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerDenied {
    MissingCaller { method: String },
    UnknownMethod { method: String },
    Forbidden { caller: String, method: String },
}

impl fmt::Display for CallerDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCaller { method } => {
                write!(f, "caller identity is required to invoke '{method}'")
            }
            Self::UnknownMethod { method } => {
                write!(f, "method '{method}' is not permitted by caller policy")
            }
            Self::Forbidden { caller, method } => {
                write!(f, "caller '{caller}' is not permitted to invoke '{method}'")
            }
        }
    }
}

impl std::error::Error for CallerDenied {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MethodRule {
    AllowList(BTreeSet<String>),
    AllowAny,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallerPolicy {
    rules: BTreeMap<String, MethodRule>,
}

impl CallerPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn allow(mut self, method: &str, callers: &[&str]) -> Self {
        let entry = self
            .rules
            .entry(method.to_owned())
            .or_insert_with(|| MethodRule::AllowList(BTreeSet::new()));
        if let MethodRule::AllowList(set) = entry {
            for caller in callers {
                if !caller.is_empty() {
                    set.insert((*caller).to_owned());
                }
            }
        }
        self
    }

    pub fn allow_methods(mut self, methods: &[&str], callers: &[&str]) -> Self {
        for method in methods {
            self = self.allow(method, callers);
        }
        self
    }

    pub fn allow_any(mut self, method: &str) -> Self {
        self.rules.insert(method.to_owned(), MethodRule::AllowAny);
        self
    }

    pub fn caller_ids(&self) -> BTreeSet<&str> {
        let mut ids = BTreeSet::new();
        for rule in self.rules.values() {
            if let MethodRule::AllowList(allowed) = rule {
                for caller in allowed {
                    ids.insert(caller.as_str());
                }
            }
        }
        ids
    }

    pub fn check(&self, caller: Option<&str>, method: &str) -> Result<(), CallerDenied> {
        let Some(caller_id) = caller.filter(|c| !c.is_empty()) else {
            return Err(CallerDenied::MissingCaller {
                method: method.to_owned(),
            });
        };
        match self.rules.get(method) {
            Some(MethodRule::AllowAny) => Ok(()),
            Some(MethodRule::AllowList(allowed)) if allowed.contains(caller_id) => Ok(()),
            Some(MethodRule::AllowList(_)) => Err(CallerDenied::Forbidden {
                caller: caller_id.to_owned(),
                method: method.to_owned(),
            }),
            None => Err(CallerDenied::UnknownMethod {
                method: method.to_owned(),
            }),
        }
    }

    #[cfg(feature = "native")]
    pub fn check_kernel(
        &self,
        caller: Option<&str>,
        method: &str,
    ) -> Result<(), nacho_kernel::KernelError> {
        check_native(self, method, caller)
    }
}

#[cfg(feature = "native")]
pub fn check_native(
    policy: &CallerPolicy,
    method: &str,
    caller: Option<&str>,
) -> Result<(), nacho_kernel::KernelError> {
    policy
        .check(caller, method)
        .map_err(|err| nacho_kernel::KernelError::plugin("forbidden", err.to_string()))
}

pub fn check_guest(
    policy: &CallerPolicy,
    method: &str,
    caller: Option<&str>,
) -> Result<(), String> {
    policy.check(caller, method).map_err(|err| err.to_string())
}

#[cfg(feature = "guest")]
pub fn check_sdk(
    policy: &CallerPolicy,
    method: &str,
    ctx: nacho_sdk::PluginCtx,
) -> Result<(), nacho_sdk::PluginError> {
    let caller = ctx.caller_id();
    policy
        .check(caller.as_deref(), method)
        .map_err(|err| nacho_sdk::PluginError::new("forbidden", err.to_string()))
}
