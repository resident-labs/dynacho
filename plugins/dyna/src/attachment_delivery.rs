use std::collections::{BTreeMap, BTreeSet};

use dyna_room::types::{AttachmentRef, Delivery, DeliveryState};
use serde::{Deserialize, Serialize};

use crate::attachments::{MAX_BATCH_RAW_BYTES, MAX_FILE_RAW_BYTES};

mod stage;
pub use stage::{AttachmentBatch, AttachmentImport, AttachmentImportResult, AttachmentTransfer};
pub(crate) use stage::{offer, snapshot, stage};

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
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    claimed: BTreeSet<u64>,
}

impl DeliveryFiles {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty() && self.claimed.is_empty()
    }

    pub(crate) fn finish_turn(&mut self, deliveries: &[Delivery]) {
        if !self.claimed.is_empty() {
            self.claimed = deliveries
                .iter()
                .filter(|d| d.state == DeliveryState::Pending && self.claimed.contains(&d.seq))
                .map(|d| d.seq)
                .collect();
        }
    }

    pub(crate) fn retain_claims<'a>(
        &mut self,
        claims: impl Iterator<Item = (u64, &'a [AttachmentRef])>,
    ) {
        let mut posts = BTreeMap::new();
        for (seq, refs) in claims {
            if !refs.is_empty()
                && !self.claimed.contains(&seq)
                && let Some(files) = distinct_files(seq, refs)
            {
                posts.insert(seq, files);
            }
        }
        self.claimed.extend(posts.keys().copied());
        if posts.is_empty() {
            return;
        }
        let (mut keep, others): (Vec<_>, _) = self.files.drain(..).partition(|f| f.pending);
        for file in others {
            posts.entry(file.seq).or_default().push(file);
        }
        for mut post in posts.into_values().rev() {
            post.retain(|f| !keep.iter().any(|kept| kept.id == f.id));
            if keep.len() + post.len() <= MAX_FILES
                && keep.iter().chain(&post).map(|f| f.size).sum::<u64>()
                    <= MAX_BATCH_RAW_BYTES as u64
            {
                keep.extend(post);
            }
        }
        self.files = keep;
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
