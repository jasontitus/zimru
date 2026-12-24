//! Sequence decoding tables: FSE states fused with each code's baseline and extra bits.
use super::tables::{LL_CODES, ML_CODES};
use crate::error::{Error, Result};
use crate::fse::{dtable, Norm};
use alloc::boxed::Box;

/// Which of the three sequence symbol streams a table decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    LiteralLength,
    Offset,
    MatchLength,
}

impl Kind {
    pub fn max_symbols(self) -> usize {
        match self {
            Kind::LiteralLength => 36,
            Kind::Offset => super::tables::MAX_OF_CODE + 1,
            Kind::MatchLength => 53,
        }
    }

    pub fn max_log(self) -> u32 {
        match self {
            Kind::LiteralLength => super::tables::LL_MAX_LOG,
            Kind::Offset => super::tables::OF_MAX_LOG,
            Kind::MatchLength => super::tables::ML_MAX_LOG,
        }
    }

    #[inline(always)]
    fn code(self, c: u8) -> (u32, u8) {
        match self {
            Kind::LiteralLength => LL_CODES[c as usize],
            Kind::MatchLength => ML_CODES[c as usize],
            Kind::Offset => (1u32 << c, c),
        }
    }
}

/// One table entry packed into a word, so the decode loop loads it at once and
/// keeps it in one register: baseline (32 bits), next state (16), state bits (8)
/// and extra bits (8), from the lowest bit up.
#[derive(Clone, Copy, Default, Debug)]
pub struct SeqEntry(u64);

impl SeqEntry {
    fn new(base: u32, next: u16, nb_bits: u8, add_bits: u8) -> SeqEntry {
        SeqEntry(base as u64 | (next as u64) << 32 | (nb_bits as u64) << 48 | (add_bits as u64) << 56)
    }

    /// Value of the code before its extra bits are added.
    #[inline(always)]
    pub fn base(self) -> u32 {
        self.0 as u32
    }

    /// Next state before its `nb_bits` bits are added.
    #[inline(always)]
    pub fn next(self) -> usize {
        (self.0 >> 32) as u16 as usize
    }

    #[inline(always)]
    pub fn nb_bits(self) -> u32 {
        (self.0 >> 48) as u8 as u32
    }

    #[inline(always)]
    pub fn add_bits(self) -> u32 {
        (self.0 >> 56) as u32
    }
}

/// Entries in the largest table (9-bit states); fixed so lookups need no bounds check.
const TABLE: usize = 1 << super::tables::LL_MAX_LOG;
const _: () = assert!(super::tables::ML_MAX_LOG <= super::tables::LL_MAX_LOG && super::tables::OF_MAX_LOG <= super::tables::LL_MAX_LOG);

/// A decoding table for one sequence stream (the first `1 << log` entries are in use).
#[derive(Clone, Debug)]
pub struct SeqTable {
    e: Box<[SeqEntry; TABLE]>,
    pub log: u32,
}

impl Default for SeqTable {
    fn default() -> Self {
        SeqTable { e: Box::new([SeqEntry::default(); TABLE]), log: 0 }
    }
}

impl SeqTable {
    /// The entry for `state`, which is below `1 << log` in a valid table.
    #[inline(always)]
    pub fn at(&self, state: usize) -> SeqEntry {
        self.e[state & (TABLE - 1)]
    }

    /// Rebuilds `self` from a distribution, reusing the allocation.
    pub fn build(&mut self, norm: &Norm, kind: Kind) -> Result<()> {
        if norm.symbols > kind.max_symbols() || norm.log > kind.max_log() {
            return Err(Error::Corrupt("sequence table out of range"));
        }
        let mut entries = self.e.iter_mut();
        dtable::build_with(norm, |d| {
            let (base, add_bits) = kind.code(d.symbol);
            if let Some(e) = entries.next() {
                *e = SeqEntry::new(base, d.base, d.nb_bits, add_bits);
            }
        })?;
        self.log = norm.log;
        Ok(())
    }

    /// Rebuilds `self` as a single-symbol (RLE mode) table.
    pub fn rle(&mut self, symbol: u8, kind: Kind) -> Result<()> {
        if symbol as usize >= kind.max_symbols() {
            return Err(Error::Corrupt("RLE sequence code out of range"));
        }
        let (base, add_bits) = kind.code(symbol);
        self.e[0] = SeqEntry::new(base, 0, 0, add_bits);
        self.log = 0;
        Ok(())
    }
}
