pub const ID: &str = "dyna.machine-tools";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_machine_tools";
pub const MACHINES_SERVICE: &str = "service.machines";
pub const OPS_SERVICE: &str = "service.dyna_ops";
pub const SESSION_TREE_SERVICE: &str = "service.session_tree";
pub const TOOLS_SERVICE: &str = "service.tools";
pub const STORAGE_SERVICE: &str = "service.storage";
pub const UI_SHELL_SERVICE: &str = "service.ui.shell";
pub const STORAGE_NAMESPACE: &str = "dyna_machine_tools";

pub const METHOD_SET_ROOM_ELIGIBILITY: &str = "set_room_eligibility";
pub const METHOD_LIST_ROOM_ELIGIBILITY: &str = "list_room_eligibility";
pub const METHOD_INVOKE_TOOL: &str = "invoke_tool";
pub const METHOD_EXECUTE_APPROVED: &str = "execute_approved";

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 5] = [
    MACHINES_SERVICE,
    OPS_SERVICE,
    SESSION_TREE_SERVICE,
    TOOLS_SERVICE,
    STORAGE_SERVICE,
];
