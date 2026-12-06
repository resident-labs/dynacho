use std::sync::{Arc, Mutex, OnceLock};

use nacho_contracts::llm::ImageAttachment;
use serde_json::Value;

pub(crate) const MAX_PENDING_GALLERY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Invocation {
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct ToolCallTelemetry {
    pub ok: bool,
    pub output: Option<String>,
    pub backend_used: Option<String>,
    pub run_id: Option<String>,
    pub images: Vec<ImageAttachment>,
    pub duration_ms: u64,
    pub mcp_started_at_ms: u64,
    pub mcp_finished_at_ms: u64,
}

struct Pending {
    invocation: Invocation,
    result: Option<Arc<OnceLock<ToolCallTelemetry>>>,
    gallery_bytes: usize,
}

#[derive(Default)]
struct TelemetryState {
    entries: Vec<Pending>,
    pending_gallery_bytes: usize,
    closed: bool,
}

#[derive(Default)]
pub(crate) struct ToolTelemetry(Mutex<TelemetryState>);

impl ToolTelemetry {
    pub(crate) fn retire(&self) {
        let mut state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        state.closed = true;
        state.entries.clear();
        state.pending_gallery_bytes = 0;
    }

    #[cfg(test)]
    pub(crate) fn pending_gallery_bytes(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .pending_gallery_bytes
    }

    pub(crate) fn begin(&self, invocation: Invocation) -> Option<Arc<OnceLock<ToolCallTelemetry>>> {
        let mut state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if state.closed {
            return None;
        }
        if let Some(existing) = state
            .entries
            .iter_mut()
            .find(|item| item.invocation == invocation)
        {
            let freed = std::mem::take(&mut existing.gallery_bytes);
            existing.result = None;
            state.pending_gallery_bytes = state.pending_gallery_bytes.saturating_sub(freed);
            return None;
        }
        let result = Arc::new(OnceLock::new());
        state.entries.push(Pending {
            invocation,
            result: Some(Arc::clone(&result)),
            gallery_bytes: 0,
        });
        Some(result)
    }

    pub(crate) fn complete(
        &self,
        slot: &Arc<OnceLock<ToolCallTelemetry>>,
        mut info: ToolCallTelemetry,
    ) {
        let mut state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if state.closed {
            info.images.clear();
            let _ = slot.set(info);
            return;
        }
        let entry_idx = state.entries.iter().position(|item| {
            item.result
                .as_ref()
                .is_some_and(|existing| Arc::ptr_eq(existing, slot))
        });
        let Some(index) = entry_idx else {
            info.images.clear();
            let _ = slot.set(info);
            return;
        };
        let img_bytes = images_byte_len(&info.images);
        if img_bytes > 0 {
            if state.pending_gallery_bytes.saturating_add(img_bytes) <= MAX_PENDING_GALLERY_BYTES {
                state.pending_gallery_bytes += img_bytes;
                state.entries[index].gallery_bytes = img_bytes;
            } else {
                info.images.clear();
            }
        }
        let _ = slot.set(info);
    }

    pub(crate) fn disqualify(&self, invocation: Invocation) {
        let mut state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = state
            .entries
            .iter_mut()
            .find(|item| item.invocation == invocation)
        {
            let freed = std::mem::take(&mut existing.gallery_bytes);
            existing.result = None;
            state.pending_gallery_bytes = state.pending_gallery_bytes.saturating_sub(freed);
        } else {
            state.entries.push(Pending {
                invocation,
                result: None,
                gallery_bytes: 0,
            });
        }
    }

    pub(crate) fn take(&self, invocation: Invocation, ok: bool) -> Option<ToolCallTelemetry> {
        let mut state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let Some(index) = state
            .entries
            .iter()
            .position(|item| item.invocation == invocation)
        else {
            state.entries.push(Pending {
                invocation,
                result: None,
                gallery_bytes: 0,
            });
            return None;
        };
        let matched = state.entries[index]
            .result
            .as_ref()?
            .get()
            .filter(|item| item.ok == ok)
            .cloned();
        let freed = std::mem::take(&mut state.entries[index].gallery_bytes);
        state.pending_gallery_bytes = state.pending_gallery_bytes.saturating_sub(freed);
        if matched.is_some() {
            state.entries.swap_remove(index);
        } else {
            state.entries[index].result = None;
        }
        matched
    }
}

fn images_byte_len(images: &[ImageAttachment]) -> usize {
    images
        .iter()
        .map(|img| usize::try_from(img.size_bytes).unwrap_or(usize::MAX))
        .fold(0usize, usize::saturating_add)
}
