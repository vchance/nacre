//! A ring of text in memory a program shares with the console
//! (docs/design-console-stream.md): both sides, and the console's table of
//! them. What the memory holds is the writer's to change at any moment: every
//! word is read once and checked, and the console keeps its own place.

/// Bytes of ring.
pub const RING: usize = 8192;
/// Where the ring begins: the words are in the page before it.
pub const DATA_AT: usize = 4096;
/// Bytes of the memory.
pub const BYTES: usize = DATA_AT + RING;
pub const PAGES: usize = BYTES / 4096;

/// The words, each on a line of its own.
pub const HEAD: usize = 0;
pub const TAIL: usize = 64;
pub const IDLE: usize = 128;
pub const CLOSED: usize = 192;

/// Looks that find nothing, after which the console stops looking.
pub const LOOKS: u8 = 5;
/// Nanoseconds between two looks.
pub const POLL: u64 = 4_000_000;

/// While a write message waits for the port, the most the rings put out
/// before it is taken.
pub const TURN: usize = 256;
/// Nanoseconds a write message that was refused is waited for: every client
/// sends it again at once, unless it is gone.
pub const CLAIM: u64 = 10_000_000;

/// The memory was not there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lost;

/// The shared memory, as one side reaches it.
pub trait Shared {
    /// The word at byte `at`, with acquire ordering.
    fn load(&self, at: usize) -> Result<u32, Lost>;
    /// Stores it with release ordering.
    fn store(&self, at: usize, value: u32) -> Result<(), Lost>;
    /// A sequentially consistent fence.
    fn fence(&self);
    /// Copies from byte `at` of the ring, each byte once; not past its end.
    fn read(&self, at: usize, into: &mut [u8]) -> Result<(), Lost>;
    /// Copies to byte `at` of the ring; not past its end.
    fn write(&self, at: usize, from: &[u8]) -> Result<(), Lost>;
}

/// The program's side. The memory is new, and all zero.
#[derive(Debug)]
pub struct Writer<S> {
    shared: S,
    head: u32,
}

/// Why a write stopped: how many bytes went into the ring, and what calling
/// the console gave, if that is why.
#[derive(Debug, PartialEq, Eq)]
pub struct Stopped<E> {
    pub done: usize,
    pub error: Option<E>,
}

impl<S: Shared> Writer<S> {
    pub fn new(shared: S) -> Writer<S> {
        Writer { shared, head: 0 }
    }

    /// Puts all of `bytes` in the ring. `call` has the console take what is
    /// there: when the ring is full, and after the last byte if the console
    /// is not looking.
    pub fn write<E>(
        &mut self,
        bytes: &[u8],
        call: &mut dyn FnMut() -> Result<(), E>,
    ) -> Result<(), Stopped<E>> {
        let mut done = 0;
        let stopped = |done, error| Stopped { done, error };
        while done < bytes.len() {
            let words = (self.shared.load(CLOSED), self.shared.load(TAIL));
            let (Ok(0), Ok(tail)) = words else {
                return Err(stopped(done, None));
            };
            let used = self.head.wrapping_sub(tail) as usize;
            let Some(room) = RING.checked_sub(used) else {
                return Err(stopped(done, None));
            };
            if room == 0 {
                call().map_err(|e| stopped(done, Some(e)))?;
                continue;
            }
            let at = self.head as usize % RING;
            let n = room.min(bytes.len() - done).min(RING - at);
            if self.shared.write(at, &bytes[done..done + n]).is_err()
                || self
                    .shared
                    .store(HEAD, self.head.wrapping_add(n as u32))
                    .is_err()
            {
                return Err(stopped(done, None));
            }
            self.head = self.head.wrapping_add(n as u32);
            done += n;
        }
        self.shared.fence();
        if self.shared.load(IDLE) != Ok(0) {
            // All of it is in the ring, and goes with the next call of
            // anyone: a call that fails here is not an error of the write.
            let _ = call();
        }
        Ok(())
    }

    /// Whether the console has taken all that was written.
    pub fn is_taken(&self) -> bool {
        self.shared.load(TAIL) == Ok(self.head)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.load(CLOSED) != Ok(0)
    }
}

/// Why the console drops a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The memory went.
    Lost,
    /// The head claims more than the ring holds.
    Lied,
}

impl From<Lost> for Fault {
    fn from(_: Lost) -> Fault {
        Fault::Lost
    }
}

/// The console's side of one ring.
#[derive(Debug)]
pub struct Reader<S> {
    shared: S,
    /// Its own: what the memory says is never read back.
    tail: u32,
}

impl<S: Shared> Reader<S> {
    /// Takes on a ring whose writer has written nothing, and is to call.
    pub fn new(shared: S) -> Result<Reader<S>, Fault> {
        shared.store(TAIL, 0)?;
        shared.store(IDLE, 1)?;
        Ok(Reader { shared, tail: 0 })
    }

    /// How far the writer says it has got: no more than a ring ahead.
    pub fn head(&self) -> Result<u32, Fault> {
        let head = self.shared.load(HEAD)?;
        if head.wrapping_sub(self.tail) as usize > RING {
            return Err(Fault::Lied);
        }
        Ok(head)
    }

