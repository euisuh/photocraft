mod common;

use common::*;
use photocraft_color::{ColorMode, SampleType};
use photocraft_format::{PcraftWriter, SaveOptions, load_path};

#[test]
fn concurrent_directory_writers_leave_one_complete_document() {
    let dir = temp_dir("concurrent-writers");
    let a = rich_doc(ColorMode::Rgb, SampleType::U8);
    let b = rich_doc(ColorMode::Grayscale, SampleType::U16);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for doc in [&a, &b] {
            let (dir, barrier) = (&dir, &barrier);
            scope.spawn(move || {
                let mut writer = PcraftWriter::new();
                for _ in 0..5 {
                    barrier.wait();
                    writer.save_dir(doc, dir, &SaveOptions::default()).unwrap();
                }
            });
        }
    });
    let doc = load_path(&dir).unwrap();
    assert!(doc == a || doc == b);
    std::fs::remove_dir_all(dir).unwrap();
}
