#!/usr/bin/env python3
"""generate.py N: the source of a program of N different functions."""
import random
import sys

n = int(sys.argv[1])
r = random.Random(1)
print("//! Generated: synthetic, not a real program.")
for i in range(n):
    k, c, m, rot, bit = r.getrandbits(48), r.getrandbits(40) | 1, r.randrange(3, 40), r.randrange(1, 63), 1 << r.randrange(0, 20)
    kinds = [f"a.wrapping_add({r.getrandbits(16)})", f"a >> {r.randrange(1, 40)}", f"a.wrapping_mul({r.getrandbits(20)})",
             'format!("{a}").len() as u64', "v.iter().copied().fold(a, u64::wrapping_add)", "a ^ v.pop().unwrap_or(7)"]
    r.shuffle(kinds)
    print(f"""#[inline(never)]
fn f{i}(x: u64, v: &mut Vec<u64>) -> u64 {{
    let mut a = x ^ {k};
    for j in 0..a % {m} + 1 {{
        a = a.wrapping_mul({c}).rotate_left({rot}) ^ j;
        if a & {bit} != 0 {{
            v.push(a)
        }} else {{
            a = a.wrapping_add(v.len() as u64)
        }}
    }}
    match a % 5 {{ 0 => {kinds[0]}, 1 => {kinds[1]}, 2 => {kinds[2]}, 3 => {kinds[3]}, _ => {kinds[4]} }}
}}""")
print(f"static TABLE: [fn(u64, &mut Vec<u64>) -> u64; {n}] = [{', '.join(f'f{i}' for i in range(n))}];")
print("""fn main() {
    let mut v = Vec::new();
    let mut a = std::env::args().count() as u64;
    for _ in 0..1000 {
        a = TABLE[a as usize % TABLE.len()](a, &mut v);
    }
    println!("{a}");
}""")
