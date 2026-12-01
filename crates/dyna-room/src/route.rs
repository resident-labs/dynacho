use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::tree::Tree;
use crate::types::{
    BoxState, BoxWant, Delivery, PendingReason, Principal, SessionId, SessionState,
};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct ChainError(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub id: SessionId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    #[serde(default)]
    pub state: SessionState,
    #[serde(default)]
    pub box_state: BoxState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_reason: Option<PendingReason>,
    #[serde(default)]
    pub box_want: BoxWant,
    #[serde(default)]
    pub parent_only_messaging: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteResult {
    pub to: SessionId,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedUndelivered {
    pub dropped_count: usize,
    pub notify: Option<DroppedNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedNotice {
    pub to: SessionId,
    pub text: String,
}

pub fn cant_receive(ep: &Endpoint) -> &'static str {
    if ep.state == SessionState::Closed {
        return "closed";
    }
    if ep.state == SessionState::Closing
        || matches!(ep.box_want, BoxWant::Close | BoxWant::Discard)
    {
        return "closing";
    }
    match ep.box_state {
        BoxState::Failed => "box failed",
        BoxState::Lost => "box lost",
        BoxState::Pending if ep.pending_reason.is_some_and(PendingReason::is_lasting) => {
            "box can't be placed"
        }
        _ => "",
    }
}

fn parent_of<'a>(
    tree: &'a Tree,
    endpoints: &'a HashMap<SessionId, Endpoint>,
    id: &str,
) -> Option<&'a str> {
    tree.parent(id).or_else(|| {
        endpoints
            .get(id)
            .and_then(|ep| ep.parent.as_deref())
            .filter(|p| !p.is_empty())
    })
}

pub fn receiver(
    tree: &Tree,
    endpoints: &HashMap<SessionId, Endpoint>,
    from: &Principal,
    to: &str,
) -> Result<RouteResult, ChainError> {
    let Principal::Session { session: from_id } = from else {
        return Ok(RouteResult {
            to: to.to_owned(),
            why: String::new(),
        });
    };
    let Some(from_ep) = endpoints.get(from_id) else {
        return Err(chain_refusal(endpoints, from_id));
    };
    let parent = parent_of(tree, endpoints, from_id);
    if parent.is_none() || parent != Some(to) {
        let top = parent.unwrap_or(from_id.as_str());
        if !from_ep.parent_only_messaging && tree.above(top, to) {
            return Ok(RouteResult {
                to: to.to_owned(),
                why: String::new(),
            });
        }
        return Err(chain_refusal(endpoints, from_id));
    }
    escalate_up(tree, endpoints, to)
}

fn escalate_up(
    tree: &Tree,
    endpoints: &HashMap<SessionId, Endpoint>,
    start: &str,
) -> Result<RouteResult, ChainError> {
    let mut cur = start;
    let mut why = String::new();
    loop {
        let stop = endpoints.get(cur).map_or("closed", cant_receive);
        if why.is_empty() && !stop.is_empty() {
            why = stop.to_owned();
        }
        let next = parent_of(tree, endpoints, cur);
        if stop.is_empty() || next.is_none() {
            return Ok(RouteResult {
                to: cur.to_owned(),
                why,
            });
        }
        if let Some(up) = next {
            cur = up;
        }
    }
}

pub fn route_post(
    tree: &Tree,
    endpoints: &HashMap<SessionId, Endpoint>,
    from: &Principal,
    deliveries: &mut [Delivery],
) -> Result<(), ChainError> {
    let mut planned = Vec::with_capacity(deliveries.len());
    for delivery in deliveries.iter() {
        let Principal::Session { session: target } = &delivery.to else {
            planned.push(None);
            continue;
        };
        planned.push(Some(receiver(tree, endpoints, from, target)?));
    }
    for (delivery, route) in deliveries.iter_mut().zip(planned) {
        let Some(routed) = route else {
            continue;
        };
        if let Principal::Session { session: target } = &delivery.to
            && routed.to != *target
        {
            delivery.meant_for = Some(target.clone());
            delivery.why = routed.why;
            delivery.to = Principal::session(routed.to);
        }
    }
    Ok(())
}

pub fn chain_refusal(endpoints: &HashMap<SessionId, Endpoint>, session: &str) -> ChainError {
    let Some(ep) = endpoints.get(session) else {
        return ChainError(
            "you can message sessions under you; a post that mentions no session goes to the owner."
                .to_owned(),
        );
    };
    let parent_name = ep
        .parent
        .as_deref()
        .and_then(|pid| endpoints.get(pid))
        .map(|p| p.name.as_str())
        .unwrap_or("");
    if ep.parent_only_messaging {
        return ChainError(format!(
            "this session can message only its parent ({parent_name})."
        ));
    }
    if parent_name.is_empty() {
        return ChainError(
            "you can message sessions under you; a post that mentions no session goes to the owner."
                .to_owned(),
        );
    }
    ChainError(format!(
        "you can message your parent ({parent_name}) and sessions under it; your parent passes anything else on."
    ))
}

pub fn drop_undelivered(
    tree: &Tree,
    endpoints: &HashMap<SessionId, Endpoint>,
    closing_id: &str,
    deliveries: &mut Vec<Delivery>,
    ignored_seqs: &std::collections::HashSet<u64>,
) -> DroppedUndelivered {
    let mut dropped = 0usize;
    deliveries.retain(|d| {
        let matches_target = d.to.session_id() == Some(closing_id) && d.state.is_open();
        if matches_target {
            if !ignored_seqs.contains(&d.seq) {
                dropped += 1;
            }
            false
        } else {
            true
        }
    });
    if dropped == 0 {
        return DroppedUndelivered {
            dropped_count: 0,
            notify: None,
        };
    }
    let Some(ep) = endpoints.get(closing_id) else {
        return DroppedUndelivered {
            dropped_count: dropped,
            notify: None,
        };
    };
    let Some(parent_id) = tree.parent(closing_id) else {
        return DroppedUndelivered {
            dropped_count: dropped,
            notify: None,
        };
    };
    let to = escalate_up(tree, endpoints, parent_id)
        .map(|r| r.to)
        .unwrap_or_else(|_| parent_id.to_owned());
    let text = if dropped == 1 {
        format!(
            "{} closed; 1 undelivered message to it was dropped.",
            ep.name
        )
    } else {
        format!(
            "{} closed; {dropped} undelivered messages to it were dropped.",
            ep.name
        )
    };
    DroppedUndelivered {
        dropped_count: dropped,
        notify: Some(DroppedNotice { to, text }),
    }
}
