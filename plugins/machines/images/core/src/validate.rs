use std::collections::BTreeMap;

use crate::error::ImageError;
use crate::types::{
    CONTAINERFILE, FileEntry, ImageMeta, MAX_IMAGE_BYTES, MAX_IMAGES_PER_ROOM, MAX_ROOM_BYTES,
};

pub fn validate_name(name: &str) -> Result<(), ImageError> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(ImageError::InvalidName(name.to_owned()));
    }
    if !is_lower_alnum(bytes[0]) {
        return Err(ImageError::InvalidName(name.to_owned()));
    }
    if bytes
        .iter()
        .skip(1)
        .all(|&b| is_lower_alnum(b) || matches!(b, b'_' | b'.' | b'-'))
    {
        Ok(())
    } else {
        Err(ImageError::InvalidName(name.to_owned()))
    }
}

pub fn validate_scope(scope: &str) -> Result<(), ImageError> {
    let bytes = scope.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return Err(ImageError::InvalidScope(scope.to_owned()));
    }
    if bytes
        .iter()
        .all(|&b| b > 0x20 && b != 0x7f && b != b':' && b != b'/' && b != b'\\')
    {
        Ok(())
    } else {
        Err(ImageError::InvalidScope(scope.to_owned()))
    }
}

pub fn validate_build_arg(arg: &str) -> Result<(), ImageError> {
    let bytes = arg.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(ImageError::InvalidBaseArg(arg.to_owned()));
    }
    let first_ok = bytes[0].is_ascii_alphabetic() || bytes[0] == b'_';
    let rest_ok = bytes
        .iter()
        .skip(1)
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_');
    if first_ok && rest_ok {
        Ok(())
    } else {
        Err(ImageError::InvalidBaseArg(arg.to_owned()))
    }
}

pub fn validate_path(path: &str) -> Result<(), ImageError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(ImageError::InvalidPath(path.to_owned()));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ImageError::InvalidPath(path.to_owned()));
        }
    }
    Ok(())
}

pub fn check_recipe(recipe: &str, base_arg: &str) -> Result<(), ImageError> {
    validate_build_arg(base_arg)?;
    let normalized = recipe.replace("\r\n", "\n");
    let first_line = normalized.split('\n').next().unwrap_or("");
    if is_parser_directive(first_line.trim()) {
        return Err(ImageError::InvalidRecipe(format!(
            "a parser directive is not allowed: {first_line:?}"
        )));
    }
    let instructions = collect_instructions(&normalized);
    let mut declared = false;
    let mut from_count = 0usize;
    for instruction in &instructions {
        let fields: Vec<&str> = instruction.split_whitespace().collect();
        let Some(&cmd) = fields.first() else {
            continue;
        };
        match cmd.to_ascii_uppercase().as_str() {
            "ARG" => {
                if from_count == 0 && fields.len() == 2 && fields[1] == base_arg {
                    declared = true;
                }
            }
            "FROM" => {
                check_from_instruction(&fields, base_arg, instruction)?;
                from_count += 1;
            }
            _ => {
                if from_count == 0 {
                    return Err(ImageError::InvalidRecipe(format!(
                        "only ARG may come before the first FROM: {instruction:?}"
                    )));
                }
            }
        }
    }
    if from_count == 0 || !declared {
        return Err(ImageError::InvalidRecipe(format!(
            "start with ARG {base_arg}, then FROM ${{{base_arg}}}"
        )));
    }
    Ok(())
}

pub fn validate_files(
    files: &BTreeMap<String, FileEntry>,
    base_arg: Option<&str>,
) -> Result<u64, ImageError> {
    let mut total_bytes = 0u64;
    for (path, entry) in files {
        validate_path(path)?;
        let decoded = entry.bytes()?;
        total_bytes = total_bytes.saturating_add(decoded.len() as u64);
    }
    if total_bytes > MAX_IMAGE_BYTES {
        return Err(ImageError::ImageTooLarge {
            bytes: total_bytes,
            limit: MAX_IMAGE_BYTES,
        });
    }
    let Some(recipe_entry) = files.get(CONTAINERFILE) else {
        return Err(ImageError::MissingContainerfile);
    };
    if let Some(arg) = base_arg {
        let recipe_bytes = recipe_entry.bytes()?;
        let recipe = String::from_utf8(recipe_bytes)
            .map_err(|err| ImageError::InvalidRecipe(err.to_string()))?;
        check_recipe(&recipe, arg)?;
    }
    Ok(total_bytes)
}

pub fn check_scope_limits(
    existing: &BTreeMap<String, ImageMeta>,
    scope: &str,
    name: &str,
    new_bytes: u64,
) -> Result<(), ImageError> {
    let mut count = 1usize;
    let mut total = new_bytes;
    for meta in existing.values() {
        if meta.scope == scope && meta.name != name {
            count += 1;
            total = total.saturating_add(meta.total_bytes);
        }
    }
    if count > MAX_IMAGES_PER_ROOM {
        return Err(ImageError::RoomImageLimit {
            count,
            limit: MAX_IMAGES_PER_ROOM,
        });
    }
    if total > MAX_ROOM_BYTES {
        return Err(ImageError::RoomByteLimit {
            bytes: total,
            limit: MAX_ROOM_BYTES,
        });
    }
    Ok(())
}

fn is_lower_alnum(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

fn is_parser_directive(trimmed_line: &str) -> bool {
    let Some(rest) = trimmed_line.strip_prefix('#') else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(first) = rest.chars().next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    let after_name =
        rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    after_name.trim_start().starts_with('=')
}

fn collect_instructions(normalized: &str) -> Vec<String> {
    let mut instructions = Vec::new();
    let mut joined = String::new();
    for raw in normalized.split('\n') {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(part) = line.strip_suffix('\\') {
            joined.push_str(part);
            joined.push(' ');
            continue;
        }
        joined.push_str(line);
        instructions.push(std::mem::take(&mut joined));
    }
    if !joined.is_empty() {
        instructions.push(joined);
    }
    instructions
}

fn check_from_instruction(
    fields: &[&str],
    base_arg: &str,
    instruction: &str,
) -> Result<(), ImageError> {
    let braced = format!("${{{base_arg}}}");
    let bare = format!("${base_arg}");
    let base_ok = fields
        .get(1)
        .is_some_and(|&target| target == braced || target == bare);
    let stage_ok = fields.len() == 2
        || (fields.len() == 4
            && fields
                .get(2)
                .is_some_and(|&kw| kw.eq_ignore_ascii_case("AS")));
    if base_ok && stage_ok {
        Ok(())
    } else {
        Err(ImageError::InvalidRecipe(format!(
            "every FROM must be FROM ${{{base_arg}}}, optionally AS a stage name: {instruction:?}"
        )))
    }
}
