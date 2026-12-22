//! The two bounded buffers every socket is built on: a byte ring over a
//! slice the caller owns, and an assembler that tracks out-of-order data.
//! Neither allocates; neither can hold more than its slice or its range
//! table.

/// A ring of bytes over caller-supplied storage. Offsets are logical: 0 is
/// the oldest byte.
#[derive(Debug)]
pub struct Ring<'a> {
    buf: &'a mut [u8],
    head: usize,
    len: usize,
}

impl<'a> Ring<'a> {
    pub fn new(buf: &'a mut [u8]) -> Ring<'a> {
        Ring { buf, head: 0, len: 0 }
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// Gives back the storage the ring was built over.
    pub fn into_inner(self) -> &'a mut [u8] {
        self.buf
    }

    /// Bytes held.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes that can still be added.
    pub fn free(&self) -> usize {
        self.buf.len().saturating_sub(self.len)
    }

    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    fn physical(&self, logical: usize) -> usize {
        match self.buf.len() {
            0 => 0,
            cap => self.head.wrapping_add(logical) % cap,
        }
    }

    /// Copies `data` to logical position `at` (which may be past `len`, as
    /// out-of-order data is), clipped to the capacity. Returns the bytes
    /// copied. Does not change `len`.
    pub fn write_at(&mut self, at: usize, data: &[u8]) -> usize {
        let cap = self.buf.len();
        if at >= cap {
            return 0;
        }
        let n = data.len().min(cap - at);
        let start = self.physical(at);
        let first = n.min(cap - start);
        let (a, b) = data.split_at(first.min(data.len()));
        if let Some(dst) = self.buf.get_mut(start..start + first) {
            dst.copy_from_slice(a);
        }
        let rest = n - first;
        if rest > 0
            && let Some(dst) = self.buf.get_mut(..rest) {
                dst.copy_from_slice(b.get(..rest).unwrap_or(&[]));
            }
        n
    }

    /// Adds `n` bytes already written beyond the end with [`Ring::write_at`].
    pub fn extend(&mut self, n: usize) {
        self.len = self.len.saturating_add(n).min(self.buf.len());
    }

    /// Appends as much of `data` as fits. Returns the bytes taken.
    pub fn enqueue(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.free());
        let written = self.write_at(self.len, data.get(..n).unwrap_or(&[]));
        self.extend(written);
        written
    }

    /// Copies bytes from logical position `at` into `out`, without removing
    /// them. Returns the bytes copied (clipped to what is held).
    pub fn peek_at(&self, at: usize, out: &mut [u8]) -> usize {
        if at >= self.len {
            return 0;
        }
        let n = out.len().min(self.len - at);
        let cap = self.buf.len();
        let start = self.physical(at);
        let first = n.min(cap - start);
        if let (Some(src), Some(dst)) = (self.buf.get(start..start + first), out.get_mut(..first)) {
            dst.copy_from_slice(src);
        }
        let rest = n - first;
        if rest > 0
            && let (Some(src), Some(dst)) = (self.buf.get(..rest), out.get_mut(first..n)) {
                dst.copy_from_slice(src);
            }
        n
    }

    /// Removes up to `n` bytes from the front.
    pub fn discard(&mut self, n: usize) {
        let n = n.min(self.len);
        self.len -= n;
        // The head moves even when the ring empties: out-of-order bytes
        // written beyond the end stay where they are.
        self.head = self.physical(n);
    }

    /// Moves bytes from the front into `out`. Returns the bytes moved.
    pub fn dequeue(&mut self, out: &mut [u8]) -> usize {
        let n = self.peek_at(0, out);
        self.discard(n);
        n
    }
}

/// The most out-of-order blocks tracked ("at most 4 holes",
/// docs/design-network.md 5.5). A segment that would need a fifth is dropped
/// and the sender retransmits it.
pub const MAX_BLOCKS: usize = 4;

/// Blocks of data received beyond the next expected byte, as `(start, end)`
/// offsets from it: sorted, disjoint and not touching.
#[derive(Clone, Copy, Debug, Default)]
pub struct Assembler {
    blocks: [(usize, usize); MAX_BLOCKS],
    count: usize,
}

impl Assembler {
    pub const fn new() -> Assembler {
        Assembler { blocks: [(0, 0); MAX_BLOCKS], count: 0 }
    }

