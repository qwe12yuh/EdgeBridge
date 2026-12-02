// SPDX-License-Identifier: MIT

use std::fs::OpenOptions;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use edgebridge_core::manifest::{MAX_BYTES, verify_into};

fn main() -> ExitCode {
    match stage() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => ExitCode::from(2),
        Err(error) => {
            eprintln!("Staging failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn stage() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [output, size, hash] = args.as_slice() else {
        return Err(usage());
    };
    let output = PathBuf::from(output);
    let size = size
        .to_str()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value <= MAX_BYTES)
        .ok_or_else(usage)?;
    let hash = hash
        .to_str()
        .filter(|value| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or_else(usage)?;
    if !output.is_absolute() {
        return Err(usage());
    }
    // The parent guarantees a private staging directory and unlinks the
    // scratch path after either outcome, including forced process shutdown.
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(output)?;
    verify_into(io::stdin().lock(), file, size, hash)
}

fn usage() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: edgebridge-stage OUTPUT SIZE SHA256",
    )
}
