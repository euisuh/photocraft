//! Check whether PhotoCraft's standalone parser preserves a PSD or PSB byte for byte.
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::process::ExitCode;

#[cfg(not(target_arch = "wasm32"))]
use photocraft_psd::check::{DEFAULT_MAX_BYTES, roundtrip};

#[cfg(not(target_arch = "wasm32"))]
const USAGE: &str = "Usage: psd-check [--max-bytes N] <file.psd|file.psb>...";

#[cfg(not(target_arch = "wasm32"))]
fn check(path: &Path, max_bytes: usize) -> Result<(), String> {
    let report = roundtrip(path, max_bytes)?;
    if let Some(offset) = report.first_difference {
        return Err(format!("first difference at byte {offset} ({} input bytes, {} rewritten bytes)", report.input_bytes, report.rewritten_bytes));
    }
    if let Some(error) = report.layer_error {
        return Err(format!("PSD layer records could not be read: {error}"));
    }
    println!("{}: byte-identical ({} bytes, {} layer records)", path.display(), report.input_bytes, report.layer_records);
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> ExitCode {
    let mut paths = std::env::args_os().skip(1).peekable();
    if paths.peek().is_some_and(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let mut max_bytes = DEFAULT_MAX_BYTES;
    if paths.peek().is_some_and(|arg| arg == "--max-bytes") {
        paths.next();
        let Some(limit) = paths.next().and_then(|arg| arg.to_str()?.parse().ok()).filter(|&n| n > 0) else {
            eprintln!("--max-bytes needs a positive integer");
            return ExitCode::from(2);
        };
        max_bytes = limit;
    }
    if paths.peek().is_none() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let mut status = ExitCode::SUCCESS;
    for path in paths {
        let path = Path::new(&path);
        if let Err(e) = check(path, max_bytes) {
            eprintln!("{}: {e}", path.display());
            status = ExitCode::FAILURE;
        }
    }
    status
}

#[cfg(target_arch = "wasm32")]
fn main() {}
