//! A sender's side of the interface.

use crate::{op, Name, Status, CHUNK};

/// A report that was not saved, and what to tell a person about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused(pub Status);

/// The words of a name or of a piece of text.
fn words(label_word: u64, bytes: &[u8]) -> [u64; 4] {
    let mut out = [label_word, 0, 0, 0];
    for (word, chunk) in out[1..].iter_mut().zip(bytes.chunks(8)) {
        *word = chunk.iter().rev().fold(0, |word, &byte| word << 8 | u64::from(byte));
    }
    out
}

/// Sends one report through `call`, which makes one call of the interface and
/// gives the answer's label and words. The name it was saved under.
///
/// A `FINISH` that gets no answer, or one that cannot be read, is
/// [`Status::Unknown`]: it is not known whether the report is on the stick. Any
/// other call that gets none is [`Status::Failed`].
pub fn send(
    call: &mut dyn FnMut(u32, [u64; 4]) -> Option<(u32, [u64; 4])>,
    name: &str,
    text: &[u8],
) -> Result<Name, Refused> {
    let mut ask = |label, words| {
        let lost = if label == op::FINISH { Status::Unknown } else { Status::Failed };
        let (status, answer) = call(label, words).ok_or(Refused(lost))?;
        match Status::of(status) {
            Some(Status::Ok) => Ok(answer),
            Some(status) => Err(Refused(status)),
            None => Err(Refused(lost)),
        }
    };
    if name.len() > 16 {
        return Err(Refused(Status::BadName));
    }
    ask(op::OPEN, words(name.len() as u64, name.as_bytes()))?;
    for piece in text.chunks(CHUNK) {
        ask(op::APPEND, words(piece.len() as u64, piece))?;
    }
    let answer = ask(op::FINISH, [0; 4])?;
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&answer[1].to_le_bytes());
    bytes[8..].copy_from_slice(&answer[2].to_le_bytes());
    usize::try_from(answer[0])
        .ok()
        .and_then(|n| bytes.get(..n))
        .and_then(Name::new)
        .ok_or(Refused(Status::Unknown))
}