    /// Bytes from here to `to`, which `head` gave.
    pub fn until(&self, to: u32) -> usize {
        (to.wrapping_sub(self.tail) as usize).min(RING)
    }

    /// Copies what is next, up to `to`, without taking it: how many bytes.
    pub fn peek(&self, to: u32, into: &mut [u8]) -> Result<usize, Fault> {
        let at = self.tail as usize % RING;
        let n = self.until(to).min(into.len()).min(RING - at);
        self.shared.read(at, &mut into[..n])?;
        Ok(n)
    }

    /// Takes `n` of the bytes `peek` gave.
    pub fn take(&mut self, n: usize) -> Result<(), Fault> {
        self.tail = self.tail.wrapping_add(n as u32);
        Ok(self.shared.store(TAIL, self.tail)?)
    }

    /// The writer need not call: the console is looking.
    pub fn wake(&self) -> Result<(), Fault> {
        Ok(self.shared.store(IDLE, 0)?)
    }

    /// Stops looking, unless something has come: whether it did stop.
    pub fn sleep(&self) -> Result<bool, Fault> {
        self.shared.store(IDLE, 1)?;
        self.shared.fence();
        if self.shared.load(HEAD)? == self.tail {
            return Ok(true);
        }
        self.wake()?;
        Ok(false)
    }

    /// Tells the writer that nothing more is taken.
    pub fn close(&self) {
        let _ = self.shared.store(CLOSED, 1);
    }

    pub fn shared(&self) -> &S {
        &self.shared
    }
}

#[derive(Debug)]
struct Stream<S> {
    reader: Reader<S>,
    /// Through a capability that was lent: dropped with the loan.
    lent: bool,
    /// What is to be taken: the head when last asked.
    to: u32,
    /// Takes no more than `to`, and then goes.
    closing: bool,
    /// Looks that found nothing.
    quiet: u8,
    asleep: bool,
    /// Waits to be handed back by [`Streams::reap`].
    dead: bool,
}

/// What [`Streams::step`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// The sink took this many bytes.
    Took(usize),
    /// The sink took fewer than it was offered, this many.
    Blocked(usize),
    /// Nothing is left to take.
    Done,
}

/// The console's streams, `N` at most.
#[derive(Debug)]
pub struct Streams<S, const N: usize> {
    streams: [Option<Stream<S>>; N],
    /// Whose turn it is.
    turn: usize,
}

impl<S: Shared, const N: usize> Default for Streams<S, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: Shared, const N: usize> Streams<S, N> {
    pub const fn new() -> Self {
        Streams {
            streams: [const { None }; N],
            turn: 0,
        }
    }

    /// A place for one more. The first is the lender's alone, so that no
    /// program can take them all before the lender has its own.
    pub fn free(&self, lent: bool) -> Option<usize> {
        let first = usize::from(lent);
        Some(self.streams.iter().skip(first).position(Option::is_none)? + first)
    }

    /// Takes on the ring in `shared` at `place`, which `free` gave.
    pub fn insert(&mut self, place: usize, shared: S, lent: bool) -> Result<(), Fault> {
        let reader = Reader::new(shared)?;
        self.streams[place] = Some(Stream {
            reader,
            lent,
            to: 0,
            closing: false,
            quiet: 0,
            asleep: true,
            dead: false,
        });
        Ok(())
    }

    fn each(&mut self) -> impl Iterator<Item = &mut Stream<S>> {
        self.streams.iter_mut().flatten().filter(|s| !s.dead)
    }

    /// Notes what each ring holds now: what `step` is to take.
    pub fn mark(&mut self) {
        self.look(true);
    }

    /// As `mark`, but what `step` is to take stays as it was: a ring that has
    /// more is only woken, to be marked later, and one that lies or is gone
    /// is found.
    pub fn probe(&mut self) {
        self.look(false);
    }

    fn look(&mut self, moves: bool) {
        for stream in self.each() {
            if stream.closing {
                continue;
            }
            match stream.reader.head() {
                Ok(head) => {
                    if moves {
                        stream.to = head;
                    }
                    if stream.reader.until(head) != 0 {
                        stream.quiet = 0;
                        if stream.asleep {
                            stream.asleep = false;
                            stream.dead = stream.reader.wake().is_err();
                        }
                    }
                }
                Err(_) => stream.dead = true,
            }
        }
    }

    /// Offers `sink` the next bytes of one stream, through `buffer`; `sink`
    /// says how many it took. `lent` limits it to the streams of lent
    /// capabilities, or to the lender's own.
    pub fn step(&mut self, lent: Option<bool>, buffer: &mut [u8], sink: &mut dyn FnMut(&[u8]) -> usize) -> Step {
        for n in 0..N {
            let place = (self.turn + n) % N;
            let wanted = |s: &&mut Stream<S>| !s.dead && lent.is_none_or(|lent| s.lent == lent);
            let Some(stream) = self.streams[place].as_mut().filter(wanted) else {
                continue;
            };
            if stream.reader.until(stream.to) == 0 {
                stream.dead = stream.closing;
                continue;
            }
            let Ok(got) = stream.reader.peek(stream.to, buffer) else {
                stream.dead = true;
                continue;
            };
            let took = sink(&buffer[..got]).min(got);
            stream.dead = stream.reader.take(took).is_err()
                || stream.closing && stream.reader.until(stream.to) == 0;
            if took < got {
                return Step::Blocked(took);
            }
            self.turn = (place + 1) % N;
            return Step::Took(took);
        }
        Step::Done
    }

