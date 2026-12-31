//! `wasi:cli` for a component (WASI 0.3): its arguments and environment, standard output and error, standard input, and how it
//! ends. Everything goes through functions the program gives in [`Cli`], so the engine knows no console. Part 2b.
//!
//! Streams are the Component Model's: `write-via-stream` takes a `stream<u8>` and gives back a `future` that says how the stream
//! ended; `read-via-stream` gives a stream and that future. Output is handed to [`Cli::out`] as it arrives. Input is read by
//! [`Cli::input`], which **blocks the whole runner until it answers** (one thread, nothing else waits on it, which is right for a
//! program that is started to run one component; a component that reads stdin while another task of its own should run is not
//! served well, and says so by waiting).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Relaxed, Release}};
use core::task::{Context, Poll, Waker};

use wasmtime::component::{
    Accessor, ComponentType, Destination, FutureProducer, FutureReader, Lift, Linker, Lower, Source, StreamConsumer, StreamProducer,
    StreamReader, StreamResult, VecBuffer,
};
use wasmtime::{AsContextMut, Error, Result, StoreContextMut};

/// What the program gives the component's `wasi:cli`.
pub struct Cli {
    /// `get-arguments`: the program's own name first, as a command line has it.
    pub args: Vec<String>,
    /// `get-environment`.
    pub env: Vec<(String, String)>,
    /// Standard output and standard error: false if the text did not get out.
    pub out: fn(&[u8]) -> bool,
    pub err: fn(&[u8]) -> bool,
    /// Standard input: fills the start of the buffer and says how many bytes; `Some(0)` is the end of the input and `None` a
    /// failure. May wait.
    pub input: fn(&mut [u8]) -> Option<usize>,
}

/// How a component asked to end: `exit` or `exit-with-code`. It comes back out of the call as the root of the error.
#[derive(Debug)]
pub struct Exit(pub u32);

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the component exited with code {}", self.0)
    }
}

impl core::error::Error for Exit {}

/// `wasi:cli/types.error-code`.
#[derive(ComponentType, Lift, Lower, Clone, Copy, Debug)]
#[component(enum)]
#[repr(u8)]
#[allow(dead_code)]
enum ErrorCode {
    #[component(name = "io")]
    Io,
    #[component(name = "illegal-byte-sequence")]
    IllegalByteSequence,
    #[component(name = "pipe")]
    Pipe,
}

type Outcome = core::result::Result<(), ErrorCode>;

const ENVIRONMENT: &str = "wasi:cli/environment@0.3.";
const EXIT: &str = "wasi:cli/exit@0.3.";
const STDOUT: &str = "wasi:cli/stdout@0.3.";
const STDERR: &str = "wasi:cli/stderr@0.3.";
const STDIN: &str = "wasi:cli/stdin@0.3.";

/// How a stream ended, for the future that comes with it: set when the stream is dropped, and the waker of whoever waits.
#[derive(Default)]
struct Ended {
    closed: AtomicBool,
    failed: AtomicBool,
    lock: AtomicBool,
    waker: UnsafeCell<Option<Waker>>,
}

// SAFETY: `waker` is touched only inside `with_waker`, which holds `lock`; the engine runs on one thread anyway.
unsafe impl Sync for Ended {}

impl Ended {
    fn with_waker<R>(&self, f: impl FnOnce(&mut Option<Waker>) -> R) -> R {
        while self.lock.swap(true, Acquire) {
            core::hint::spin_loop();
        }
        // SAFETY: the lock is held.
        let r = f(unsafe { &mut *self.waker.get() });
        self.lock.store(false, Release);
        r
    }

    fn close(&self) {
        self.closed.store(true, Release);
        if let Some(waker) = self.with_waker(Option::take) {
            waker.wake();
        }
    }
}

/// The future of `write-via-stream` and `read-via-stream`: ready, with how it went, once the stream is closed.
struct Finish(Arc<Ended>);

impl<D> FutureProducer<D> for Finish {
    type Item = Outcome;

    fn poll_produce(self: Pin<&mut Self>, cx: &mut Context<'_>, _: StoreContextMut<D>, finish: bool) -> Poll<Result<Option<Outcome>>> {
        if self.0.closed.load(Acquire) {
            let result = if self.0.failed.load(Relaxed) { Err(ErrorCode::Io) } else { Ok(()) };
            return Poll::Ready(Ok(Some(result)));
        }
        if finish {
            return Poll::Ready(Ok(None));
        }
        self.0.with_waker(|w| *w = Some(cx.waker().clone()));
        Poll::Pending
    }
}

