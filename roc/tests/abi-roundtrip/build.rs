//! Compiles the plain Roc test fixture into a static archive using a pinned compiler.

use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-env-changed=ROC_COMPILER");
    println!("cargo:rerun-if-env-changed=PUNK");

    let compiler = env::var_os("ROC_COMPILER")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("PUNK").filter(|v| !v.is_empty()))
        .unwrap_or_else(|| {
            panic!("ROC_COMPILER (or PUNK) must be set; run ./roc/scripts/abi-test.sh")
        });

    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let app = manifest.join("App.roc");
    let platform = manifest.join("platform");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let archive = out.join("libapp.a");

    println!("cargo:rerun-if-changed={}", app.display());
    println!(
        "cargo:rerun-if-changed={}",
        platform.join("main.roc").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        platform.join("Host.roc").display()
    );

    let target = match env::var("TARGET").unwrap().as_str() {
        "x86_64-unknown-linux-gnu" => "x64glibc",
        "aarch64-unknown-linux-gnu" => "arm64glibc",
        "x86_64-unknown-linux-musl" => "x64musl",
        "aarch64-unknown-linux-musl" => "arm64musl",
        "x86_64-apple-darwin" => "x64mac",
        "aarch64-apple-darwin" => "arm64mac",
        other => panic!("punk-runtime-roc-abi-roundtrip has no Roc target mapping for {other}"),
    };

    let status = Command::new(&compiler)
        .arg("build")
        .arg(format!("--target={target}"))
        .arg(format!("--output={}", archive.display()))
        .arg(&app)
        .status()
        .unwrap_or_else(|err| {
            panic!(
                "could not run {}: {err}. Run ./roc/scripts/abi-test.sh",
                PathBuf::from(&compiler).display()
            )
        });
    assert!(
        status.success(),
        "Roc compiler build failed for {}",
        app.display()
    );

    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=app");
}
