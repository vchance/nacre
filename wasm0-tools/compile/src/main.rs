//! `w0-compile in.wasm out.cwasm`: a component compiled for Pulley with the runner's own configuration.
fn main() -> wasmtime::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let engine = wasmtime::Engine::new(&w0_engine::config()?)?;
    let wasm = std::fs::read(&args[1])?;
    let compiled = engine.precompile_component(&wasm)?;
    std::fs::write(&args[2], &compiled)?;
    println!("{}: {} bytes -> {}: {} bytes", args[1], wasm.len(), args[2], compiled.len());
    Ok(())
}
