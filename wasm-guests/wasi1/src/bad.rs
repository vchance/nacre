//! A module that imports what the runner does not give: a function of another module, and one of `wasi_snapshot_preview1` that does
//! not exist. The runner must refuse it by name before anything of it runs, so the line below must never be said.
#[link(wasm_import_module = "env")]
unsafe extern "C" {
    fn not_given();
}

#[link(wasm_import_module = "wasi_snapshot_preview1")]
unsafe extern "C" {
    fn sock_fly_away();
}

fn main() {
    println!("w1: bad started");
    // SAFETY: never reached; the runner refuses the module.
    unsafe {
        not_given();
        sock_fly_away();
    }
}
