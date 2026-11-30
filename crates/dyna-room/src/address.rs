use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::tree::Tree;
use crate::types::{RoomName, SessionId};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid address")]
pub struct InvalidAddress;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddressKind {
    Name,
    Parent,
    Children,
    Siblings,
    Root,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    pub kind: AddressKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<RoomName>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

pub fn parse_address(input: &str) -> Result<Address, InvalidAddress> {
    let Some(rest) = input.strip_prefix('@') else {
        return Err(InvalidAddress);
    };
    if rest.is_empty() || rest.contains([' ', '\t', '\n', '@']) {
        return Err(InvalidAddress);
    }
    if let Some((room, name)) = rest.split_once(':') {
        if room.is_empty() || name.is_empty() || name.contains(':') {
            return Err(InvalidAddress);
        }
        return Ok(Address {
            kind: AddressKind::Name,
            room: Some(room.to_owned()),
            name: name.to_owned(),
        });
    }
    let addr = match rest {
        "parent" => Address {
            kind: AddressKind::Parent,
            room: None,
            name: String::new(),
        },
        "children" => Address {
            kind: AddressKind::Children,
            room: None,
            name: String::new(),
        },
        "siblings" => Address {
            kind: AddressKind::Siblings,
            room: None,
            name: String::new(),
        },
        "root" => Address {
            kind: AddressKind::Root,
            room: None,
            name: String::new(),
        },
        _ => Address {
            kind: AddressKind::Name,
            room: None,
            name: rest.to_owned(),
        },
    };
    Ok(addr)
}

impl Tree {
    pub fn resolve(
        &self,
        from: &str,
        address: &Address,
        names: &HashMap<String, SessionId>,
    ) -> (Vec<SessionId>, bool) {
        let group = matches!(address.kind, AddressKind::Children | AddressKind::Siblings);
        let mut result = Vec::new();
        match address.kind {
            AddressKind::Name => {
                if let Some(id) = names.get(&address.name)
                    && !id.is_empty()
                {
                    result.push(id.clone());
                }
            }
            AddressKind::Root => {
                if let Some(root) = self.root() {
                    result.push(root.to_owned());
                }
            }
            AddressKind::Parent => {
                if let Some(parent) = self.parent(from) {
                    result.push(parent.to_owned());
                }
            }
            AddressKind::Children => {
                if self.nodes.contains_key(from) {
                    for (id, node) in &self.nodes {
                        if id != from && node.parent.as_deref() == Some(from) {
                            result.push(id.clone());
                        }
                    }
                }
            }
            AddressKind::Siblings => {
                if let Some(my_parent) = self.parent(from) {
                    for (id, node) in &self.nodes {
                        if id != from && node.parent.as_deref() == Some(my_parent) {
                            result.push(id.clone());
                        }
                    }
                }
            }
        }
        result.sort();
        (result, group)
    }
}
