use std::collections::BTreeMap;

use nacho_kernel::KernelError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

pub(crate) const MAX_SKILLS: usize = 32;
const MAX_PACK_BYTES: usize = 128 * 1024;
const MAX_FILE_BYTES: usize = 64 * 1024;
pub(crate) const SKILL_MD: &str = "SKILL.md";

pub(crate) fn invalid(message: &str) -> KernelError {
    KernelError::plugin("invalid_skill", message)
}

pub(crate) fn missing() -> KernelError {
    KernelError::plugin("not_found", "skill not found")
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Header {
    pub name: String,
    pub description: String,
    pub root_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Save {
    pub name: String,
    pub skill_md: String,
    #[serde(default)]
    pub companions: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Pack {
    pub root_only: bool,
    pub skill_md: String,
    pub companions: BTreeMap<String, String>,
}

pub(crate) fn check_name(name: &str) -> Result<(), KernelError> {
    if !(1..=64).contains(&name.len())
        || !name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
    {
        return Err(invalid(
            "name must be 1–64 lowercase ASCII letters or digits separated by single hyphens",
        ));
    }
    Ok(())
}

pub(crate) fn check_path(path: &str) -> Result<(), KernelError> {
    if path.len() > 160
        || !path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
    {
        return Err(invalid("expected a relative file name within the skill"));
    }
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Audience {
    #[default]
    All,
    Root,
}

#[derive(Deserialize)]
struct Frontmatter {
    name: String,
    description: String,
    #[serde(rename = "dyna-audience", default)]
    audience: Audience,
}

fn description_ok(text: &str) -> bool {
    !text.trim().is_empty()
        && text.chars().count() < 300
        && text.chars().all(|c| {
            !matches!(c, '<' | '>' | '\u{2028}' | '\u{2029}')
                && c.general_category_group() != GeneralCategoryGroup::Other
        })
}

pub(crate) fn header(name: &str, md: &str) -> Result<Header, KernelError> {
    check_name(name)?;
    let (opening, rest) = md
        .split_once('\n')
        .ok_or_else(|| invalid("missing frontmatter"))?;
    if !matches!(opening, "---" | "---\r") {
        return Err(invalid("SKILL.md must start with --- frontmatter"));
    }
    let mut lines = rest.split_inclusive('\n');
    let bytes: usize = lines
        .by_ref()
        .take_while(|line| !matches!(*line, "---\n" | "---\r\n" | "---"))
        .map(str::len)
        .sum();
    if !lines.any(|line| !line.trim().is_empty()) {
        return Err(invalid("missing closing --- or procedure"));
    }
    let metadata: Frontmatter = yaml_serde::from_str(&rest[..bytes]).map_err(|e| {
        KernelError::plugin("invalid_skill", format!("invalid YAML frontmatter: {e}"))
    })?;
    if metadata.name != name {
        return Err(invalid("frontmatter name must match the skill name"));
    }
    if !description_ok(&metadata.description) {
        return Err(invalid(
            "expected one printable description of 1–299 characters without angle brackets",
        ));
    }
    Ok(Header {
        name: metadata.name,
        description: metadata.description.trim().into(),
        root_only: matches!(metadata.audience, Audience::Root),
    })
}

impl Save {
    pub fn validate(self) -> Result<(Header, Pack), KernelError> {
        if self.companions.len() > 16 {
            return Err(invalid("at most 16 companion files are allowed"));
        }
        for path in self.companions.keys() {
            check_path(path)?;
            if path == SKILL_MD {
                return Err(invalid("SKILL.md is not a companion"));
            }
        }
        let mut size = 0;
        for text in std::iter::once(&self.skill_md).chain(self.companions.values()) {
            if text.len() > MAX_FILE_BYTES || text.contains('\0') {
                return Err(invalid(
                    "files must be text without NUL, at most 64 KiB each",
                ));
            }
            size += text.len();
        }
        if size > MAX_PACK_BYTES {
            return Err(invalid("file contents exceed 128 KiB per skill"));
        }
        let summary = header(&self.name, &self.skill_md)?;
        let pack = Pack {
            root_only: summary.root_only,
            skill_md: self.skill_md,
            companions: self.companions,
        };
        Ok((summary, pack))
    }
}

impl Pack {
    pub fn read(&self, path: &str) -> Result<Value, KernelError> {
        let text = if path == SKILL_MD {
            &self.skill_md
        } else {
            self.companions
                .get(path)
                .ok_or_else(|| KernelError::plugin("not_found", "companion not found"))?
        };
        Ok(json!({"text":text, "companions": self.companions.keys().collect::<Vec<_>>() }))
    }
}
