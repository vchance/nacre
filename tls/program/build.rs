fn main() {
    // The linker script every program of the system is linked with. A build script runs in its package's folder.
    let script = std::path::Path::new("../../user/user.ld").canonicalize().expect("user/user.ld");
    println!("cargo:rustc-link-arg-bins=-T{}", script.display());
    println!("cargo:rerun-if-changed=../../user/user.ld");
}
