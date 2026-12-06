use dyna_session_contracts::{METHOD_STAGE_API_TURN, METHOD_VERIFY_STAGED_TURN};
use serde_json::Value;

use crate::approval;
use crate::edit::{apply_edit, decode_create_profile, require};
use crate::host::{Host, HostError, decode, encode};
use crate::models::{Edit, ListRes, NameReq, ProfileReq, ProfileRes};
use crate::rollout;
use crate::route;
use crate::staged;
use crate::store;
use crate::tools;

#[derive(serde::Deserialize)]
struct LookupReq {
    method: String,
    name: String,
}

pub(crate) async fn on_lookup<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let req: LookupReq = decode(input)?;
    match req.method.as_str() {
        "resolve" => encode(&route::resolve(host, &req.name).await?),
        "get" => {
            let profile = require(host, req.name.trim()).await?;
            encode(&ProfileRes { profile })
        }
        "runtime_kind" => {
            let runtime_id = route::runtime_id(host, &req.name).await?;
            Ok(serde_json::json!({ "runtime_id": runtime_id }))
        }
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported lookup method '{other}'"),
        )),
    }
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "complete" => encode(&route::complete(host, decode(input)?).await?),
        METHOD_STAGE_API_TURN => encode(&staged::stage(host, decode(input)?).await?),
        METHOD_VERIFY_STAGED_TURN => {
            staged::verify(host, decode(input)?).await?;
            Ok(Value::Null)
        }
        "link_complete" => encode(&route::link_complete(host, decode(input)?).await?),
        "resolve" => {
            let req: NameReq = decode(input)?;
            encode(&route::resolve(host, &req.name).await?)
        }
        "list" => encode(&ListRes {
            profiles: store::list_profiles(host).await?,
        }),
        "get" => {
            let req: NameReq = decode(input)?;
            let profile = require(host, req.name.trim()).await?;
            encode(&ProfileRes { profile })
        }
        "rollout_codemode_only" => encode(&rollout::run(host).await?),
        _ => dispatch_calls(host, method, input).await,
    }
}

async fn dispatch_calls<H: Host + ?Sized>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "create" => {
            let req: ProfileReq = decode(input)?;
            let profile = decode_create_profile(host, req.profile).await?;
            apply_edit(host, Edit::Create { profile }).await
        }
        "execute_approved" => approval::execute_approved(host, decode(input)?).await,
        "invoke_tool" => encode(&tools::invoke_tool(host, decode(input)?).await?),
        "link_tool" => encode(&tools::link_tool(host, decode(input)?).await?),
        "link_tool_defs" => encode(&[tools::tool_def()]),
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported method {}.{other}", crate::manifest::SERVICE),
        )),
    }
}
