use std::process::Command;

use photocraft_psd::{PixelData, PsdBuilder};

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
    let mixed = run().args([&broken, &valid]).output().unwrap();
    assert_eq!(mixed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&mixed.stderr).contains("broken.psd: parse:"));
    assert!(String::from_utf8_lossy(&mixed.stdout).contains("valid.psd: byte-identical"));
    assert_eq!(std::fs::read(&valid).unwrap(), bytes);
    assert_eq!(std::fs::read(&broken).unwrap(), b"bad PSD");
    std::fs::remove_dir_all(dir).unwrap();
}
