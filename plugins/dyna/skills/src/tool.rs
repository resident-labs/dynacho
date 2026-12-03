use crate::pack::Save;
use nacho_contracts::llm::ToolDef;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    List {},
    Read { name: String, path: Option<String> },
    Save(Save),
    Remove { name: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Remove {
    pub name: String,
}

pub(crate) fn definition() -> ToolDef {
    ToolDef {
        name: "skill".into(),
        description: "Open the skill whose description matches your task. list shows available skills; read takes name and returns SKILL.md plus the available companion names. Read again with path to open a companion as text. A room root can save (create or replace) or remove a skill in its room. For save supply name, skill_md (the complete SKILL.md, with YAML frontmatter between --- lines: name, a one-line description under 300 characters, and optional dyna-audience: root, followed by the procedure), and optionally companions (relative file names mapped to text). Names are lowercase letters and digits joined by single hyphens. Built-in names are reserved. Room skills shadow global skills of the same name.".into(),
        parameters: json!({"type":"object", "additionalProperties":false, "required":["action"], "properties":{
            "action":{"type":"string", "enum":["list","read","save","remove"]}, "name":{"type":"string"},
            "path":{"type":"string"}, "skill_md":{"type":"string"}, "companions":{"type":"object","additionalProperties":{"type":"string"}}
        }}),
    }
}
