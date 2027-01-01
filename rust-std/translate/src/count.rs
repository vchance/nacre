//! How many functions a component has code for, read off its sections before anything is compiled: the compiler's memory
//! goes with that number more than with the input's bytes. Of what is not a component, or is broken, whatever can be read:
//! the compiler says what is wrong with it.

/// Components inside one another that are followed.
const DEPTH: usize = 16;

pub fn functions(wasm: &[u8]) -> usize {
    wasm.get(8..).map_or(0, |sections| count(sections, !crate::filekind::is_component(wasm), DEPTH))
}

/// An unsigned LEB128 number at `at`, which is moved past it.
fn number(bytes: &[u8], at: &mut usize) -> Option<usize> {
    let mut n = 0u64;
    for shift in (0..35).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        n |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return usize::try_from(n).ok();
        }
    }
    None
}

/// The functions of the sections `sections`, of a core module or of a component.
fn count(sections: &[u8], module: bool, depth: usize) -> usize {
    let (mut at, mut found) = (0, 0usize);
    while let Some(&kind) = sections.get(at) {
        at += 1;
        let Some(body) = number(sections, &mut at).and_then(|size| sections.get(at..at.checked_add(size)?)) else { break };
        at += body.len();
        found = found.saturating_add(match (module, kind) {
            // A module's code section starts with the number of its bodies; each takes two bytes at the least.
            (true, 10) => number(body, &mut 0).map_or(0, |n| n.min(body.len() / 2)),
            // A component's core module, and a component within it: after their own eight bytes.
            (false, 1 | 4) if depth > 0 => body.get(8..).map_or(0, |inner| count(inner, kind == 1, depth - 1)),
            _ => 0,
        });
    }
    found
}
