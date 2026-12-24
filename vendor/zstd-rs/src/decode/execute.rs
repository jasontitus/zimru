//! Sequence execution: literal copies and matches into the output, with the
//! caller's output limit and history bounds (frame output plus dictionary) enforced.
//!
//! The output vector is pre-sized with `SLACK` spare bytes past the logical end,
//! so short copies can move fixed 16-byte chunks ("wild copies") without per-byte
//! bounds logic; the caller truncates it to the logical length after the frame.
use crate::error::{Error, Result};
#[cfg(test)]
use crate::frame::BLOCK_MAX;
use alloc::vec::Vec;

/// Spare bytes kept past the logical end of the output (and of literal buffers).
pub const SLACK: usize = 32;

/// One decoded sequence: `ll` literals, then `ml` bytes from `offset` back.
#[derive(Clone, Copy, Default)]
pub struct Seq {
    pub ll: u32,
    pub ml: u32,
    pub offset: u32,
}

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
        // Grow by this block's output so far, not to its maximum, or a tiny
        // frame would zero 128 KiB.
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

    /// Executes `seqs` in order. It does what [`Exec::sequence`] does for each,
    /// but settles all bounds with one check and keeps the cursors in locals.
    /// A sequence that fails the check goes to `sequence`, which handles buffer
    /// growth, dictionary matches and every error.
    #[inline(never)]
    pub fn sequences(&mut self, lits: &[u8], lits_len: usize, seqs: &[Seq]) -> Result<()> {
        // Up to here a literal copy may read 16 bytes and a sequence write `SLACK` spare ones.
        let lits_end = lits_len.min(lits.len().saturating_sub(16));
        let mut seqs = seqs.iter();
        loop {
            let out_end = self.limit.min(self.block_end).min(self.buf.len().saturating_sub(SLACK));
            let (frame_start, window) = (self.frame_start, self.window);
            let buf = &mut self.buf[..];
            let (mut pos, mut lit_pos) = (self.pos, self.lit_pos);
            let slow = loop {
                let Some(s) = seqs.next() else { break None };
                let (ll, ml, offset) = (s.ll as usize, s.ml as usize, s.offset as usize);
                let (lit_end, from) = (lit_pos + ll, pos + ll);
                let end = from + ml;
                // An offset of 0 wraps, so it fails too.
                let history = (from - frame_start).min(window);
                if end > out_end || lit_end > lits_end || offset.wrapping_sub(1) >= history {
                    break Some(s);
                }
                buf[pos..pos + 16].copy_from_slice(&lits[lit_pos..lit_pos + 16]);
                if ll > 16 {
                    buf[pos + 16..from].copy_from_slice(&lits[lit_pos + 16..lit_end]);
                }
                if offset >= 16 {
                    // In 16-byte steps, so that a match overlapping itself reads
                    // what the steps before it wrote.
                    let at = from - offset;
                    let mut i = 0;
                    loop {
                        buf.copy_within(at + i..at + i + 16, from + i);
                        buf.copy_within(at + i + 16..at + i + 32, from + i + 16);
                        i += 32;
                        if i >= ml {
                            break;
                        }
                    }
                } else {
                    copy_near_match(buf, from, offset, ml);
                }
                (pos, lit_pos) = (end, lit_end);
            };
            (self.pos, self.lit_pos) = (pos, lit_pos);
            let Some(s) = slow else { return Ok(()) };
            self.slow_sequence(lits, lits_len, s)?;
        }
    }

    #[cold]
    #[inline(never)]
    fn slow_sequence(&mut self, lits: &[u8], lits_len: usize, s: &Seq) -> Result<()> {
        self.sequence(lits, lits_len, s.ll as usize, s.ml as usize, s.offset as usize)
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

/// [`copy_match`] for the rarer short offsets, kept out of the main loop.
#[inline(never)]
fn copy_near_match(buf: &mut [u8], pos: usize, offset: usize, len: usize) {
    copy_match(buf, pos, offset, len);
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
    fn a_batch_gives_the_same_output_and_error_as_single_sequences() {
        let mut x = 1u64;
        let mut below = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n) as u32
        };
        let lits: Vec<u8> = (0..4000u32).map(|i| (i * 31 >> 3) as u8).collect();
        let (mut finished, mut failed) = (0, 0);
        for round in 0..4000 {
            let mut produced = 20;
            let seqs: Vec<Seq> = (0..below(90))
                .map(|_| {
                    let ll = if below(4) == 0 { below(60) } else { below(17) };
                    let ml = 3 + if below(4) == 0 { below(200) } else { below(33) };
                    produced += ll;
                    // Mostly within the history; sometimes 0, in the dictionary, or too far back.
                    let offset = match below(60) {
                        0 => 0,
                        1 => produced + below(30),
                        2..=20 => 1 + below(20),
                        _ => 1 + below(produced as u64),
                    };
                    produced += ml;
                    Seq { ll, ml, offset }
                })
                .collect();
            let lits_len = if round % 3 == 0 {
                below(1500) as usize
            } else {
                lits.len() - below(40) as usize
            };
            let limit = if round % 3 == 1 {
                below(5000) as usize + 20
            } else {
                1 << 20
            };
            let run = |batch: bool| {
                // Sometimes with spare bytes past every limit already in place.
                let mut buf = alloc::vec![5; if round % 2 == 0 { 20 } else { 10_000 }];
                let mut ex = Exec::new(&mut buf, 20, 0, b"dictionary", limit, 2500, 1500, limit + 100);
                let r = if batch {
                    ex.sequences(&lits, lits_len, &seqs)
                } else {
                    seqs.iter().try_for_each(|s| {
                        ex.sequence(
                            &lits,
                            lits_len,
                            s.ll as usize,
                            s.ml as usize,
                            s.offset as usize,
                        )
                    })
                };
                let (pos, lit_pos) = (ex.pos, ex.lit_pos);
                buf.truncate(pos);
                (r, lit_pos, buf)
            };
            let one_by_one = run(false);
            assert_eq!(run(true), one_by_one, "round {round}");
            if one_by_one.0.is_ok() {
                finished += 1
            } else {
                failed += 1
            }
        }
        assert!(
            finished > 500 && failed > 500,
            "{finished} finished, {failed} failed"
        );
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
