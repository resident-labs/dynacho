use base64::{Engine as _, engine::general_purpose::STANDARD};
use dyna_room::types::SessionState;
use dyna_session_contracts::ComputeReady;
use nacho_contracts::file_store::{ReadBytesReq, ReadBytesRes};
use nacho_contracts::services;
use nacho_kernel::BoxFuture;

use super::File;
use crate::api::RoomsState;
use crate::fold::{Session, load_stored_session};
use crate::host::{Host, HostError, call_json};
use crate::store::{get_session_room, get_stored_tree};

pub struct AttachmentImport<'a> {
    pub admitted: &'a ComputeReady,
    pub path: &'a str,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentImportResult {
    Created,
    Identical,
    Conflict,
    FileFailed,
    WorkspaceLost,
}

pub trait AttachmentTransfer: Send + Sync {
    fn import_if_absent<'a>(
        &'a self,
        req: AttachmentImport<'a>,
    ) -> BoxFuture<'a, AttachmentImportResult>;
}

pub struct AttachmentBatch {
    session_id: String,
    files: Vec<File>,
}

async fn runtime<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    sid: &str,
) -> Result<Option<Session>, HostError> {
    if state.attachment_transfer.is_none() {
        return Ok(None);
    }
    let (rt, missing) = load_stored_session(state, host, sid).await?;
    if missing || rt.value.delivery_files.files.is_empty() {
        return Ok(None);
    }
    let Some(room) = get_session_room(host, sid).await? else {
        return Ok(None);
    };
    let open = get_stored_tree(host, &room).await?.is_some_and(|tree| {
        tree.sessions
            .get(sid)
            .is_some_and(|s| s.state != SessionState::Closed)
    });
    Ok(open.then_some(rt))
}

pub(crate) async fn offer<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    sid: &str,
    id: &str,
) -> Result<Option<String>, HostError> {
    let Some(mut rt) = runtime(state, host, sid).await? else {
        return Ok(None);
    };
    let Some(file) = rt
        .value
        .delivery_files
        .files
        .iter_mut()
        .find(|f| f.id == id)
    else {
        return Ok(None);
    };
    let path = file.path.clone();
    if !file.pending {
        file.pending = true;
        rt.save(host).await?;
    }
    Ok(Some(path))
}

pub(crate) async fn snapshot<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    sid: &str,
) -> Result<Option<AttachmentBatch>, HostError> {
    let Some(rt) = runtime(state, host, sid).await? else {
        return Ok(None);
    };
    let files: Vec<_> = rt
        .value
        .delivery_files
        .files
        .iter()
        .filter(|f| f.pending)
        .cloned()
        .collect();
    Ok((!files.is_empty()).then(|| AttachmentBatch {
        session_id: sid.into(),
        files,
    }))
}

pub(crate) fn stage_key(session: &str) -> String {
    format!("attachment-stage:{session}")
}

pub(crate) async fn stage<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    mut batch: AttachmentBatch,
    admitted: &ComputeReady,
) -> Result<(), HostError> {
    if batch.session_id != admitted.session_id
        || [
            &admitted.provider_id,
            &admitted.service,
            &admitted.generation,
            &admitted.workspace_id,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
    {
        return Err(HostError::new(
            "invalid_admission",
            "attachment batch requires its recipient's admitted workspace",
        ));
    }
    let Some(transfer) = &state.attachment_transfer else {
        return Ok(());
    };
    let _stage = state.gate(&stage_key(&batch.session_id)).hold_owned().await;
    let Some(rt) = runtime(state, host, &batch.session_id).await? else {
        return Ok(());
    };
    batch
        .files
        .retain(|f| rt.value.delivery_files.files.contains(f));
    drop(rt);
    if batch.files.is_empty() {
        return Ok(());
    }
    let failure = import_batch(host, transfer.as_ref(), admitted, &batch.files).await;
    if let Some(mut rt) = runtime(state, host, &batch.session_id).await? {
        rt.value.delivery_files.retire(&batch.files);
        rt.save(host).await?;
    }
    failure.map_or(Ok(()), Err)
}

async fn import_batch<H: Host + ?Sized>(
    host: &H,
    transfer: &dyn AttachmentTransfer,
    admitted: &ComputeReady,
    files: &[File],
) -> Option<HostError> {
    let mut failures = 0;
    let mut first = None;
    let mut conflicts = 0;
    for (index, file) in files.iter().enumerate() {
        let result = match read(host, file).await {
            Ok(bytes) => {
                transfer
                    .import_if_absent(AttachmentImport {
                        admitted,
                        path: &file.path,
                        bytes,
                    })
                    .await
            }
            Err(result) => result,
        };
        let reason = match result {
            AttachmentImportResult::Created | AttachmentImportResult::Identical => continue,
            AttachmentImportResult::Conflict => {
                conflicts += 1;
                "different file already exists"
            }
            AttachmentImportResult::FileFailed => "file could not be read or imported",
            AttachmentImportResult::WorkspaceLost => "workspace or transfer unavailable",
        };
        first.get_or_insert_with(|| format!("{}: {reason}", file.path));
        failures += 1;
        if result == AttachmentImportResult::WorkspaceLost {
            failures += files.len() - index - 1;
            break;
        }
    }
    first.map(|detail| {
        let preserved = if conflicts == 0 { String::new() } else { format!(" {conflicts} conflicting destination(s) preserved.") };
        HostError::new("attachment_delivery_failed", format!("{failures} attachment(s) not delivered ({detail}).{preserved} Check the destination and repost the needed files."))
    })
}

async fn read<H: Host + ?Sized>(host: &H, file: &File) -> Result<Vec<u8>, AttachmentImportResult> {
    let req = ReadBytesReq {
        id: file.id.clone(),
        max_bytes: file.size,
    };
    let res: ReadBytesRes = call_json(host, services::FILE_STORE, "read_bytes", &req)
        .await
        .map_err(|e| match e.code.as_str() {
            "kernel" | "service_not_found" | "transport_error" => {
                AttachmentImportResult::WorkspaceLost
            }
            _ => AttachmentImportResult::FileFailed,
        })?;
    if res.size_bytes != file.size || res.bytes_base64.len() as u64 != file.size.div_ceil(3) * 4 {
        return Err(AttachmentImportResult::FileFailed);
    }
    STANDARD
        .decode(res.bytes_base64)
        .ok()
        .filter(|v| v.len() as u64 == file.size)
        .ok_or(AttachmentImportResult::FileFailed)
}
