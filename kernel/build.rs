fn main() {
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if arch == "aarch64" && os == "none" {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        println!("cargo:rustc-link-arg=-T{dir}/src/arch/aarch64/linker.ld");
    }
    println!("cargo:rerun-if-changed=src/arch/aarch64/linker.ld");
}
