//! RFC 1952 gzip members used by the HTML importer.
use std::io;

use crc::{Crc, CRC_32_ISO_HDLC};
use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZFlush, MZStatus};

const CRC32: Crc<u32> = Crc::<u32>::new(&CRC_32_ISO_HDLC);

/// Upper bound on decompressed HTML output from `--inflateHtml` (256 MiB) so a
/// hostile or corrupted `.html` gzip bomb cannot exhaust host memory.
const MAX_INFLATED_HTML_BYTES: usize = 256 * 1024 * 1024;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> io::Result<&'a [u8]> {
    let (field, rest) = input
        .split_at_checked(len)
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    *input = rest;
    Ok(field)
}

fn header(input: &mut &[u8]) -> io::Result<()> {
    let start = *input;
    let fixed = take(input, 10)?;
    let flags = fixed[3];
    if fixed[..3] != [0x1f, 0x8b, 8] || flags & 0xe0 != 0 {
        return Err(invalid("invalid gzip header"));
    }

    if flags & 4 != 0 {
        let len = take(input, 2)?;
        take(input, u16::from_le_bytes([len[0], len[1]]) as usize)?;
    }
    for flag in [8, 16] {
        if flags & flag != 0 {
            // Preserve flate2's limit for each NUL-terminated filename or comment.
            let field = input.iter().take(65536).position(|&byte| byte == 0);
            match field {
                Some(len) => {
                    take(input, len + 1)?;
                }
                None if input.len() >= 65536 => return Err(invalid("gzip header field too long")),
                None => return Err(io::ErrorKind::UnexpectedEof.into()),
            }
        }
    }
    if flags & 2 != 0 {
        let covered = &start[..start.len() - input.len()];
        let checksum = (CRC32.checksum(covered) as u16).to_le_bytes();
        if take(input, 2)? != checksum {
            return Err(invalid("gzip header checksum mismatch"));
        }
    }
    Ok(())
}

pub(super) fn inflate_gzip(input: &[u8]) -> io::Result<Vec<u8>> {
    inflate_gzip_with_limit(input, MAX_INFLATED_HTML_BYTES)
}

fn inflate_gzip_with_limit(
    mut input: &[u8],
    max_output_bytes: usize,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut scratch = [0u8; 8192];
    let mut state = InflateState::new_boxed(DataFormat::Raw);
    loop {
        header(&mut input)?;
        let member_start = out.len();
        let mut checksum = CRC32.digest();
        loop {
            let result = inflate(&mut state, input, &mut scratch, MZFlush::None);
            let status = result
                .status
                .map_err(|_| invalid("invalid gzip deflate stream"))?;
            input = &input[result.bytes_consumed..];
            let new_len = out
                .len()
                .checked_add(result.bytes_written)
                .ok_or_else(|| invalid("inflated gzip HTML exceeds maximum size"))?;
            if new_len > max_output_bytes {
                return Err(invalid("inflated gzip HTML exceeds maximum size"));
            }
            out.try_reserve(result.bytes_written)
                .map_err(io::Error::other)?;
            let bytes = &scratch[..result.bytes_written];
            checksum.update(bytes);
            out.extend_from_slice(bytes);
            match status {
                MZStatus::StreamEnd => break,
                MZStatus::Ok if result.bytes_consumed != 0 || result.bytes_written != 0 => {}
                _ => return Err(invalid("incomplete gzip deflate stream")),
            }
        }
        let size = (out.len() - member_start) as u32;
        let trailer = take(&mut input, 8)?;
        if trailer[..4] != checksum.finalize().to_le_bytes() || trailer[4..] != size.to_le_bytes() {
            return Err(invalid("gzip member checksum or size mismatch"));
        }
        if input.is_empty() {
            return Ok(out);
        }
        state.reset(DataFormat::Raw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflate_gzip_enforces_output_limit() {
        // Two valid gzip members decoded in zimwriterfs_e2e total 40 bytes.
        let member = b"\x1f\x8b\x08\0\0\0\0\0\0\x03\xb3\x29\xb0\x0b\x4e\x4d\xce\xcf\
                       \x4b\x51\xc8\x4d\xcd\x4d\x4a\x2d\xd2\xb3\xd1\x2f\xb0\x03\x00\
                       \x82\x12\xf0\xbf\x15\0\0\0";
        assert_eq!(inflate_gzip_with_limit(member, 21).unwrap().len(), 21);
        let err = inflate_gzip_with_limit(member, 20).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("exceeds maximum size"));
    }
}
