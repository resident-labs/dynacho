use std::collections::BTreeMap;

use nacho_kernel::KernelError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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

fn description_ok(text: &str) -> bool {
    (1..300).contains(&text.len())
        && text
            .bytes()
            .all(|b| b == b' ' || (b.is_ascii_graphic() && !matches!(b, b'<' | b'>')))
}

pub(crate) fn header(name: &str, md: &str) -> Result<Header, KernelError> {
    check_name(name)?;
    let mut lines = md.lines();
    if lines.next() != Some("---") {
        return Err(invalid("SKILL.md must start with --- frontmatter"));
    }
    let mut fields = BTreeMap::new();
    loop {
        match lines.next() {
            Some("---") => break,
            Some(line) => {
                let (key, value) = line
                    .split_once(": ")
                    .ok_or_else(|| invalid("expected key: value in frontmatter"))?;
                if !matches!(key, "name" | "description" | "dyna-audience")
                    || fields.insert(key, value).is_some()
                {
                    return Err(invalid("unknown or duplicate frontmatter field"));
                }
            }
            None => return Err(invalid("unclosed frontmatter")),
        }
    }
    if fields.get("name").copied() != Some(name) {
        return Err(invalid("frontmatter name must match the skill name"));
    }
    let description = fields.get("description").filter(|d| description_ok(d) && !d.trim().is_empty()).ok_or_else(|| invalid("expected a printable one-line description under 300 characters, without angle brackets"))?;
    let root_only = match fields.get("dyna-audience").copied() {
        None | Some("all") => false,
        Some("root") => true,
        _ => return Err(invalid("dyna-audience must be root or all")),
    };
    if !lines.any(|line| !line.trim().is_empty()) {
        return Err(invalid("missing procedure after frontmatter"));
    }
    Ok(Header {
        name: name.into(),
        description: description.trim().into(),
        root_only,
    })
}

impl Save {
    pub fn validate(self) -> Result<(Header, Pack), KernelError> {
        if self.companions.len() > 16 {
            return Err(invalid("at most 16 companion files are allowed"));
        }
        let mut size = 0;
        for (path, text) in self
            .companions
            .iter()
            .map(|(k, v)| (Some(k), v))
            .chain(std::iter::once((None, &self.skill_md)))
        {
            if let Some(path) = path {
                check_path(path)?;
                if path == SKILL_MD {
                    return Err(invalid("SKILL.md is not a companion"));
                }
            }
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
        Ok((
            summary.clone(),
            Pack {
                root_only: summary.root_only,
                skill_md: self.skill_md,
                companions: self.companions,
            },
        ))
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
