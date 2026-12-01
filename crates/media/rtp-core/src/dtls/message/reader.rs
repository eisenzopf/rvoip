//! Bounds-checked reader for DTLS wire structures.
//!
//! Every read checks that the bytes are present before it consumes them and
//! returns [`Error::PacketTooShort`] otherwise, so a parser built on this
//! reader cannot panic on truncated or over-claimed input.

use crate::dtls::Result;
use crate::error::Error;

/// A cursor over a byte slice whose reads fail instead of panicking.
#[derive(Debug, Clone)]
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Start reading at the beginning of `data`.
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Number of unread bytes.
    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    /// True when every byte has been read.
    pub(crate) fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// Fail unless every byte has been read.
    pub(crate) fn expect_end(&self, what: &str) -> Result<()> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(Error::InvalidPacket(format!(
                "{what} has {} trailing bytes",
                self.remaining()
            )))
        }
    }

    /// Read exactly `len` bytes.
    pub(crate) fn bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.data.len())
            .ok_or(Error::PacketTooShort)?;
        let out = self.data.get(self.pos..end).ok_or(Error::PacketTooShort)?;
        self.pos = end;
        Ok(out)
    }

    /// Read a fixed-size array.
    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.bytes(N)?);
        Ok(out)
    }

    /// Read one byte.
    pub(crate) fn u8(&mut self) -> Result<u8> {
        let [value] = self.array::<1>()?;
        Ok(value)
    }

    /// Read a big-endian `u16`.
    pub(crate) fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.array::<2>()?))
    }

    /// Read a big-endian 24-bit integer.
    pub(crate) fn u24(&mut self) -> Result<u32> {
        let [hi, mid, lo] = self.array::<3>()?;
        Ok(u32::from_be_bytes([0, hi, mid, lo]))
    }

    /// Read an `opaque<0..2^8-1>` vector: a one-byte length, then the bytes.
    pub(crate) fn vec_u8(&mut self) -> Result<&'a [u8]> {
        let len = usize::from(self.u8()?);
        self.bytes(len)
    }

    /// Read an `opaque<0..2^16-1>` vector: a two-byte length, then the bytes.
    pub(crate) fn vec_u16(&mut self) -> Result<&'a [u8]> {
        let len = usize::from(self.u16()?);
        self.bytes(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_fail_instead_of_panicking_past_the_end() {
        let mut reader = Reader::new(&[0x01, 0x02, 0x03]);
        assert_eq!(reader.u16().unwrap(), 0x0102);
        assert!(matches!(reader.u16(), Err(Error::PacketTooShort)));
        // A failed read consumes nothing.
        assert_eq!(reader.remaining(), 1);
        assert_eq!(reader.u8().unwrap(), 0x03);
        assert!(matches!(reader.u8(), Err(Error::PacketTooShort)));
        assert!(matches!(
            reader.bytes(usize::MAX),
            Err(Error::PacketTooShort)
        ));
        reader.expect_end("test").unwrap();
    }

    #[test]
    fn length_prefixed_vectors_check_the_claimed_length() {
        assert!(matches!(
            Reader::new(&[0x05, 0x01]).vec_u8(),
            Err(Error::PacketTooShort)
        ));
        assert!(matches!(
            Reader::new(&[0xff, 0xff, 0x00]).vec_u16(),
            Err(Error::PacketTooShort)
        ));
        let mut reader = Reader::new(&[0x00, 0x02, 0xaa, 0xbb, 0xcc]);
        assert_eq!(reader.vec_u16().unwrap(), &[0xaa, 0xbb]);
        assert!(reader.expect_end("test").is_err());
    }
}