    pub fn clear(&mut self) {
        self.count = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// The blocks held.
    pub fn blocks(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.blocks.iter().take(self.count).copied()
    }

    /// Records `[start, end)`. Returns false, changing nothing, if that would
    /// need more than [`MAX_BLOCKS`] blocks.
    pub fn add(&mut self, start: usize, end: usize) -> bool {
        if end <= start {
            return true;
        }
        let (mut s, mut e) = (start, end);
        let mut out = [(0usize, 0usize); MAX_BLOCKS + 1];
        let mut m = 0usize;
        let mut inserted = false;
        let push = |out: &mut [(usize, usize); MAX_BLOCKS + 1], m: &mut usize, v: (usize, usize)| {
            if let Some(slot) = out.get_mut(*m) {
                *slot = v;
            }
            *m += 1;
        };
        for (bs, be) in self.blocks() {
            if be < s {
                push(&mut out, &mut m, (bs, be));
            } else if bs > e {
                if !inserted {
                    push(&mut out, &mut m, (s, e));
                    inserted = true;
                }
                push(&mut out, &mut m, (bs, be));
            } else {
                s = s.min(bs);
                e = e.max(be);
            }
        }
        if !inserted {
            push(&mut out, &mut m, (s, e));
        }
        if m > MAX_BLOCKS {
            return false;
        }
        for (dst, src) in self.blocks.iter_mut().zip(out.iter()) {
            *dst = *src;
        }
        self.count = m;
        true
    }

    /// `n` bytes arrived in order at offset 0: moves every block down by
    /// `n`, merges those the bytes reach, and returns how many bytes beyond
    /// the `n` are now contiguous (and removed from the table).
    pub fn advance(&mut self, n: usize) -> usize {
        let mut kept = 0usize;
        for i in 0..self.count {
            if let Some(&(s, e)) = self.blocks.get(i) {
                let (s, e) = (s.saturating_sub(n), e.saturating_sub(n));
                if e > s {
                    if let Some(slot) = self.blocks.get_mut(kept) {
                        *slot = (s, e);
                    }
                    kept += 1;
                }
            }
        }
        self.count = kept;
        self.take_front()
    }

    /// If a block starts at offset 0, removes it and returns its length,
    /// moving the others down by that much.
    pub fn take_front(&mut self) -> usize {
        let first = self.blocks().next();
        match first {
            Some((0, end)) => {
                let mut kept = 0usize;
                for i in 1..self.count {
                    if let Some(&(s, e)) = self.blocks.get(i) {
                        if let Some(slot) = self.blocks.get_mut(kept) {
                            *slot = (s - end, e - end);
                        }
                        kept += 1;
                    }
                }
                self.count = kept;
                end
            }
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_wraps() {
        let mut store = [0u8; 8];
        let mut r = Ring::new(&mut store);
        assert_eq!(r.enqueue(b"abcdef"), 6);
        let mut out = [0u8; 4];
        assert_eq!(r.dequeue(&mut out), 4);
        assert_eq!(&out, b"abcd");
        assert_eq!(r.enqueue(b"ghijkl"), 6);
        assert_eq!(r.free(), 0);
        let mut all = [0u8; 8];
        assert_eq!(r.peek_at(0, &mut all), 8);
        assert_eq!(&all, b"efghijkl");
        let mut mid = [0u8; 3];
        assert_eq!(r.peek_at(5, &mut mid), 3);
        assert_eq!(&mid, b"jkl");
        r.discard(100);
        assert!(r.is_empty());
    }

    #[test]
    fn ring_out_of_order_write() {
        let mut store = [0u8; 8];
        let mut r = Ring::new(&mut store);
        r.enqueue(b"ab");
        assert_eq!(r.write_at(6, b"gh"), 2);
        assert_eq!(r.write_at(2, b"cdef"), 4);
        r.extend(6);
        let mut out = [0u8; 8];
        assert_eq!(r.dequeue(&mut out), 8);
        assert_eq!(&out, b"abcdefgh");
        assert_eq!(r.write_at(8, b"x"), 0);
    }

    #[test]
    fn zero_capacity() {
        let mut r = Ring::new(&mut []);
        assert_eq!(r.enqueue(b"a"), 0);
        assert_eq!(r.write_at(0, b"a"), 0);
        assert_eq!(r.peek_at(0, &mut [0u8; 2]), 0);
    }

    #[test]
    fn assembler_merges_and_bounds() {
        let mut a = Assembler::new();
        assert!(a.add(10, 20));
        assert!(a.add(30, 40));
        assert!(a.add(20, 30)); // joins both
        assert_eq!(a.count(), 1);
        assert_eq!(a.blocks().next(), Some((10, 40)));
        assert!(a.add(50, 60) && a.add(70, 80) && a.add(90, 100));
        assert_eq!(a.count(), 4);
        assert!(!a.add(110, 120));
        assert_eq!(a.count(), 4);
        assert!(a.add(0, 10));
        assert_eq!(a.take_front(), 40);
        assert_eq!(a.blocks().next(), Some((10, 20)));
        assert_eq!(a.take_front(), 0);
    }
}
