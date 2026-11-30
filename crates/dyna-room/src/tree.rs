use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::types::{Principal, SessionId};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TreeError {
    #[error("room has no root")]
    NoRoot,
    #[error("parent must be you or a session under you")]
    ParentOutOfScope,
    #[error("parent is not in the room tree")]
    ParentNotFound,
    #[error("session is not in the room tree")]
    SessionNotFound,
    #[error("root cannot close")]
    RootCannotClose,
    #[error("root or unknown session cannot move")]
    RootOrUnknownCannotMove,
    #[error("move would make a cycle")]
    MoveCycle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
}

#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub(crate) nodes: HashMap<SessionId, Node>,
    pub(crate) root: Option<SessionId>,
}

impl Tree {
    pub fn new(nodes: impl IntoIterator<Item = Node>) -> Self {
        let mut map = HashMap::new();
        let mut root = None;
        for node in nodes {
            if node.parent.as_deref().is_none_or(str::is_empty) {
                root = Some(node.id.clone());
            }
            map.insert(node.id.clone(), node);
        }
        Self { nodes: map, root }
    }

    pub fn root(&self) -> Option<&str> {
        self.root.as_deref()
    }

    pub fn parent(&self, id: &str) -> Option<&str> {
        self.nodes
            .get(id)
            .and_then(|node| node.parent.as_deref())
            .filter(|p| !p.is_empty())
    }

    pub fn contains(&self, id: &str) -> bool {
        self.nodes.contains_key(id)
    }

    pub fn depth(&self, id: &str) -> usize {
        let mut depth = 0;
        let mut cur = id;
        while let Some(node) = self.nodes.get(cur) {
            depth += 1;
            match node.parent.as_deref().filter(|p| !p.is_empty()) {
                Some(parent) => cur = parent,
                None => break,
            }
        }
        depth
    }

    pub fn parent_for(
        &self,
        caller: &Principal,
        requested: Option<&str>,
    ) -> Result<SessionId, TreeError> {
        let root = self.root.as_deref().ok_or(TreeError::NoRoot)?;
        let requested = requested.filter(|s| !s.is_empty());
        if let Principal::Session { session } = caller {
            return match requested {
                None => Ok(session.clone()),
                Some(req) if req == session || self.above(session, req) => Ok(req.to_owned()),
                Some(_) => Err(TreeError::ParentOutOfScope),
            };
        }
        let target = requested.unwrap_or(root);
        if !self.nodes.contains_key(target) {
            return Err(TreeError::ParentNotFound);
        }
        Ok(target.to_owned())
    }

    pub fn above(&self, ancestor: &str, descendant: &str) -> bool {
        let mut cur = descendant;
        while let Some(parent) = self.parent(cur) {
            if parent == ancestor {
                return true;
            }
            cur = parent;
        }
        false
    }

    pub fn can_manage(&self, caller: &Principal, target: &str) -> bool {
        if !self.nodes.contains_key(target) {
            return false;
        }
        match caller {
            Principal::Owner => true,
            Principal::Session { session } => self.above(session, target),
            _ => false,
        }
    }

    pub fn holds_goals(&self, session: &str) -> bool {
        self.parent(session).is_some()
    }

    pub fn can_tend(&self, caller: &Principal, holder: Option<&str>) -> bool {
        let holder = holder.filter(|s| !s.is_empty());
        match caller {
            Principal::Owner => true,
            Principal::Session { session } => match holder {
                None => self.root.as_deref() == Some(session.as_str()),
                Some(h) => session == h || self.above(session, h),
            },
            _ => false,
        }
    }

    pub fn close_order(&self, session: &str) -> Result<Vec<SessionId>, TreeError> {
        if !self.nodes.contains_key(session) {
            return Err(TreeError::SessionNotFound);
        }
        if self.root.as_deref() == Some(session) {
            return Err(TreeError::RootCannotClose);
        }
        let mut members: Vec<(usize, &str)> = self
            .nodes
            .keys()
            .filter(|id| id.as_str() == session || self.above(session, id))
            .map(|id| (self.relative_depth(session, id), id.as_str()))
            .collect();
        members.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        Ok(members.into_iter().map(|(_, id)| id.to_owned()).collect())
    }

    pub fn check_move(&self, session: &str, parent: &str) -> Result<(), TreeError> {
        if !self.nodes.contains_key(session) || self.root.as_deref() == Some(session) {
            return Err(TreeError::RootOrUnknownCannotMove);
        }
        if !self.nodes.contains_key(parent) {
            return Err(TreeError::ParentNotFound);
        }
        if parent == session || self.above(session, parent) {
            return Err(TreeError::MoveCycle);
        }
        Ok(())
    }

    fn relative_depth(&self, top: &str, id: &str) -> usize {
        let mut depth = 0;
        let mut cur = id;
        while cur != top {
            match self.parent(cur) {
                Some(parent) => {
                    depth += 1;
                    cur = parent;
                }
                None => break,
            }
        }
        depth
    }
}
