fn main() {
    // The linker script every program of the system is linked with.
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo:rustc-link-arg-bins=-T{dir}/../../user/user.ld");
    println!("cargo:rerun-if-changed=../../user/user.ld");
}
