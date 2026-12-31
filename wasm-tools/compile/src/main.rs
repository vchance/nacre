//! `nacre-wasm-compile in.wasm out.cwasm`: a component compiled for Pulley with the runner's own configuration
//! (`nacre_wasm_engine::config`). What it writes is trusted by the runner as native code is: only a file this tool made, or
//! one a person chose to trust, is to be run (docs/design-wasm-programs.md section 1).
fn main() -> wasmtime::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, input, output] = &args[..] else {
        eprintln!("usage: nacre-wasm-compile in.wasm out.cwasm");
        std::process::exit(2);
    };
    let engine = wasmtime::Engine::new(&nacre_wasm_engine::config()?)?;
    let wasm = std::fs::read(input)?;
    let compiled = engine.precompile_component(&wasm)?;
    std::fs::write(output, &compiled)?;
    println!("{input}: {} bytes -> {output}: {} bytes", wasm.len(), compiled.len());
    Ok(())
}
