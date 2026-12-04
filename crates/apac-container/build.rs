//! Build identity for saved seek indexes: a SHA-256 over every file that
//! decides how this build scans a stream (the sources and build scripts of
//! the decoder crates, the numerical data and the locked dependencies) and
//! the target. A saved index records it, so a build from other sources
//! rejects the index and scans again.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const INPUTS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "data",
    "crates/apac-core/Cargo.toml",
    "crates/apac-core/build",
    "crates/apac-core/src",
    "crates/apac-cac/Cargo.toml",
    "crates/apac-cac/build.rs",
    "crates/apac-cac/src",
    "crates/apac-bwe2/Cargo.toml",
    "crates/apac-bwe2/build.rs",
    "crates/apac-bwe2/src",
    "crates/apac-container/Cargo.toml",
    "crates/apac-container/build.rs",
    "crates/apac-container/src",
];

/// Every file under `path`, skipping hidden names such as `.DS_Store`.
fn files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(path)
            .unwrap_or_else(|e| panic!("list {}: {e}", path.display()))
            .map(|entry| entry.expect("directory entry").path())
            .filter(|p| {
                !p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect();
        entries.sort();
        for entry in entries {
            files(&entry, out);
        }
    } else {
        out.push(path.to_owned());
    }
}

fn main() {
    let root =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir")).join("../..");
    let mut hash = Sha256::new();
    for input in INPUTS {
        let path = root.join(input);
        assert!(
            path.exists(),
            "saved-index build identity needs the workspace file {input}"
        );
        println!("cargo:rerun-if-changed={}", path.display());
        let mut found = vec![];
        files(&path, &mut found);
        for file in found {
            let name = file.strip_prefix(&root).expect("workspace file");
            let name = name.to_string_lossy().replace('\\', "/");
            let bytes =
                std::fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
            hash.update(name.as_bytes());
            hash.update([0]);
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(&bytes);
        }
    }
    hash.update(std::env::var("TARGET").expect("target").as_bytes());
    println!("cargo:rustc-env=APAC_INDEX_BUILD={:x}", hash.finalize());
}
