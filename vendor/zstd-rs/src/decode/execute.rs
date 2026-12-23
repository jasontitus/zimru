//! Sequence execution: literal copies and matches into the output, with the
//! caller's output limit and history bounds (frame output plus dictionary) enforced.
//!
//! The output vector is pre-sized with `SLACK` spare bytes past the logical end,
//! so short copies can move fixed 16-byte chunks ("wild copies") without per-byte
//! bounds logic; the caller truncates it to the logical length afterwards.
use crate::error::{Error, Result};
#[cfg(test)]
use crate::frame::BLOCK_MAX;
use alloc::vec::Vec;

/// Spare bytes kept past the logical end of the output (and of literal buffers).
pub const SLACK: usize = 32;

/// Execution context for one block.
pub struct Exec<'a> {
    buf: &'a mut Vec<u8>,
    /// Logical end of the output (next write position).
    pub pos: usize,
    frame_start: usize,
    window: usize,
    dict: &'a [u8],
    /// `pos` when this block started.
    block_start: usize,
    /// Largest `pos` the caller allows.
    limit: usize,
    /// Largest `pos` this block may reach (Block_Maximum_Size past its start).
    block_end: usize,
    allocation_limit: usize,
    /// Literals consumed so far in this block.
    lit_pos: usize,
}

impl<'a> Exec<'a> {
    /// Starts a block at `pos`. `buf` grows on demand (doubling the block's output, never past
    /// the block or caller cap), keeping `SLACK` writable bytes past the logical end.
    pub fn new(buf: &'a mut Vec<u8>, pos: usize, frame_start: usize, dict: &'a [u8], limit: usize, block_max: usize, window: usize, allocation_limit: usize) -> Self {
        Exec { buf, pos, frame_start, window, dict, block_start: pos, limit, allocation_limit, block_end: pos.saturating_add(block_max), lit_pos: 0 }
    }

    #[inline(always)]
    fn room(&mut self, n: usize) -> Result<()> {
        let end = self.pos.checked_add(n).ok_or(Error::OutputLimit)?;
        if end > self.limit {
            return Err(Error::OutputLimit);
        }
        if end > self.block_end {
            return Err(Error::Corrupt("block regenerates more than Block_Maximum_Size"));
        }
        if end.saturating_add(SLACK).min(self.allocation_limit) > self.buf.len() {
            self.grow(end)?;
        }
        Ok(())
    }

    #[cold]
    fn grow(&mut self, end: usize) -> Result<()> {
        let cap = self.limit.min(self.block_end);
        // The caller drops the unused tail after every block. Grow by this block's
        // output, not the whole buffer, or each tiny block would zero 128 KiB.
        let spare = (end - self.block_start).max(1024);
        let want = end.saturating_add(spare).min(cap).max(end);
        let want = want.saturating_add(SLACK).min(self.allocation_limit);
        super::reserve_output(self.buf, want, self.allocation_limit)?;
        self.buf.resize(want, 0);
        Ok(())
    }

    /// Executes one sequence. `lits` may be longer than `lits_len` (spare bytes).
    #[inline(always)]
    pub fn sequence(&mut self, lits: &[u8], lits_len: usize, ll: usize, ml: usize, offset: usize) -> Result<()> {
        self.room(ll + ml)?;
        let lit_end = self.lit_pos + ll;
        if lit_end > lits_len {
            return Err(Error::Corrupt("sequence uses more literals than decoded"));
        }
        let (p, lp) = (self.pos, self.lit_pos);
        if ll <= 16 && lp + 16 <= lits.len() && self.buf.len() - p >= 16 {
            let bytes = *lits[lp..].first_chunk::<16>().unwrap();
            *self.buf[p..].first_chunk_mut::<16>().unwrap() = bytes;
        } else {
            self.buf[p..p + ll].copy_from_slice(&lits[lp..lit_end]);
        }
        self.pos += ll;
        self.lit_pos = lit_end;
        let produced = self.pos - self.frame_start;
        // RFC 8878 §5. A dictionary can be reached beyond the frame
        // window only until the produced frame prefix exceeds that window.
        if offset == 0 || (offset > self.window && (offset <= produced || produced > self.window)) {
            return Err(Error::Corrupt("match offset exceeds frame history window"));
        }
        if offset > produced {
            return self.dict_match(offset, ml, produced);
        }
        copy_match(self.buf, self.pos, offset, ml);
        self.pos += ml;
        Ok(())
    }

