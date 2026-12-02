use std::io::{self, Read};

use dyna_acp_providers::agy::hook::{
    ALLOWED_MCP_SERVERS_ENV, evaluate_hook_input, parse_allowed_servers_env,
};

fn main() {
    let mut input = String::new();
    let _ = io::stdin().read_to_string(&mut input);
    let raw_env = std::env::var(ALLOWED_MCP_SERVERS_ENV).ok();
    let allowed = parse_allowed_servers_env(raw_env.as_deref());
    let decision = evaluate_hook_input(&input, &allowed);
    if let Ok(line) = serde_json::to_string(&decision) {
        println!("{line}");
    }
}
