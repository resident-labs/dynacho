use std::collections::HashMap;

use crate::types::{SessionId, SessionWaiting, WaitKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandlerRunState {
    None,
    Idle { name: String },
    Running { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitFact {
    pub id: SessionId,
    pub parent: Option<SessionId>,
    pub name: String,
    pub jobs: usize,
    pub owner_pending: usize,
    pub turn_running: bool,
    pub handler: HandlerRunState,
}

impl WaitFact {
    fn has_handler(&self) -> bool {
        !matches!(self.handler, HandlerRunState::None)
    }
}

pub fn session_waits(facts: &[WaitFact]) -> HashMap<SessionId, SessionWaiting> {
    let by_id: HashMap<&str, &WaitFact> = facts.iter().map(|f| (f.id.as_str(), f)).collect();
    let mut active_children: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
    let mut handlers: HashMap<&str, SessionWaiting> = HashMap::new();

    for fact in facts {
        if let HandlerRunState::Running { name } = &fact.handler
            && let Some(parent) = fact.parent.as_deref().filter(|p| !p.is_empty())
        {
            let entry = handlers.entry(parent).or_insert_with(|| SessionWaiting {
                kind: WaitKind::Handler,
                count: 0,
                name: name.clone(),
            });
            entry.count += 1;
        }
        if !fact.turn_running || fact.has_handler() {
            continue;
        }
        let mut child = fact;
        while let Some(parent_id) = child.parent.as_deref().filter(|p| !p.is_empty()) {
            active_children
                .entry(parent_id)
                .or_default()
                .insert(child.id.as_str(), child.name.as_str());
            match by_id.get(parent_id) {
                Some(&parent_fact) => child = parent_fact,
                None => break,
            }
        }
    }

    let mut out = HashMap::new();
    for fact in facts {
        if fact.turn_running {
            continue;
        }
        if let Some(wait) = pick_wait(fact, &active_children, &handlers) {
            out.insert(fact.id.clone(), wait);
        }
    }
    out
}

fn pick_wait(
    fact: &WaitFact,
    active_children: &HashMap<&str, HashMap<&str, &str>>,
    handlers: &HashMap<&str, SessionWaiting>,
) -> Option<SessionWaiting> {
    if fact.owner_pending > 0 {
        return Some(SessionWaiting {
            kind: WaitKind::Owner,
            count: fact.owner_pending,
            name: String::new(),
        });
    }
    if fact.jobs > 0 {
        return Some(SessionWaiting {
            kind: WaitKind::Jobs,
            count: fact.jobs,
            name: String::new(),
        });
    }
    if let Some(children) = active_children.get(fact.id.as_str())
        && !children.is_empty()
    {
        let name = if children.len() == 1 {
            children.values().next().copied().unwrap_or("").to_owned()
        } else {
            String::new()
        };
        return Some(SessionWaiting {
            kind: WaitKind::Children,
            count: children.len(),
            name,
        });
    }
    handlers.get(fact.id.as_str()).cloned()
}
