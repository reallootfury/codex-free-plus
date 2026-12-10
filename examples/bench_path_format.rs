//! Synthetic relative path conversion. Run timing through CodSpeed.
use codex_free::ignore_rules::to_rel_posix;
use std::{hint::black_box, path::PathBuf};

fn main() {
    let check = std::env::args().any(|arg| arg == "--check");
    let root = PathBuf::from("fixture");
    let paths: Vec<_> = (0..4096)
        .map(|i| {
            root.join(format!(
                "project{}/sources/generated/module{}/source{i:05}.rs",
                i % 16,
                i % 31
            ))
        })
        .collect();
    for _ in 0..if check { 1 } else { 256 } {
        for (i, path) in paths.iter().enumerate() {
            let result = black_box(to_rel_posix(black_box(path), &root).unwrap());
            assert!(result.ends_with(".rs") && result.starts_with("project"));
            if check {
                assert_eq!(
                    result,
                    format!(
                        "project{}/sources/generated/module{}/source{i:05}.rs",
                        i % 16,
                        i % 31
                    )
                );
            }
        }
    }
    println!("relative path checks passed");
}
