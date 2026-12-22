//! Read-only byte fidelity diagnostics for PSD and PSB files.
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::path::Path;

use crate::PsdFile;

/// Default input size limit for the command-line checker.
pub const DEFAULT_MAX_BYTES: usize = 64 * 1024 * 1024;

/// The result of parsing and re-encoding one file.
#[derive(Debug)]
pub struct Roundtrip {
    /// Bytes read from the original.
    pub input_bytes: usize,
    /// Bytes emitted by the writer.
    pub rewritten_bytes: usize,
    /// First changed byte, including the common length when one file ends early.
    pub first_difference: Option<usize>,
    /// Layer record count, including group markers.
    pub layer_records: usize,
    /// First error reading the layer block, when opaque preservation is possible.
    pub layer_error: Option<String>,
}

/// Parse and compare using the same open input file, without writing to disk.
pub fn roundtrip(path: &Path, max_bytes: usize) -> Result<Roundtrip, String> {
    let mut input = File::open(path).map_err(|e| format!("read: {e}"))?;
    let metadata = input.metadata().map_err(|e| format!("read: {e}"))?;
    if !metadata.is_file() {
        return Err("read: expected a regular file".into());
    }
    let limit_error = || format!("read: input exceeds the {max_bytes}-byte limit");
    if metadata.len() > max_bytes as u64 {
        return Err(limit_error());
    }
    let mut original = Vec::new();
    let mut chunk = [0; 32 * 1024];
    loop {
        let count = input.read(&mut chunk).map_err(|e| format!("read: {e}"))?;
        if count == 0 {
            break;
        }
        if count > max_bytes.saturating_sub(original.len()) {
            return Err(limit_error());
        }
        original.try_reserve(count).map_err(|e| format!("read: {e}"))?;
        original.extend_from_slice(&chunk[..count]);
    }
    let input_bytes = original.len();
    let file = PsdFile::from_bytes(&original).map_err(|e| format!("parse: {e}"))?;
    drop(original);
    input.rewind().map_err(|e| format!("read: {e}"))?;
    let mut comparison = Compare { input: BufReader::new(input), written: 0, first_difference: None };
    file.write_to(&mut comparison).map_err(|e| format!("compare: {e}"))?;
    let mut first_difference = comparison.first_difference;
    if comparison.written != input_bytes {
        first_difference.get_or_insert(comparison.written.min(input_bytes));
    }
    Ok(Roundtrip {
        input_bytes,
        rewritten_bytes: comparison.written,
        first_difference,
        layer_records: file.layers().len(),
        layer_error: file.unreadable_layer_block().map(|(_, error)| error.to_string()),
    })
}

struct Compare {
    input: BufReader<File>,
    written: usize,
    first_difference: Option<usize>,
}

impl Write for Compare {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut compared = 0;
        while compared < bytes.len() && self.first_difference.is_none() {
            let input = self.input.fill_buf()?;
            let count = input.len().min(bytes.len() - compared);
            if count == 0 {
                self.first_difference = Some(self.written + compared);
                break;
            }
            if let Some(index) = input.iter().zip(&bytes[compared..compared + count]).position(|(a, b)| a != b) {
                self.first_difference = Some(self.written + compared + index);
            }
            compared += count;
            self.input.consume(count);
        }
        self.written += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
