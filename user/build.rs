fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg-bins=-T{dir}/user.ld");
    // Nothing is relocated at run time, so a separate read-only-after-start
    // segment would only share a page with others.
    println!("cargo:rustc-link-arg-bins=-znorelro");
    println!("cargo:rerun-if-changed=user.ld");
    // What the shell says of the build, in one piece, so that a finished image
    // can be checked for the revision it was made from.
    println!("cargo:rerun-if-env-changed=NACRE_FULL_REV");
    let line = std::env::var("NACRE_FULL_REV").map(|rev| format!("built from revision {rev};"));
    println!("cargo:rustc-env=NACRE_BUILD_LINE={}", line.unwrap_or_default());
}
