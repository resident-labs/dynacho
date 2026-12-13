use std::collections::BTreeMap;

use dyna_room::types::AttachmentRef;
use serde::{Deserialize, Serialize};

use crate::attachments::{MAX_BATCH_RAW_BYTES, MAX_FILE_RAW_BYTES};

mod stage;
pub use stage::{AttachmentBatch, AttachmentImport, AttachmentImportResult, AttachmentTransfer};
pub(crate) use stage::{offer, snapshot, stage, stage_key};

const MAX_FILES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct File {
    seq: u64,
    id: String,
    path: String,
    size: u64,
    pending: bool,
}

impl File {
    fn claimed(seq: u64, item: &AttachmentRef) -> Option<Self> {
        let id = &item.id;
        if item.size_bytes > MAX_FILE_RAW_BYTES as u64
            || id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        let name: String = item
            .name
            .chars()
            .take(200)
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if name.is_empty() || matches!(name.as_str(), "." | "..") {
            return None;
        }
        Some(Self {
            seq,
            id: id.clone(),
            path: format!(".attachments/{id}/{name}"),
            size: item.size_bytes,
            pending: false,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct DeliveryFiles {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<File>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    groups: BTreeMap<u64, Vec<String>>,
}

impl DeliveryFiles {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub(crate) fn retain_claims<'a>(
        &mut self,
        claims: impl Iterator<Item = (u64, &'a [AttachmentRef])>,
    ) {
        let mut posts: BTreeMap<_, _> = claims
            .filter_map(|(seq, refs)| distinct_files(seq, refs).map(|files| (seq, files)))
            .collect();
        if posts.is_empty() {
            return;
        }
        for (seq, ids) in std::mem::take(&mut self.groups) {
            let files = ids
                .iter()
                .filter_map(|id| self.files.iter().find(|f| &f.id == id).cloned())
                .collect();
            posts.insert(seq, files);
        }
        self.files.retain(|f| f.pending);
        for (seq, post) in posts.into_iter().rev() {
            self.select_post(seq, post);
        }
    }

    fn select_post(&mut self, seq: u64, post: Vec<File>) {
        let missing: Vec<_> = post
            .iter()
            .filter(|f| !self.files.iter().any(|kept| kept.id == f.id))
            .collect();
        if missing.is_empty() || self.files.len() + missing.len() > MAX_FILES {
            return;
        }
        let size = self.files.iter().map(|f| f.size).sum::<u64>()
            + missing.iter().map(|f| f.size).sum::<u64>();
        if size <= MAX_BATCH_RAW_BYTES as u64 {
            self.files
                .extend(missing.into_iter().map(|f| File { seq, ..f.clone() }));
            self.groups
                .insert(seq, post.into_iter().map(|f| f.id).collect());
        }
    }

    fn retire(&mut self, staged: &[File]) {
        self.files.retain(|f| !staged.contains(f));
        self.groups.retain(|_, ids| {
            ids.retain(|id| self.files.iter().any(|f| &f.id == id));
            !ids.is_empty()
        });
    }
}

fn distinct_files(seq: u64, refs: &[AttachmentRef]) -> Option<Vec<File>> {
    let mut files = Vec::<File>::new();
    for item in refs {
        if !files.iter().any(|f| f.id == item.id) {
            if files.len() == MAX_FILES {
                return None;
            }
            files.push(File::claimed(seq, item)?);
        }
    }
    Some(files)
}

#[cfg(test)]
mod tests;
