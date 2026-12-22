//! Check whether PhotoCraft's standalone parser preserves a PSD or PSB byte for byte.
use std::path::Path;
use std::process::ExitCode;

use photocraft_psd::PsdFile;

fn check(path: &Path) -> Result<(), String> {
    let original = std::fs::read(path).map_err(|e| format!("read: {e}"))?;
    let file = PsdFile::from_bytes(&original).map_err(|e| format!("parse: {e}"))?;
    let rewritten = file.to_bytes().map_err(|e| format!("serialize: {e}"))?;
    if original != rewritten {
        let offset = original.iter().zip(&rewritten).position(|(a, b)| a != b).unwrap_or(original.len().min(rewritten.len()));
        return Err(format!("first difference at byte {offset} ({} input bytes, {} rewritten bytes)", original.len(), rewritten.len()));
    }
    println!("{}: byte-identical ({} bytes, {} layer records)", path.display(), original.len(), file.layers().len());
    Ok(())
}

fn main() -> ExitCode {
    let mut paths = std::env::args_os().skip(1).peekable();
    if paths.peek().is_none() || paths.peek().is_some_and(|arg| arg == "--help" || arg == "-h") {
        println!("Usage: psd-check <file.psd|file.psb>...");
        return if paths.peek().is_none() { ExitCode::from(2) } else { ExitCode::SUCCESS };
    }
    let mut status = ExitCode::SUCCESS;
    for path in paths {
        let path = Path::new(&path);
        if let Err(e) = check(path) {
            eprintln!("{}: {e}", path.display());
            status = ExitCode::FAILURE;
        }
    }
    status
}
