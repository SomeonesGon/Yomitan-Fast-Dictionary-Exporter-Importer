use std::env;

fn main() {
    println!("cargo:rerun-if-env-changed=YOMITAN_EXTRACT_VERSION");
    println!("cargo:rerun-if-changed=build.rs");
    let version = env::var("YOMITAN_EXTRACT_VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap());
    println!("cargo:rustc-env=APP_VERSION={}", version.trim());
}
