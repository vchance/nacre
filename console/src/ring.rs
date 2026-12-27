//! A bounded first-in, first-out queue.

/// Holds at most `N` items; a push into a full ring is refused.
#[derive(Clone, Debug)]
pub struct Ring<T, const N: usize> {
    items: [T; N],
    head: usize,
    len: usize,
}

impl<T: Copy + Default, const N: usize> Default for Ring<T, N> {
    fn default() -> Self {
        Self::new_with(T::default())
    }
}

impl<T: Copy, const N: usize> Ring<T, N> {
    /// An empty ring; `fill` only initialises the storage.
    pub const fn new_with(fill: T) -> Self {
        Ring {
            items: [fill; N],
            head: 0,
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// How many more items fit.
    pub fn room(&self) -> usize {
        N - self.len
    }

    /// Adds an item, or returns false if the ring is full.
    pub fn push(&mut self, item: T) -> bool {
        if self.len == N {
            return false;
        }
        self.items[(self.head + self.len) % N] = item;
        self.len += 1;
        true
    }

    /// Adds all of `items` or none of them.
    pub fn push_all(&mut self, items: &[T]) -> bool {
        if items.len() > self.room() {
            return false;
        }
        items.iter().all(|&item| self.push(item))
    }

    /// The item `index` places after the oldest.
    pub fn get(&self, index: usize) -> Option<T> {
        (index < self.len).then(|| self.items[(self.head + index) % N])
    }

    /// The oldest item.
    pub fn peek(&self) -> Option<T> {
        (self.len != 0).then(|| self.items[self.head])
    }

    pub fn pop(&mut self) -> Option<T> {
        let item = self.peek()?;
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some(item)
    }
}
