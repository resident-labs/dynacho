use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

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
    pub duration_ms: u64,
    pub mcp_started_at_ms: u64,
    pub mcp_finished_at_ms: u64,
}

struct Pending {
    invocation: Invocation,
    result: Option<Arc<OnceLock<ToolCallTelemetry>>>,
}

#[derive(Default)]
pub(crate) struct ToolTelemetry(Mutex<Vec<Pending>>);

impl ToolTelemetry {
    pub(crate) fn begin(&self, invocation: Invocation) -> Option<Arc<OnceLock<ToolCallTelemetry>>> {
        let mut pending = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = pending
            .iter_mut()
            .find(|item| item.invocation == invocation)
        {
            existing.result = None;
            return None;
        }
        let result = Arc::new(OnceLock::new());
        pending.push(Pending {
            invocation,
            result: Some(Arc::clone(&result)),
        });
        Some(result)
    }

    pub(crate) fn disqualify(&self, invocation: Invocation) {
        let mut pending = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = pending
            .iter_mut()
            .find(|item| item.invocation == invocation)
        {
            existing.result = None;
        } else {
            pending.push(Pending {
                invocation,
                result: None,
            });
        }
    }

    pub(crate) fn take(&self, invocation: Invocation, ok: bool) -> Option<ToolCallTelemetry> {
        let mut pending = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let Some(index) = pending
            .iter()
            .position(|item| item.invocation == invocation)
        else {
            pending.push(Pending {
                invocation,
                result: None,
            });
            return None;
        };
        let matched = pending[index]
            .result
            .as_ref()?
            .get()
            .filter(|item| item.ok == ok)
            .cloned();
        if matched.is_some() {
            pending.swap_remove(index);
        } else {
            pending[index].result = None;
        }
        matched
    }
}
