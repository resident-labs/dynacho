use super::{FakeHost, NACHO_BASE, SystemPromptPayload, api, block_on, decode, encode, tree};
use crate::models::SystemPromptSection;

#[test]
fn only_room_prompts_omit_the_nacho_project_section() {
    let host = FakeHost::with_nodes(tree(Some("dyna")));
    let project_line = "Active project: benchmark at /workspace.";
    let rules = "Keep these project instructions.";
    for (id, is_room_session) in [("ses_root", true), ("ses_elsewhere", false)] {
        let payload = encode(&SystemPromptPayload {
            session_id: id.to_owned(),
            base: NACHO_BASE.to_owned(),
            sections: vec![
                SystemPromptSection {
                    id: "nacho.projects".to_owned(),
                    priority: 10,
                    content: project_line.to_owned(),
                },
                SystemPromptSection {
                    id: "dyna.agents-md".to_owned(),
                    priority: 15,
                    content: rules.to_owned(),
                },
            ],
        })
        .unwrap();
        let output: SystemPromptPayload =
            decode(block_on(api::on_system_prompt(&host, payload)).unwrap()).unwrap();
        let rendered = render_prompt(&output);
        assert_eq!(
            rendered
                .lines()
                .any(|line| line.starts_with("Active project:")),
            !is_room_session
        );
        assert!(rendered.lines().any(|line| line == rules));
        if !is_room_session {
            assert_eq!(
                rendered,
                format!("{NACHO_BASE}\n\n{project_line}\n\n{rules}")
            );
        }
    }
}

fn render_prompt(payload: &SystemPromptPayload) -> String {
    let mut sections: Vec<&SystemPromptSection> = payload.sections.iter().collect();
    sections.sort_by_key(|section| section.priority);
    let mut parts = Vec::new();
    let base = payload.base.trim();
    if !base.is_empty() {
        parts.push(base);
    }
    for section in sections {
        let text = section.content.trim();
        if !text.is_empty() {
            parts.push(text);
        }
    }
    parts.join("\n\n")
}
