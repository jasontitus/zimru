//! MD5 (RFC 1321), the checksum at the end of a ZIM file.
//!
//! Each of MD5's 64 steps needs the result of the one before it, so a large
//! file's checksum cannot be split among threads, and its speed depends only on
//! how few operations lie between one step's result and the next. Two choices
//! here keep that path short. The second round's function is written as two
//! terms, of which only one uses the newest value. The constants are read
//! through a reference that is opaque to the compiler, which would otherwise
//! add each one last, after the newest value, where it costs a cycle per step.
use std::hint::black_box;

/// `floor(2^32 * abs(sin(i + 1)))`.
static SINES: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// An MD5 computation in progress.
pub struct Context {
    state: [u32; 4],
    /// Input bytes so far; the last `len % 64` of them wait in `pending`.
    len: u64,
    pending: [u8; 64],
}

impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

impl Context {
    pub fn new() -> Self {
        Context {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            len: 0,
            pending: [0; 64],
        }
    }

    /// Adds `data` to the input.
    pub fn consume(&mut self, data: impl AsRef<[u8]>) {
        let mut data = data.as_ref();
        let held = (self.len % 64) as usize;
        self.len = self.len.wrapping_add(data.len() as u64);
        if held != 0 {
            let (head, rest) = data.split_at(data.len().min(64 - held));
            self.pending[held..held + head.len()].copy_from_slice(head);
            if held + head.len() < 64 {
                return;
            }
            blocks(&mut self.state, &self.pending);
            data = rest;
        }
        let (whole, tail) = data.split_at(data.len() - data.len() % 64);
        blocks(&mut self.state, whole);
        self.pending[..tail.len()].copy_from_slice(tail);
    }

    /// The digest of all input.
    pub fn finalize(mut self) -> [u8; 16] {
        let bits = self.len.wrapping_mul(8);
        let held = (self.len % 64) as usize;
        // One marker byte, then zeros up to 8 bytes short of a whole block.
        let mut end = [0; 72];
        end[0] = 0x80;
        let zeros = (119 - held) % 64;
        end[1 + zeros..9 + zeros].copy_from_slice(&bits.to_le_bytes());
        self.consume(&end[..9 + zeros]);
        let mut digest = [0; 16];
        for (out, word) in digest.as_chunks_mut().0.iter_mut().zip(self.state) {
            *out = word.to_le_bytes();
        }
        digest
    }
}

/// For `std::io::copy`.
impl std::io::Write for Context {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.consume(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The MD5 digest of `data`.
pub fn compute(data: impl AsRef<[u8]>) -> [u8; 16] {
    let mut context = Context::new();
    context.consume(data);
    context.finalize()
}

/// Runs the whole 64-byte blocks of `data` through the compression function.
fn blocks(state: &mut [u32; 4], data: &[u8]) {
    let sines: &[u32; 64] = black_box(&SINES);
    let mut s = *state;
    for block in data.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (word, bytes) in m.iter_mut().zip(block.as_chunks().0) {
            *word = u32::from_le_bytes(*bytes);
        }
        // `x` is the part of each sum that does not depend on `b`, the newest value.
        let mut t = s;
        t = round(t, &m, sines, 0, (1, 0), [7, 12, 17, 22], |x, b, c, d| {
            x.wrapping_add(d ^ (b & (c ^ d)))
        });
        t = round(t, &m, sines, 1, (5, 1), [5, 9, 14, 20], |x, b, c, d| {
            x.wrapping_add(c & !d).wrapping_add(b & d)
        });
        t = round(t, &m, sines, 2, (3, 5), [4, 11, 16, 23], |x, b, c, d| {
            x.wrapping_add(b ^ (c ^ d))
        });
        t = round(t, &m, sines, 3, (7, 0), [6, 10, 15, 21], |x, b, c, d| {
            x.wrapping_add(c ^ (b | !d))
        });
        for (s, t) in s.iter_mut().zip(t) {
            *s = s.wrapping_add(t);
        }
    }
    *state = s;
}

/// Sixteen steps. Step `i` reads message word `i * mul + add` (mod 16).
#[inline(always)]
fn round(
    [mut a, mut b, mut c, mut d]: [u32; 4],
    m: &[u32; 16],
    sines: &[u32; 64],
    number: usize,
    (mul, add): (usize, usize),
    turn: [u32; 4],
    f: impl Fn(u32, u32, u32, u32) -> u32,
) -> [u32; 4] {
    let step = |a: u32, b: u32, c: u32, d: u32, i: usize| {
        let word = m[(i * mul + add) % 16].wrapping_add(sines[number * 16 + i]);
        f(a.wrapping_add(word), b, c, d)
            .rotate_left(turn[i % 4])
            .wrapping_add(b)
    };
    for i in (0..16).step_by(4) {
        a = step(a, b, c, d, i);
        d = step(d, a, b, c, i + 1);
        c = step(c, d, a, b, i + 2);
        b = step(b, c, d, a, i + 3);
    }
    [a, b, c, d]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_1321_test_suite() {
        for (input, digest) in [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("a", "0cc175b9c0f1b6a831c399e269772661"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
        ] {
            assert_eq!(hex::encode(compute(input)), digest, "{input:?}");
        }
    }

    #[test]
    fn agrees_with_the_md5_crate_however_the_input_is_split() {
        let data: Vec<u8> = (0..700u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 21) as u8)
            .collect();
        for len in 0..data.len() {
            let data = &data[..len];
            assert_eq!(compute(data), ::md5::compute(data).0, "{len} bytes");
        }
        for first in 0..200 {
            for second in [0, 1, 55, 56, 63, 64, 65, 129] {
                let mut context = Context::new();
                context.consume(&data[..first]);
                context.consume(&data[first..first + second]);
                context.consume(&data[first + second..]);
                assert_eq!(
                    context.finalize(),
                    ::md5::compute(&data).0,
                    "{first} + {second}"
                );
            }
        }
    }
}
