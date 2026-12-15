//! The build needs only the Rust toolchain and the system C compiler and linker (`cc`
//! for ring, zstd and bundled SQLite). TLS is rustls on ring everywhere. No package that
//! builds BoringSSL, aws-lc or OpenSSL, or needs cmake, clang or bindgen, may enter
//! Cargo.lock again: the lock lists every package any feature of the workspace can
//! build.

/// Packages that are forbidden by name.
const FORBIDDEN: &[&str] = &["btls-sys", "aws-lc-sys", "aws-lc-rs", "cmake", "bindgen", "openssl-sys"];

/// Package name prefixes that are forbidden (`boring-sys`, `boring-sys2`, ...).
const FORBIDDEN_PREFIXES: &[&str] = &["boring-sys"];

fn locked_packages() -> Vec<String> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    let lock = std::fs::read_to_string(path).expect("the workspace Cargo.lock");
    lock.lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .map(str::to_owned)
        .collect()
}

#[test]
fn cargo_lock_has_no_native_tls_or_cmake_build() {
    let packages = locked_packages();
    // The lock was read: the TLS stack this rule protects is in it.
    for expected in ["rustls", "ring", "tokio-rustls", "cliproxy"] {
        assert!(
            packages.iter().any(|p| p == expected),
            "{expected} is missing from Cargo.lock"
        );
    }
    let forbidden: Vec<&String> = packages
        .iter()
        .filter(|p| FORBIDDEN.contains(&p.as_str()) || FORBIDDEN_PREFIXES.iter().any(|prefix| p.starts_with(prefix)))
        .collect();
    assert!(
        forbidden.is_empty(),
        "Cargo.lock contains packages that need BoringSSL, aws-lc, OpenSSL, cmake or bindgen: {forbidden:?}"
    );
}