    /// Bytes marked and not yet taken.
    pub fn pending(&mut self) -> usize {
        self.each().map(|s| s.reader.until(s.to)).sum()
    }

    /// Those of them in the lent streams, or in the lender's own.
    pub fn pending_of(&mut self, lent: bool) -> usize {
        self.each().filter(|s| s.lent == lent).map(|s| s.reader.until(s.to)).sum()
    }

    /// A look: counts the streams that had nothing, and stops looking at one
    /// that has had nothing for long enough. To be called after `mark`.
    pub fn looked(&mut self) {
        for stream in self.each() {
            if stream.asleep || stream.closing || stream.reader.until(stream.to) != 0 {
                continue;
            }
            stream.quiet = stream.quiet.saturating_add(1);
            if stream.quiet >= LOOKS {
                match stream.reader.sleep() {
                    Ok(slept) => (stream.asleep, stream.quiet) = (slept, 0),
                    Err(_) => stream.dead = true,
                }
            }
        }
    }

    /// Whether the console is to look again unprompted.
    pub fn is_awake(&mut self) -> bool {
        self.each().any(|s| !s.asleep || s.reader.until(s.to) != 0)
    }

    /// The lent streams take what they hold now, and go.
    pub fn close_lent(&mut self) {
        self.mark();
        for stream in self.each().filter(|s| s.lent) {
            stream.closing = true;
            stream.dead = stream.reader.until(stream.to) == 0;
        }
    }

    /// The lent streams go.
    pub fn drop_lent(&mut self) {
        for stream in self.each().filter(|s| s.lent) {
            stream.dead = true;
        }
    }

    /// Forgets one stream that is over, and says which place it had.
    pub fn reap(&mut self) -> Option<usize> {
        let place = self
            .streams
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.dead))?;
        self.streams[place].take()?.reader.close();
        Some(place)
    }
}

/// Whose turn it is at the port when the rings and a write message both want
/// it, so that neither holds the other up: a message that was refused is taken
/// after at most [`TURN`] more bytes of the rings, and before the rings have
/// that many again no further message is.
///
/// A message always waits for the rings of its own side (the lender's, or the
/// lent ones): it was sent after that text. The turns are for the other side.
#[derive(Clone, Copy, Debug, Default)]
pub struct Turns {
    /// When a message was last refused, if one waits.
    claim: Option<u64>,
    /// What the other side's rings have put out since it began to wait.
    had: usize,
}

impl Turns {
    pub const fn new() -> Turns {
        Turns { claim: None, had: 0 }
    }

    fn waits(&mut self, now: u64) -> bool {
        if self.claim.is_some_and(|at| now.saturating_sub(at) > CLAIM) {
            self.claim = None;
        }
        self.claim.is_some()
    }

    /// Notes what the streams hold, unless a message waits: then what is to
    /// go before it is what was there when it was refused, however fast the
    /// rings are written.
    pub fn mark<S: Shared, const N: usize>(&mut self, streams: &mut Streams<S, N>, now: u64) {
        if self.waits(now) {
            streams.probe();
        } else {
            streams.mark();
        }
    }

    /// One step of the streams' text to `sink`: of the side `own` in full if
    /// that is `Some`, else of all, no further than the turn of a waiting
    /// message allows.
    pub fn step<S: Shared, const N: usize>(
        &mut self,
        streams: &mut Streams<S, N>,
        own: Option<bool>,
        now: u64,
        buffer: &mut [u8],
        sink: &mut dyn FnMut(&[u8]) -> usize,
    ) -> Step {
        if let Some(own) = own {
            return streams.step(Some(own), buffer, sink);
        }
        let most = if self.waits(now) { TURN.saturating_sub(self.had) } else { buffer.len() };
        if most == 0 {
            return Step::Done;
        }
        let most = most.min(buffer.len());
        let step = streams.step(None, &mut buffer[..most], sink);
        if let Step::Took(n) | Step::Blocked(n) = step {
            self.had = self.had.saturating_add(n);
        }
        step
    }

    /// Whether a write message may be put out now. `before`: bytes of its own
    /// side still to go; `others`: of the other side.
    pub fn message_may(&mut self, now: u64, before: usize, others: usize) -> bool {
        let may = before == 0 && (others == 0 || self.waits(now) && self.had >= TURN);
        if !may {
            self.refused(now);
        }
        may
    }

    /// A message found no room, or not its turn.
    pub fn refused(&mut self, now: u64) {
        if !self.waits(now) {
            self.had = 0;
        }
        self.claim = Some(now);
    }

    /// The message that waited was taken, or some of it.
    pub fn taken(&mut self) {
        self.claim = None;
    }
}
