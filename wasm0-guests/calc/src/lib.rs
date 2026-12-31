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
}

export!(Calc);
