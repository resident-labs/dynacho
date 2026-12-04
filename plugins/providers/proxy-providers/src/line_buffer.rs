/// Frames LF-delimited bytes without decoding a possibly split UTF-8 character.
/// Readers decide how to interpret each line and any buffered tail at EOF.
#[derive(Default)]
pub(crate) struct LineBuffer(Vec<u8>);

impl LineBuffer {
    pub(crate) fn push<E>(
        &mut self,
        bytes: &[u8],
        mut line: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut scan = self.0.len();
        self.0.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(offset) = self.0[scan..].iter().position(|&b| b == b'\n') {
            let end = scan + offset;
            line(&self.0[start..end])?;
            start = end + 1;
            scan = start;
        }
        self.0.drain(..start);
        Ok(())
    }

    pub(crate) fn take_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0)
    }
}
