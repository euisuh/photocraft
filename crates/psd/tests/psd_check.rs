use std::process::Command;

use photocraft_psd::{PixelData, PsdBuilder, PsdFile};

#[test]
fn checks_all_inputs_without_rewriting_them() {
    let dir = std::env::temp_dir().join(format!("photocraft-psd-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let valid = dir.join("valid.psd");
    let broken = dir.join("broken.psd");
    let mut builder = PsdBuilder::new(1, 1);
    builder.composite(PixelData::Rgba8(vec![0, 0, 0, 255]));
    let bytes = builder.to_bytes().unwrap();
    std::fs::write(&valid, &bytes).unwrap();
    std::fs::write(&broken, b"bad PSD").unwrap();
    let run = || Command::new(env!("CARGO_BIN_EXE_psd-check"));
    let success = run().arg(&valid).output().unwrap();
    assert!(success.status.success());
    assert!(String::from_utf8_lossy(&success.stdout).contains("byte-identical"));
    let limited = run().args(["--max-bytes", "1"]).arg(&valid).output().unwrap();
    assert_eq!(limited.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&limited.stderr).contains("1-byte limit"));

    // The standalone writer normalizes an empty layer info section to length zero.
    let mut flat = PsdFile::from_bytes(&bytes).unwrap();
    flat.resources.clear();
    flat.layer_info = None;
    flat.global_layer_mask = None;
    flat.global_blocks.clear();
    let mut noncanonical = flat.to_bytes().unwrap();
    let section = 26 + 4 + 4;
    assert_eq!(&noncanonical[section..section + 4], &[0; 4]);
    noncanonical.splice(section..section + 4, [0, 0, 0, 4, 0, 0, 0, 0]);
    let normalized = dir.join("normalizes.psd");
    std::fs::write(&normalized, &noncanonical).unwrap();
    let difference = run().arg(&normalized).output().unwrap();
    assert_eq!(difference.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&difference.stderr).contains("first difference at byte 37"));
    assert_eq!(std::fs::read(&normalized).unwrap(), noncanonical);

    // A malformed global layer block is preserved verbatim.
    flat.global_blocks.push(photocraft_psd::tagged::TaggedBlock { signature: *b"8BIM", key: *b"Layr", data: vec![0, 1], padding: None });
    let opaque = flat.to_bytes().unwrap();
    let unreadable = dir.join("opaque.psd");
    std::fs::write(&unreadable, &opaque).unwrap();
    let report = photocraft_psd::check::roundtrip(&unreadable, 1024).unwrap();
    assert_eq!(report.first_difference, None);
    assert!(report.layer_error.is_some());
    let rejected = run().arg(&unreadable).output().unwrap();
    assert_eq!(rejected.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("layer records could not be read"));
    assert!(rejected.stdout.is_empty());
    assert_eq!(std::fs::read(&unreadable).unwrap(), opaque);

    let mixed = run().args([&broken, &valid]).output().unwrap();
    assert_eq!(mixed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&mixed.stderr).contains("broken.psd: parse:"));
    assert!(String::from_utf8_lossy(&mixed.stdout).contains("valid.psd: byte-identical"));
    assert_eq!(std::fs::read(&valid).unwrap(), bytes);
    assert_eq!(std::fs::read(&broken).unwrap(), b"bad PSD");
    std::fs::remove_dir_all(dir).unwrap();
}
