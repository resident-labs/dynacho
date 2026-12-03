use std::collections::BTreeMap;
use std::sync::Arc;

use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_kernel::{Context, KernelError, Payload};
use serde_json::{Value, json};

use crate::pack::{Header, Pack, SKILL_MD, check_name, check_path, header, invalid, missing};
use crate::store::{self, GLOBAL};

const EMBEDDED: [(&str, &str); 3] = [
    (
        "pull-requests",
        include_str!("../builtins/pull-requests/SKILL.md"),
    ),
    (
        "session-briefing",
        include_str!("../builtins/session-briefing/SKILL.md"),
    ),
    (
        "stuck-session",
        include_str!("../builtins/stuck-session/SKILL.md"),
    ),
];

#[derive(Clone)]
pub(crate) struct Catalog {
    pub ctx: Context,
    builtins: Arc<BTreeMap<String, (Header, &'static str)>>,
}

pub(crate) struct Reader {
    pub namespace: String,
    pub root: bool,
}

impl Catalog {
    pub fn new(ctx: Context) -> Result<Self, KernelError> {
        let mut builtins = BTreeMap::new();
        for (name, md) in EMBEDDED {
            builtins.insert(name.into(), (header(name, md)?, md));
        }
        Ok(Self {
            ctx,
            builtins: Arc::new(builtins),
        })
    }

    pub fn mutable_name(&self, name: &str) -> Result<(), KernelError> {
        if self.builtins.contains_key(name) {
            return Err(invalid("built-in skill names are reserved"));
        }
        Ok(())
    }

    pub async fn reader(&self, session_id: &str) -> Result<Reader, KernelError> {
        let denied = || KernelError::plugin("forbidden", "an active room session is required");
        if session_id.is_empty() {
            return Err(denied());
        }
        let req = GetNodeReq {
            session_id: session_id.into(),
        };
        let node: SessionTreeNode = self
            .ctx
            .call_service(SESSION_TREE, METHOD_GET_NODE, Payload::json(&req)?)
            .await?
            .parse_json()?;
        if !node.active || node.session_id != session_id || node.scope_id.is_empty() {
            return Err(denied());
        }
        Ok(Reader {
            namespace: format!("dyna_skills/room/{}", node.scope_id),
            root: node.parent_id.is_none(),
        })
    }

    pub async fn list(&self, reader: &Reader) -> Result<Vec<Header>, KernelError> {
        let mut winners = BTreeMap::new();
        for namespace in [GLOBAL, &reader.namespace] {
            for header in store::headers(&self.ctx, namespace).await? {
                winners.insert(header.name.clone(), header);
            }
        }
        winners.extend(
            self.builtins
                .iter()
                .map(|(name, (h, _))| (name.clone(), h.clone())),
        );
        Ok(winners
            .into_values()
            .filter(|h| reader.root || !h.root_only)
            .collect())
    }

    pub async fn read(
        &self,
        reader: &Reader,
        name: &str,
        path: &str,
    ) -> Result<Value, KernelError> {
        check_name(name)?;
        check_path(path)?;
        if let Some((header, md)) = self.builtins.get(name) {
            if header.root_only && !reader.root {
                return Err(missing());
            }
            if path != SKILL_MD {
                return Err(KernelError::plugin("not_found", "companion not found"));
            }
            return Ok(json!({"text":md, "companions":[]}));
        }
        for namespace in [reader.namespace.as_str(), GLOBAL] {
            let Some(header) =
                store::get::<Header>(&self.ctx, namespace, format!("header/{name}")).await?
            else {
                continue;
            };
            if header.root_only && !reader.root {
                return Err(missing());
            }
            let pack: Pack = store::get(&self.ctx, namespace, format!("pack/{name}"))
                .await?
                .ok_or_else(missing)?;
            if pack.root_only && !reader.root {
                return Err(missing());
            }
            return pack.read(path);
        }
        Err(missing())
    }
}
