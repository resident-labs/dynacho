const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

#[derive(Default)]
pub(crate) struct LineBuffer {
    pending: Vec<u8>,
    prefix_checked: bool,
}

impl LineBuffer {
    pub(crate) fn push<E>(
        &mut self,
        bytes: &[u8],
        retained: Option<&mut Vec<u8>>,
        mut line: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut scan = self.pending.len();
        self.pending.extend_from_slice(bytes);
        if !self.prefix_checked {
            if self.pending.len() < UTF8_BOM.len() && UTF8_BOM.starts_with(&self.pending) {
                return Ok(());
            }
            self.prefix_checked = true;
            if self.pending.starts_with(UTF8_BOM) {
                self.pending.drain(..UTF8_BOM.len());
            }
            scan = 0;
        }
        if let Some(retained) = retained {
            retained.extend_from_slice(&self.pending[scan..]);
        }
        let mut start = 0;
        while let Some(offset) = self.pending[scan..].iter().position(|&b| b == b'\n') {
            let end = scan + offset;
            line(&self.pending[start..end])?;
            start = end + 1;
            scan = start;
        }
        self.pending.drain(..start);
        Ok(())
    }

    pub(crate) fn take_pending(&mut self, retained: Option<&mut Vec<u8>>) -> Vec<u8> {
        if !self.prefix_checked
            && let Some(retained) = retained
        {
            retained.extend_from_slice(&self.pending);
        }
        std::mem::take(&mut self.pending)
    }
}
