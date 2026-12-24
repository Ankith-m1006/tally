// Builds the BPF object with clang (C fallback: no bpf-linker needed).
use std::{env, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("tally.bpf.o");
    let src = "../bpf/tally.bpf.c";
    println!("cargo:rerun-if-changed={src}");
    let status = Command::new("clang")
        .args(["-O2", "-g", "-Wall", "-target", "bpf", "-I/usr/include/x86_64-linux-gnu", "-c", src, "-o"])
        .arg(&out)
        .status()
        .expect("run clang");
    assert!(status.success(), "clang failed to build {src}");
}
