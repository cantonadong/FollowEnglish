//! Embeds the icon, manifest and version info with llvm-mingw's windres.

use std::{env, path::Path, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=resources");
    println!("cargo:rerun-if-changed=icon.ico");
    let object = Path::new(&env::var("OUT_DIR").unwrap()).join("app.o");
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let numbers = version.replace('.', ",");
    let status = Command::new("windres")
        .args(["--codepage=65001", "-O", "coff", "-i", "resources/app.rc", "-o"])
        .arg(&object)
        .arg(format!("-DVERSION_NUMBERS={numbers},0"))
        .arg(format!("-DVERSION_TEXT={version}"))
        .status()
        .expect("windres not found: add llvm-mingw\\bin to PATH");
    assert!(status.success(), "windres failed");
    println!("cargo:rustc-link-arg-bins={}", object.display());
}