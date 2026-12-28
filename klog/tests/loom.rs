//! Two writers and a reader, in every order: a reader never takes a byte for
//! one of another place.
#![cfg(loom)]

use loom::sync::Arc;
use loom::thread;
use nacre_klog::Ring;

#[test]
fn loom_a_byte_read_is_the_byte_of_its_place() {
    loom::model(|| {
        let ring = Arc::new(Ring::<2>::new());
        let writers: Vec<_> = [&b"ab"[..], b"c"]
            .into_iter()
            .map(|bytes| {
                let ring = ring.clone();
                thread::spawn(move || (ring.push(bytes), bytes))
            })
            .collect();
        let read: Vec<_> = (0..3).map(|i| ring.view().get(i)).collect();
        let written: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
        for (i, got) in read.into_iter().enumerate() {
            let Some(got) = got else { continue };
            let (first, bytes) = written
                .iter()
                .find(|(first, bytes)| (*first..*first + bytes.len() as u64).contains(&(i as u64)))
                .expect("a byte of a place nobody wrote");
            assert_eq!(got, bytes[i - *first as usize]);
        }
        assert_eq!(ring.view().head(), 3);
    });
}
