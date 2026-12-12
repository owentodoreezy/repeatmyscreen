//! Чтение битов старшим вперёд, как в потоках AAC.

use super::EldError;

pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn bits_left(&self) -> isize {
        (self.data.len() * 8) as isize - self.pos as isize
    }

    pub fn bit(&mut self) -> Result<u32, EldError> {
        let byte = *self.data.get(self.pos / 8).ok_or(EldError::Truncated)?;
        let b = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Ok(u32::from(b))
    }

    /// До 32 битов.
    pub fn read(&mut self, n: u32) -> Result<u32, EldError> {
        debug_assert!(n <= 32);
        if self.bits_left() < n as isize {
            return Err(EldError::Truncated);
        }
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Ok(v)
    }

    pub fn flag(&mut self) -> Result<bool, EldError> {
        Ok(self.bit()? == 1)
    }

    pub fn skip(&mut self, n: usize) -> Result<(), EldError> {
        if self.bits_left() < n as isize {
            return Err(EldError::Truncated);
        }
        self.pos += n;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_msb_first() {
        let mut r = BitReader::new(&[0b1010_0000, 0xff]);
        assert_eq!(r.read(3).unwrap(), 0b101);
        assert_eq!(r.read(5).unwrap(), 0);
        assert_eq!(r.read(8).unwrap(), 0xff);
        assert_eq!(r.bits_left(), 0);
        assert_eq!(r.read(1), Err(EldError::Truncated));
    }
}
