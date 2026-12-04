#![forbid(unsafe_code)]

mod budget;
mod history;
mod transition;

pub use budget::{AttachmentKind, BudgetInput, ContextUsage, handoff_budget};
pub use history::{
    BudgetError, COVERAGE_PREFIX, Coverage, HistoryItem, HistoryKind, Selection, handoff_coverage,
    render_history, select_history,
};
pub use transition::{
    AdmittedTarget, Binding, ModelChange, OwnerMatch, Transition, Unavailable, decide_transition,
};
