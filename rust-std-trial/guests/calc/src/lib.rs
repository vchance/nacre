wit_bindgen::generate!({ path: "../wit", world: "calc" });

struct Calc;

impl Guest for Calc {
    fn add(a: u32, b: u32) -> u32 {
        a + b
    }
    fn fib(n: u32) -> u64 {
        w0_bench::fib(n)
    }
    fn sieve(n: u32) -> u32 {
        w0_bench::sieve(n)
    }
    fn checksum(len: u32) -> u32 {
        w0_bench::checksum(len)
    }
    fn leave() {
        // Reaches wasi:cli/exit, which the host does not give.
        std::process::exit(3)
    }
    fn deep(n: u32) -> u32 {
        w0_bench::deep(n)
    }
}

export!(Calc);
