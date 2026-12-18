//! Fixed-capacity transfer buffers owned by a peripheral wrapper.

use pictorus_internal::protocols::BUFF_SIZE_BYTES;

use crate::error::{FspError, Result};

/// A buffer an FSP transfer reads from or writes into.
///
/// FSP does not copy a transfer's data: the driver records the pointer and its
/// ISR walks it as the transfer proceeds. So a wrapper transfers through memory
/// it owns rather than through the slice the model handed it, and the memory
/// cannot be a growable buffer, which could reallocate out from under the ISR.
pub(crate) struct TransferBuffer {
    bytes: [u8; BUFF_SIZE_BYTES],
    len: usize,
}

impl core::fmt::Debug for TransferBuffer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TransferBuffer")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl TransferBuffer {
    pub(crate) const CAPACITY: usize = BUFF_SIZE_BYTES;

    pub(crate) const fn new() -> Self {
        Self {
            bytes: [0; BUFF_SIZE_BYTES],
            len: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    /// Replace the contents with the concatenation of `parts`, or fail and
    /// leave the buffer empty if they do not fit.
    pub(crate) fn fill_from(&mut self, parts: &[&[u8]]) -> Result<()> {
        self.len = 0;
        let total: usize = parts.iter().map(|part| part.len()).sum();
        if total > Self::CAPACITY {
            return Err(FspError::BUFFER_TOO_LARGE);
        }
        for part in parts {
            self.bytes[self.len..self.len + part.len()].copy_from_slice(part);
            self.len += part.len();
        }
        Ok(())
    }

    /// Make room for `len` bytes of incoming data, zeroed so that nothing from
    /// an earlier transfer survives into this one.
    pub(crate) fn resize_zeroed(&mut self, len: usize) -> Result<()> {
        if len > Self::CAPACITY {
            self.len = 0;
            return Err(FspError::BUFFER_TOO_LARGE);
        }
        self.bytes[..len].fill(0);
        self.len = len;
        Ok(())
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        self.bytes.as_mut_ptr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_from_concatenates() {
        let mut buffer = TransferBuffer::new();
        buffer.fill_from(&[&[1], &[2, 3]]).unwrap();
        assert_eq!(buffer.as_slice(), [1, 2, 3]);
    }

    #[test]
    fn oversized_contents_are_rejected_and_leave_it_empty() {
        let mut buffer = TransferBuffer::new();
        buffer.fill_from(&[&[1, 2]]).unwrap();

        let big = [0u8; TransferBuffer::CAPACITY];
        assert_eq!(
            buffer.fill_from(&[&[0x10], &big]),
            Err(FspError::BUFFER_TOO_LARGE)
        );
        assert!(buffer.as_slice().is_empty());

        buffer.fill_from(&[&[1, 2]]).unwrap();
        assert_eq!(
            buffer.resize_zeroed(TransferBuffer::CAPACITY + 1),
            Err(FspError::BUFFER_TOO_LARGE)
        );
        assert!(buffer.as_slice().is_empty());
    }

    #[test]
    fn resize_zeroed_clears_old_data() {
        let mut buffer = TransferBuffer::new();
        buffer.fill_from(&[&[7, 7, 7]]).unwrap();
        buffer.resize_zeroed(2).unwrap();
        assert_eq!(buffer.as_slice(), [0, 0]);
    }
}
