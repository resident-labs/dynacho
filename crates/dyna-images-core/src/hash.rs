use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::error::ImageError;
use crate::types::{BaseImageRef, DEFAULT_SCOPE, FileEntry, ImageMeta, def_key};

pub fn tree_id(files: &BTreeMap<String, FileEntry>) -> Result<String, ImageError> {
    let mut hasher = Sha256::new();
    for (rel_path, entry) in files {
        let bytes = entry.bytes()?;
        let header = format!("{rel_path}\0{}\0{}\0", entry.executable, bytes.len());
        hasher.update(header.as_bytes());
        hasher.update(&bytes);
    }
    Ok(hex_encode(&hasher.finalize()))
}

pub fn image_tag(name: &str, resolved_base_tag: &str, tree_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(resolved_base_tag.as_bytes());
    hasher.update(b"\0");
    hasher.update(tree_id.as_bytes());
    format!("dyna-img-{name}:{}", hex_encode(&hasher.finalize()))
}

pub fn resolve_base_tag(
    defs: &BTreeMap<String, ImageMeta>,
    scope: &str,
    base: Option<&BaseImageRef>,
) -> Result<String, ImageError> {
    let mut visited = BTreeSet::new();
    resolve_base_inner(defs, scope, base, &mut visited)
}

pub fn resolve_image_tag(
    defs: &BTreeMap<String, ImageMeta>,
    meta: &ImageMeta,
) -> Result<String, ImageError> {
    let mut visited = BTreeSet::new();
    visited.insert(def_key(&meta.scope, &meta.name));
    let base_tag = resolve_base_inner(defs, &meta.scope, meta.base.as_ref(), &mut visited)?;
    Ok(image_tag(&meta.name, &base_tag, &meta.tree_id))
}

fn resolve_base_inner(
    defs: &BTreeMap<String, ImageMeta>,
    scope: &str,
    base: Option<&BaseImageRef>,
    visited: &mut BTreeSet<String>,
) -> Result<String, ImageError> {
    let Some(base_ref) = base else {
        return Ok(String::new());
    };
    let Some(found) = lookup_base_def(defs, scope, base_ref) else {
        return Ok(base_ref.image_ref_or_name.clone());
    };
    let key = def_key(&found.scope, &found.name);
    if !visited.insert(key.clone()) {
        return Err(ImageError::BaseCycle(key));
    }
    let parent_base_tag =
        resolve_base_inner(defs, &found.scope, found.base.as_ref(), visited)?;
    visited.remove(&key);
    Ok(image_tag(&found.name, &parent_base_tag, &found.tree_id))
}

pub fn lookup_base_def<'a>(
    defs: &'a BTreeMap<String, ImageMeta>,
    scope: &str,
    base_ref: &BaseImageRef,
) -> Option<&'a ImageMeta> {
    if let Some(explicit_scope) = base_ref.scope.as_deref() {
        let normalized = if explicit_scope.is_empty() {
            DEFAULT_SCOPE
        } else {
            explicit_scope
        };
        return defs.get(&def_key(normalized, &base_ref.image_ref_or_name));
    }
    defs.get(&def_key(scope, &base_ref.image_ref_or_name))
        .or_else(|| {
            if scope != DEFAULT_SCOPE {
                defs.get(&def_key(DEFAULT_SCOPE, &base_ref.image_ref_or_name))
            } else {
                None
            }
        })
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
