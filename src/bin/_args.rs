//! Command-line argument intake shared by every binary.
use std::process::ExitCode;

/// The process arguments, program name included. `std::env::args` panics on
/// an argument that is not valid UTF-8; report it as a usage error instead.
pub fn utf8_args(tool: &str) -> Result<Vec<String>, ExitCode> {
    std::env::args_os()
        .map(|arg| {
            arg.into_string().map_err(|arg| {
                eprintln!("{tool}: argument is not valid UTF-8: {arg:?}");
                ExitCode::from(2)
            })
        })
        .collect()
}