    #[cold]
    fn dict_match(&mut self, offset: usize, ml: usize, produced: usize) -> Result<()> {
        let back = offset - produced;
        if back > self.dict.len() {
            return Err(Error::Corrupt("match offset beyond history"));
        }
        let start = self.dict.len() - back;
        let take = back.min(ml);
        let p = self.pos;
        self.buf[p..p + take].copy_from_slice(&self.dict[start..start + take]);
        self.pos += take;
        if ml > take {
            copy_match(self.buf, self.pos, offset, ml - take);
            self.pos += ml - take;
        }
        Ok(())
    }

    /// Appends the literals left after the last sequence.
    pub fn finish(&mut self, lits: &[u8], lits_len: usize) -> Result<()> {
        let rest = lits_len.checked_sub(self.lit_pos).ok_or(Error::Corrupt("literal cursor past end"))?;
        self.room(rest)?;
        let (p, lp) = (self.pos, self.lit_pos);
        self.buf[p..p + rest].copy_from_slice(&lits[lp..lits_len]);
        self.pos += rest;
        self.lit_pos = lits_len;
        Ok(())
    }
}

/// Copies `len` bytes from `offset` back to `pos` (overlap repeats the pattern).
/// Full-width copies use spare capacity unless the total output cap is reached.
#[inline(always)]
fn copy_match(buf: &mut [u8], pos: usize, offset: usize, len: usize) {
    let src = pos - offset;
    if buf.len() - (pos + len) < SLACK {
        // At the exact caller bound we cannot reserve spare bytes for wild
        // copies. Seed one period, then double the initialized prefix.
        let mut done = offset.min(len);
        buf.copy_within(src..src + done, pos);
        while done < len {
            let count = done.min(len - done);
            buf.copy_within(pos..pos + count, pos + done);
            done += count;
        }
    } else if offset >= 16 {
        // Load each lane by value before writing it. Later lanes may read
        // the bytes we just produced when the full match overlaps itself.
        let mut i = 0;
        while i < len {
            let bytes = *buf[src + i..].first_chunk::<16>().unwrap();
            *buf[pos + i..].first_chunk_mut::<16>().unwrap() = bytes;
            i += 16;
        }
    } else if offset >= 8 {
        let mut i = 0;
        while i < len {
            let bytes = *buf[src + i..].first_chunk::<8>().unwrap();
            *buf[pos + i..].first_chunk_mut::<8>().unwrap() = bytes;
            i += 8;
        }
    } else {
        // Seed 8 bytes one at a time (they overlap the source), then copy 8-byte
        // chunks from `d` back, the smallest multiple of `offset` that is >= 8:
        // the output is periodic, so the chunks repeat the pattern exactly.
        for k in 0..len.min(8) {
            buf[pos + k] = buf[src + k];
        }
        let d = offset * 8usize.div_ceil(offset);
        let mut i = 8;
        while i < len {
            let bytes = *buf[pos + i - d..].first_chunk::<8>().unwrap();
            *buf[pos + i..].first_chunk_mut::<8>().unwrap() = bytes;
            i += 8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dict: &[u8], lits: &[u8], seqs: &[(usize, usize, usize)], limit: usize) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        let mut ex = Exec::new(&mut buf, 0, 0, dict, limit, BLOCK_MAX, BLOCK_MAX, limit);
        for &(ll, ml, off) in seqs {
            ex.sequence(lits, lits.len(), ll, ml, off)?;
        }
        ex.finish(lits, lits.len())?;
        let end = ex.pos;
        buf.truncate(end);
        Ok(buf)
    }

    #[test]
    fn a_small_block_after_a_large_output_grows_the_buffer_a_little() {
        let pos = 1 << 20;
        let mut buf = alloc::vec![0; pos];
        let mut ex = Exec::new(&mut buf, pos, 0, &[], 2 * pos, BLOCK_MAX, BLOCK_MAX, 2 * pos);
        ex.sequence(&[1; 16], 16, 16, 16, 1).unwrap();
        ex.finish(&[1; 16], 16).unwrap();
        assert_eq!(ex.pos, pos + 32);
        assert!(buf.len() < pos + 4096, "zero-filled {} bytes for 32", buf.len() - pos);
    }

    #[test]
    fn match_copies_agree_with_bytewise_expansion_at_slack_boundary() {
        let prefix: Vec<u8> = (0..73).map(|i| (i * 47) as u8).collect();
        for offset in 1..=prefix.len() {
            for len in [1, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 129] {
                let mut expected = prefix.clone();
                for _ in 0..len {
                    expected.push(expected[expected.len() - offset]);
                }
                for spare in [0, SLACK - 1, SLACK, SLACK + 1] {
                    let mut buf = prefix.clone();
                    buf.resize(expected.len() + spare, 0xac);
                    copy_match(&mut buf, prefix.len(), offset, len);
                    assert_eq!(&buf[..expected.len()], expected, "offset={offset}, len={len}, spare={spare}");
                }
            }
        }
    }

    #[test]
    fn overlapping_and_dictionary_matches() {
        assert_eq!(run(b"", b"ab", &[(2, 5, 2)], 100).unwrap(), b"abababa");
        assert_eq!(run(b"XYZ", b"q", &[(1, 4, 3)], 100).unwrap(), b"qYZqY");
        let long: Vec<u8> = (0..40u8).collect();
        let out = run(b"", &long, &[(40, 50, 17), (0, 30, 9)], 1000).unwrap();
        let mut want = long.clone();
        for _ in 0..50 {
            want.push(want[want.len() - 17]);
        }
        for _ in 0..30 {
            want.push(want[want.len() - 9]);
        }
        assert_eq!(out, want);
    }

    #[test]
    fn history_window_and_external_dictionary_boundaries() {
        let mut buf = b"abcde".to_vec();
        let mut ex = Exec::new(&mut buf, 5, 0, b"", 8, 4, 4, 8);
        ex.sequence(&[], 0, 0, 3, 4).unwrap();
        assert_eq!(buf, b"abcdebcd");

        let mut buf = b"abcde".to_vec();
        let mut ex = Exec::new(&mut buf, 5, 0, b"", 8, 4, 4, 8);
        assert!(ex.sequence(&[], 0, 0, 3, 5).is_err());

        let mut buf = b"abcd".to_vec();
        let mut ex = Exec::new(&mut buf, 4, 0, b"wxyz", 7, 4, 4, 7);
        ex.sequence(&[], 0, 0, 3, 6).unwrap();
        assert_eq!(buf, b"abcdyza");

        let mut buf = b"abcde".to_vec();
        let mut ex = Exec::new(&mut buf, 5, 0, b"wxyz", 8, 4, 4, 8);
        assert!(ex.sequence(&[], 0, 0, 3, 7).is_err());
    }

    #[test]
    fn limits_enforced() {
        assert_eq!(run(b"", b"abcd", &[(2, 3, 1)], 4), Err(Error::OutputLimit));
        assert!(run(b"", b"ab", &[(2, 3, 3)], 100).is_err());
        assert!(run(b"", b"ab", &[(3, 3, 1)], 100).is_err());
    }
}
