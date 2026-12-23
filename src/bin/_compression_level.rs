//! `--compression-level` validation shared by the writing binaries.
use zimru::Compression;

/// Reject levels outside the range `--help` documents for the codec; the
/// writer itself would silently clamp them.
pub fn validate(compression: Compression, level: i32) -> Result<(), String> {
    let (name, range) = match compression {
        Compression::Zstd => ("zstd", 0..=22), // 0 is the codec default
        Compression::Xz => ("xz", 0..=9),
        Compression::None => return Ok(()), // nothing to tune
    };
    if range.contains(&level) {
        Ok(())
    } else {
        Err(format!(
            "--compression-level for {name} must be between {} and {}; got `{level}`",
            range.start(),
            range.end()
        ))
    }
}
