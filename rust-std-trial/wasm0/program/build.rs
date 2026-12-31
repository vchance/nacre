// The repository's link script for programs (user/user.ld): the loader places a file by it.
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg-bins=-T{dir}/../../user/user.ld");
    println!("cargo:rerun-if-changed=../../user/user.ld");
    println!("cargo:rerun-if-env-changed=W0_CALC");
    println!("cargo:rerun-if-env-changed=W0_WAIT");
}
