use std::sync::{Arc, Mutex};

use nacho_kernel::Context;

#[derive(Clone, Default)]
pub struct ContextCell(Arc<Mutex<Option<Context>>>);

impl ContextCell {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, ctx: Context) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
    }

    pub fn take(&self) -> Option<Context> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn get(&self) -> Option<Context> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}
