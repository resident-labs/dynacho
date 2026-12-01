use std::io::{self, Read};

use dyna_agent_cli_plugin::agy::hook::evaluate_hook_input;

fn main() {
    let mut input = String::new();
    let _ = io::stdin().read_to_string(&mut input);
    let decision = evaluate_hook_input(&input);
    if let Ok(line) = serde_json::to_string(&decision) {
        println!("{line}");
    }
}
