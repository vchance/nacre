//! Properties of the protocol decoder and the line discipline.

mod common;

use common::invariants::{decoding, message, session};
use console::LineDiscipline;
use console::Read;
use console::protocol::{Chunk, DATA, Error, Mode, Op, Pointer, Reply, Request, Size};
use proptest::prelude::*;

fn chunk() -> impl Strategy<Value = Chunk> {
    prop::collection::vec(any::<u8>(), 0..=DATA).prop_map(|v| Chunk::take(&v))
}

fn mode() -> impl Strategy<Value = Mode> {
    any::<(bool, bool)>().prop_map(|(raw, echo)| Mode { raw, echo })
}

fn request() -> impl Strategy<Value = Request> {
    prop_oneof![
        chunk().prop_map(Request::Write),
        (1..=DATA as u8).prop_map(|max| Request::Read { max }),
        mode().prop_map(Request::Mode),
        Just(Request::Size),
        any::<(u64, u64)>().prop_map(|(interrupt, size)| Request::Watch { interrupt, size }),
        Just(Request::Reset),
        chunk().prop_map(Request::Keys),
        any::<(u64, u32, u32)>().prop_map(|(bytes, width, height)| Request::Picture { bytes, width, height }),
        chunk().prop_map(Request::Holder),
        (any::<(i16, i16)>(), 0..8u8, any::<bool>())
            .prop_map(|((dx, dy), buttons, gone)| Request::Pointer(Pointer { dx, dy, buttons, gone })),
    ]
}

fn reply() -> impl Strategy<Value = Reply> {
    let op = prop::sample::select(vec![
        None,
        Some(Op::Write),
        Some(Op::Read),
        Some(Op::Mode),
        Some(Op::Size),
        Some(Op::Watch),
        Some(Op::Reset),
        Some(Op::Keys),
        Some(Op::Picture),
        Some(Op::Holder),
        Some(Op::Pointer),
    ]);
    let error = prop::sample::select(vec![Error::Malformed, Error::Busy, Error::Cancelled]);
    prop_oneof![
        (0..=DATA as u8).prop_map(Reply::Written),
        chunk().prop_map(|data| Reply::Input {
            data,
            end: false,
            interrupted: false
        }),
        any::<bool>().prop_map(|end| Reply::Input {
            data: Chunk::default(),
            end,
            interrupted: !end
        }),
        mode().prop_map(Reply::Mode),
        any::<(u16, u16)>().prop_map(|(rows, columns)| Reply::Size(Size { rows, columns })),
        Just(Reply::Watching),
        Just(Reply::Reset),
        any::<bool>().prop_map(|caps_lock| Reply::Keys { caps_lock }),
        (op, error).prop_map(|(op, error)| Reply::Failed { op, error }),
        Just(Reply::Pictured),
        Just(Reply::Held),
        Just(Reply::Pointed),
    ]
}

proptest! {
    #[test]
    fn requests_round_trip(r in request()) {
        prop_assert_eq!(Request::decode(&r.encode()), Ok(r));
    }

    #[test]
    fn replies_round_trip(r in reply()) {
        prop_assert_eq!(Reply::decode(&r.encode()), Ok(r));
    }

    #[test]
    fn decoding_any_message(bytes in prop::collection::vec(any::<u8>(), 40)) {
        decoding(&message(&bytes));
    }

    /// One bit changed in a valid message: refused, or a different message
    /// with its own exact encoding. The flags are ignored.
    #[test]
    fn decoding_a_damaged_message(r in request(), bit in 0usize..(5 * 64)) {
        let mut m = r.encode();
        match bit / 64 {
            0 => m.info ^= 1 << (bit % 64),
            w => m.words[w - 1] ^= 1 << (bit % 64),
        }
        decoding(&m);
    }

    #[test]
    fn any_session(script in prop::collection::vec(any::<u8>(), 0..2000)) {
        session(&script);
    }

    /// In raw mode every byte is read, still queued, or counted as dropped.
    #[test]
    fn raw_input_is_accounted_for(
        steps in prop::collection::vec((any::<u8>(), 0usize..DATA, any::<bool>()), 0..3000),
    ) {
        let mut line = LineDiscipline::new();
        line.set_mode(Mode::RAW);
        let mut read = Vec::new();
        let mut accepted = Vec::new();
        for &(byte, max, take) in &steps {
            let before = line.dropped();
            line.input(byte, &mut |_| true);
            if line.dropped() == before {
                accepted.push(byte);
            }
            if take && max % 7 == 0 && let Some(Read::Data(d)) = line.read(max) {
                    read.extend_from_slice(d.as_bytes());
            }
        }
        while let Some(Read::Data(d)) = line.read(DATA) {
            read.extend_from_slice(d.as_bytes());
        }
        prop_assert_eq!(read.len() as u64 + line.dropped(), steps.len() as u64);
        prop_assert_eq!(read, accepted);
    }

    /// In line mode, plain text comes back as the lines typed.
    #[test]
    fn lines_come_back(lines in prop::collection::vec("[ -~]{0,60}", 0..10)) {
        let mut line = LineDiscipline::new();
        let mut want = Vec::new();
        for text in &lines {
            for &b in text.as_bytes() {
                line.input(b, &mut |_| true);
            }
            line.input(b'\r', &mut |_| true);
            line.input(b'\n', &mut |_| true);
            want.extend_from_slice(text.as_bytes());
            want.push(b'\n');
        }
        let mut got = Vec::new();
        while let Some(Read::Data(d)) = line.read(DATA) {
            got.extend_from_slice(d.as_bytes());
        }
        prop_assert_eq!(got, want);
    }
}
