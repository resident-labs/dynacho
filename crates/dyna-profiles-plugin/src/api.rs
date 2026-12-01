use serde_json::Value;

use crate::approval;
use crate::edit::{apply_edit, require};
use crate::host::{Host, HostError, decode, encode};
use crate::models::{Edit, ListRes, NameReq, ProfileReq, ProfileRes};
use crate::route;
use crate::store;
use crate::tools;

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "complete" => encode(&route::complete(host, decode(input)?).await?),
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
            apply_edit(
                host,
                "",
                Edit::Create {
                    profile: req.profile,
                },
            )
            .await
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
