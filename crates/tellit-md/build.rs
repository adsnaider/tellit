//! Ensures `../tellit-md-ui/dist` exists before `rust-embed` compiles.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../tellit-md-ui/dist");

    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .expect("CARGO_MANIFEST_DIR must be set by Cargo");
    let dist_dir = manifest_dir.join("..").join("tellit-md-ui").join("dist");
    if !dist_dir.exists() {
        std::fs::create_dir_all(&dist_dir)
            .expect("failed to create ../tellit-md-ui/dist directory for rust-embed");
    }
}
