use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutsideOrigin {
    Trusted,
    GitHub(String),
}

pub fn wrap_outside(origin: &OutsideOrigin, text: &str) -> String {
    match origin {
        OutsideOrigin::Trusted => text.to_string(),
        OutsideOrigin::GitHub(author) => {
            let safe = text.replace("</outside>", "‹/outside>");
            format!("<outside source=\"github\" author=\"@{author}\">\n{safe}\n</outside>")
        }
    }
}
