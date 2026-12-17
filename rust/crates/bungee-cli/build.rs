use std::{env, path::PathBuf, process::Command};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => panic!("unsupported Mac architecture: {other}"),
    };
    let files = ["src/AppBridge.swift", "src/AppReceipt.swift", "src/AppChecks.swift"];
    for file in files { println!("cargo:rerun-if-changed={file}"); }
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    let min = env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "11.0".into());
    let obj = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("BungeeApp.o");
    let status = Command::new("xcrun").args(["--sdk", "macosx", "swiftc", "-target"])
        .arg(format!("{arch}-apple-macosx{min}"))
        .args(["-parse-as-library", "-O", "-whole-module-optimization", "-emit-object", "-module-name", "BungeeApp"])
        .args(files).arg("-o").arg(&obj).status().expect("Swift compiler required");
    assert!(status.success(), "building the native Skydive app bridge failed");
    println!("cargo:rustc-link-arg={}", obj.display());
    let swift = Command::new("xcrun").args(["--find", "swiftc"]).output().unwrap();
    assert!(swift.status.success());
    let path = PathBuf::from(String::from_utf8(swift.stdout).unwrap().trim());
    let lib = path.parent().unwrap().parent().unwrap().join("lib");
    for dir in ["swift/macosx", "swift-5.5/macosx"] {
        let p = lib.join(dir);
        if p.is_dir() { println!("cargo:rustc-link-search=native={}",p.display()); }
    }
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=ApplicationServices");
    println!("cargo:rustc-link-lib=sqlite3");
}