/// Takes what a component writes and gives it to the program.
struct Sink {
    write: fn(&[u8]) -> bool,
    ended: Arc<Ended>,
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.ended.close();
    }
}

impl<D> StreamConsumer<D> for Sink {
    type Item = u8;

    fn poll_consume(self: Pin<&mut Self>, _: &mut Context<'_>, store: StoreContextMut<D>, source: Source<u8>, _finish: bool) -> Poll<Result<StreamResult>> {
        let mut source = source.as_direct(store);
        let bytes = source.remaining();
        // An empty source is the writer asking whether it may write: it may.
        if bytes.is_empty() {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        let n = bytes.len();
        let got_out = (self.write)(bytes);
        source.mark_read(n);
        if got_out {
            Poll::Ready(Ok(StreamResult::Completed))
        } else {
            self.ended.failed.store(true, Relaxed);
            Poll::Ready(Ok(StreamResult::Dropped))
        }
    }
}

/// Gives a component what the program reads.
struct Reads {
    read: fn(&mut [u8]) -> Option<usize>,
    ended: Arc<Ended>,
}

impl Drop for Reads {
    fn drop(&mut self) {
        self.ended.close();
    }
}

impl<D> StreamProducer<D> for Reads {
    type Item = u8;
    type Buffer = VecBuffer<u8>;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        destination: Destination<'a, u8, VecBuffer<u8>>,
        _finish: bool,
    ) -> Poll<Result<StreamResult>> {
        // A destination with no room is the reader asking to wait until there is something: say there will be.
        if destination.remaining(store.as_context_mut()) == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        let mut destination = destination.as_direct(store, 4096);
        match (self.read)(destination.remaining()) {
            Some(0) => Poll::Ready(Ok(StreamResult::Dropped)),
            Some(n) => {
                destination.mark_written(n);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            None => {
                self.ended.failed.store(true, Relaxed);
                Poll::Ready(Ok(StreamResult::Dropped))
            }
        }
    }
}

/// Defines what `imports` (the names the component imports) ask for of `wasi:cli`. What is not there is left to the caller's
/// refusal of unknown imports.
pub fn add_cli(linker: &mut Linker<()>, imports: &[String], cli: &Arc<Cli>) -> Result<()> {
    for name in imports {
        if name.starts_with(ENVIRONMENT) {
            let mut i = linker.instance(name)?;
            let c = cli.clone();
            i.func_wrap("get-arguments", move |_, (): ()| Ok((c.args.clone(),)))?;
            let c = cli.clone();
            i.func_wrap("get-environment", move |_, (): ()| Ok((c.env.clone(),)))?;
            i.func_wrap("get-initial-cwd", |_, (): ()| Ok((None::<String>,)))?;
        } else if name.starts_with(EXIT) {
            let mut i = linker.instance(name)?;
            i.func_wrap("exit", |_, (status,): (core::result::Result<(), ()>,)| -> Result<()> { Err(Error::new(Exit(u32::from(status.is_err())))) })?;
            i.func_wrap("exit-with-code", |_, (code,): (u8,)| -> Result<()> { Err(Error::new(Exit(u32::from(code)))) })?;
        } else if name.starts_with(STDOUT) || name.starts_with(STDERR) {
            let write = if name.starts_with(STDOUT) { cli.out } else { cli.err };
            linker.instance(name)?.func_wrap_concurrent("write-via-stream", move |accessor: &Accessor<()>, (data,): (StreamReader<u8>,)| {
                Box::pin(async move {
                    let future = accessor.with(|mut access| -> Result<FutureReader<Outcome>> {
                        let ended = Arc::new(Ended::default());
                        data.pipe(&mut access, Sink { write, ended: ended.clone() })?;
                        FutureReader::new(&mut access, Finish(ended))
                    })?;
                    Ok((future,))
                })
            })?;
        } else if name.starts_with(STDIN) {
            let read = cli.input;
            linker.instance(name)?.func_wrap_concurrent("read-via-stream", move |accessor: &Accessor<()>, (): ()| {
                Box::pin(async move {
                    let both = accessor.with(|mut access| -> Result<(StreamReader<u8>, FutureReader<Outcome>)> {
                        let ended = Arc::new(Ended::default());
                        let stream = StreamReader::new(&mut access, Reads { read, ended: ended.clone() })?;
                        let future = FutureReader::new(&mut access, Finish(ended))?;
                        Ok((stream, future))
                    })?;
                    Ok((both,))
                })
            })?;
        }
    }
    Ok(())
}
