//! A compiled core module that imports `wasi_snapshot_preview1`, linked to [`crate::wasi1`] and run (docs/design-wasm-programs.md, stage
//! W2). The functions themselves are in `wasi1.rs`, which knows no Wasmtime; here they are only defined for an instance, with the
//! memory they work in, and the module is looked at before anything of it runs: every import that is not given is named, at once, and
//! what the module exports must be a command with a memory.
//!
//! The module runs on a fiber stack with a page below it, as a component does (`instantiate_async`, `call_async`): its start function
//! too, after the check of the imports. Its memories and tables are limited by [`Budget`].

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use wasmtime::{Caller, Engine, Error, ExternType, Extern, Instance, Linker, Module, ResourceLimiter, Result, Store};

use crate::cli::Exit;
use crate::exec::{Pause, block_on};
use crate::wasi1::{FUNCTIONS, Host, Mem, Polled, done, e};

/// The one module a core module may import from.
pub const MODULE: &str = "wasi_snapshot_preview1";

/// What a module's memories and tables may come to, all together. The run's own memory (`--mem`) is what usually ends first; these are
/// the bounds for a module that asks for much at once, so that the answer is the module's `memory.grow` returning -1 or its start being
/// refused, and not the runner running out.
pub const MEMORY_MOST: usize = 128 << 20;
pub const TABLE_ELEMENTS_MOST: usize = 1_000_000;
const MEMORIES_MOST: usize = 8;
const TABLES_MOST: usize = 8;

/// The limiter: the total of the bytes of every linear memory.
#[derive(Default)]
pub struct Budget {
    used: usize,
    /// What the growth that is being asked for would add: given back if it fails (`memory_grow_failed`).
    asked: usize,
}

impl ResourceLimiter for Budget {
    fn memory_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> Result<bool> {
        // Wasmtime asks before it looks at the memory's own maximum: a growth past it fails whatever is said here, and is not counted.
        if maximum.is_some_and(|most| desired > most) {
            return Ok(false);
        }
        let more = desired.saturating_sub(current);
        match self.used.checked_add(more) {
            Some(total) if total <= MEMORY_MOST => {
                self.used = total;
                self.asked = more;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// A growth that was allowed and then failed (the allocation did not come) is not kept.
    fn memory_grow_failed(&mut self, _error: Error) -> Result<()> {
        self.used = self.used.saturating_sub(self.asked);
        self.asked = 0;
        Ok(())
    }

    fn table_growing(&mut self, _current: usize, desired: usize, _maximum: Option<usize>) -> Result<bool> {
        Ok(desired <= TABLE_ELEMENTS_MOST)
    }

    fn instances(&self) -> usize {
        1
    }

    fn memories(&self) -> usize {
        MEMORIES_MOST
    }

    fn tables(&self) -> usize {
        TABLES_MOST
    }
}

pub struct State {
    host: Host,
    budget: Budget,
}

/// A module loaded and started up to its `_start`.
pub struct Started {
    store: Store<State>,
    instance: Instance,
}

/// What the module asks for that is not given, or does not have that a command must: one line for a person, naming all of it.
fn check(module: &Module) -> Result<()> {
    let mut missing: Vec<String> = Vec::new();
    for import in module.imports() {
        let given = import.module() == MODULE && matches!(import.ty(), ExternType::Func(_)) && FUNCTIONS.contains(&import.name());
        if !given {
            missing.push(alloc::format!("`{}::{}`", import.module(), import.name()));
        }
    }
    if !missing.is_empty() {
        let shown = missing.len().min(5);
        let mut said = missing[..shown].join(", ");
        if missing.len() > shown {
            said.push_str(&alloc::format!(" and {} more", missing.len() - shown));
        }
        return Err(Error::msg(alloc::format!("the module asked for {said}, which it is not given")));
    }
    if !matches!(module.get_export("memory"), Some(ExternType::Memory(_))) {
        return Err(Error::msg("the module does not export its memory as `memory`, which WASI needs"));
    }
    match module.get_export("_start") {
        Some(ExternType::Func(f)) if f.params().len() == 0 && f.results().len() == 0 => {}
        Some(ExternType::Func(_)) => return Err(Error::msg("the module's `_start` takes or gives something: it is not a command")),
        _ => return Err(Error::msg("the module has no `_start`: it is not a command")),
    }
    Ok(())
}

/// Runs `f` with the module's memory and the host.
fn with_memory<R>(caller: &mut Caller<'_, State>, f: impl FnOnce(&mut Host, &mut Mem<'_>) -> R) -> core::result::Result<R, u16> {
    let Some(Extern::Memory(memory)) = caller.get_export("memory") else { return Err(e::NOTCAPABLE) };
    let (data, state) = memory.data_and_store_mut(&mut *caller);
    Ok(f(&mut state.host, &mut Mem(data)))
}

macro_rules! calls {
    ($linker:expr; $( $name:literal => |$h:ident, $m:ident $(, $a:ident: $t:ty)*| $body:expr; )*) => {
        $(
            $linker.func_wrap(MODULE, $name, |mut caller: Caller<'_, State> $(, $a: $t)*| -> u32 {
                match with_memory(&mut caller, |$h, $m| done($body)) {
                    Ok(code) => code,
                    Err(code) => u32::from(code),
                }
            })?;
        )*
    };
}

fn define(linker: &mut Linker<State>) -> Result<()> {
    calls! { linker;
        "args_get" => |h, m, argv: u32, buf: u32| h.args_get(m, argv, buf);
        "args_sizes_get" => |h, m, count: u32, size: u32| h.args_sizes_get(m, count, size);
        "environ_get" => |h, m, env: u32, buf: u32| h.environ_get(m, env, buf);
        "environ_sizes_get" => |h, m, count: u32, size: u32| h.environ_sizes_get(m, count, size);
        "clock_res_get" => |h, m, id: u32, out: u32| h.clock_res_get(m, id, out);
        "clock_time_get" => |h, m, id: u32, precision: u64, out: u32| h.clock_time_get(m, id, precision, out);
        "fd_advise" => |h, _m, fd: u32, _offset: u64, _len: u64, advice: u32| h.fd_advise(fd, advice);
        "fd_allocate" => |h, _m, fd: u32, offset: u64, len: u64| h.fd_allocate(fd, offset, len);
        "fd_close" => |h, _m, fd: u32| h.fd_close(fd);
        "fd_datasync" => |h, _m, fd: u32| h.fd_datasync(fd);
        "fd_fdstat_get" => |h, m, fd: u32, out: u32| h.fd_fdstat_get(m, fd, out);
        "fd_fdstat_set_flags" => |h, _m, fd: u32, flags: u32| h.fd_fdstat_set_flags(fd, flags);
        "fd_fdstat_set_rights" => |h, _m, fd: u32, base: u64, inheriting: u64| h.fd_fdstat_set_rights(fd, base, inheriting);
        "fd_filestat_get" => |h, m, fd: u32, out: u32| h.fd_filestat_get(m, fd, out);
        "fd_filestat_set_size" => |h, _m, fd: u32, size: u64| h.fd_filestat_set_size(fd, size);
        "fd_filestat_set_times" => |h, _m, fd: u32, _atim: u64, _mtim: u64, flags: u32| h.fd_filestat_set_times(fd, flags);
        "fd_pread" => |h, m, fd: u32, iovs: u32, count: u32, offset: u64, out: u32| h.fd_read(m, fd, iovs, count, out, Some(offset));
        "fd_prestat_dir_name" => |h, m, fd: u32, path: u32, len: u32| h.fd_prestat_dir_name(m, fd, path, len);
        "fd_prestat_get" => |h, m, fd: u32, out: u32| h.fd_prestat_get(m, fd, out);
        "fd_pwrite" => |h, m, fd: u32, iovs: u32, count: u32, offset: u64, out: u32| h.fd_write(m, fd, iovs, count, out, Some(offset));
        "fd_read" => |h, m, fd: u32, iovs: u32, count: u32, out: u32| h.fd_read(m, fd, iovs, count, out, None);
        "fd_readdir" => |h, m, fd: u32, buf: u32, len: u32, cookie: u64, used: u32| h.fd_readdir(m, fd, buf, len, cookie, used);
        "fd_renumber" => |h, _m, from: u32, to: u32| h.fd_renumber(from, to);
        "fd_seek" => |h, m, fd: u32, offset: i64, whence: u32, out: u32| h.fd_seek(m, fd, offset, u8::try_from(whence).unwrap_or(u8::MAX), out);
        "fd_sync" => |h, _m, fd: u32| h.fd_sync(fd);
        "fd_tell" => |h, m, fd: u32, out: u32| h.fd_tell(m, fd, out);
        "fd_write" => |h, m, fd: u32, iovs: u32, count: u32, out: u32| h.fd_write(m, fd, iovs, count, out, None);
        "path_create_directory" => |h, m, fd: u32, path: u32, len: u32| h.path_create_directory(m, fd, (path, len));
        "path_filestat_get" => |h, m, fd: u32, flags: u32, path: u32, len: u32, out: u32| h.path_filestat_get(m, fd, flags, (path, len), out);
        "path_filestat_set_times" => |h, _m, fd: u32, _flags: u32, _path: u32, _len: u32, _atim: u64, _mtim: u64, fst: u32| h.path_filestat_set_times(fd, fst);
        "path_link" => |h, _m, fd: u32, _flags: u32, _path: u32, _len: u32, _new_fd: u32, _new_path: u32, _new_len: u32| h.path_unsupported(fd);
        "path_open" => |h, m, fd: u32, _dirflags: u32, path: u32, len: u32, oflags: u32, base: u64, _inheriting: u64, fdflags: u32, out: u32|
            h.path_open(m, fd, (path, len), (oflags, fdflags), base, out);
        "path_readlink" => |h, _m, fd: u32, _path: u32, _len: u32, _buf: u32, _buf_len: u32, _used: u32| h.path_unsupported(fd);
        "path_remove_directory" => |h, m, fd: u32, path: u32, len: u32| h.path_remove_directory(m, fd, (path, len));
        "path_rename" => |h, m, fd: u32, path: u32, len: u32, new_fd: u32, new_path: u32, new_len: u32| h.path_rename(m, fd, (path, len), new_fd, (new_path, new_len));
        "path_symlink" => |h, _m, _old: u32, _old_len: u32, fd: u32, _new: u32, _new_len: u32| h.path_unsupported(fd);
        "path_unlink_file" => |h, m, fd: u32, path: u32, len: u32| h.path_unlink_file(m, fd, (path, len));
        "proc_raise" => |h, _m, signal: u32| h.proc_raise(signal);
        "random_get" => |h, m, buf: u32, len: u32| h.random_get(m, buf, len);
        "sched_yield" => |h, _m| h.sched_yield();
        "sock_accept" => |h, _m, fd: u32, _flags: u32, _out: u32| h.sock(fd);
        "sock_recv" => |h, _m, fd: u32, _data: u32, _len: u32, _flags: u32, _out_len: u32, _out_flags: u32| h.sock(fd);
        "sock_send" => |h, _m, fd: u32, _data: u32, _len: u32, _flags: u32, _out: u32| h.sock(fd);
        "sock_shutdown" => |h, _m, fd: u32, _how: u32| h.sock(fd);
    }
    // Ends the program, with the code (255 at the most: a code above it is still a failure).
    linker.func_wrap(MODULE, "proc_exit", |_: Caller<'_, State>, code: u32| -> Result<()> { Err(Error::new(Exit(code.min(255)))) })?;
    // The one call that waits. It runs on the fiber and sleeps through the runner's own pause, which the person's interrupt key ends.
    linker.func_wrap_async(MODULE, "poll_oneoff", |mut caller: Caller<'_, State>, (subs, out, count, events): (u32, u32, u32, u32)| {
        Box::new(async move {
            let mut step = with_memory(&mut caller, |h, m| h.poll_oneoff(m, subs, out, count, events)).and_then(|r| r);
            loop {
                match step {
                    Err(code) => return u32::from(code),
                    Ok(Polled::Done(_)) => return 0,
                    Ok(Polled::Sleep(until)) => {
                        Pause::new(until).await;
                        step = with_memory(&mut caller, |h, m| h.poll_resume(m)).and_then(|r| r);
                    }
                }
            }
        })
    })?;
    Ok(())
}

/// Reads a core module made by our compiler tool, checks what it imports and exports, and makes an instance (its start function runs
/// here, on a fiber). Nothing of it has run before the check.
///
/// # Safety
/// `bytes` must be a file made by our compiler tool (`nacre_wasm_engine::config`, Pulley), or one a person chose to trust: Wasmtime runs it
/// as native code is run, with all the rights of the program, and checks nothing of it (docs/design-wasm-programs.md section 1).
pub unsafe fn load_module(engine: &Engine, bytes: &'static [u8], host: Host) -> Result<Started> {
    // SAFETY: the caller's: the file is trusted as a native program is, and it is not copied: the engine runs from these very bytes, which the
    // caller keeps mapped and unwritten for as long as the module lives (the contract of `deserialize_raw`; see `host::load`).
    let module = unsafe { Module::deserialize_raw(engine, core::ptr::NonNull::from(bytes))? };
    check(&module)?;
    let mut linker = Linker::<State>::new(engine);
    define(&mut linker)?;
    let mut store = Store::new(engine, State { host, budget: Budget::default() });
    store.limiter(|state| &mut state.budget);
    let instance = block_on(linker.instantiate_async(&mut store, &module))??;
    Ok(Started { store, instance })
}

impl Started {
    /// Runs `_start`. The exit status is the module's own: 0 if it returns, or what `proc_exit` said. A trap is an `Err`.
    pub fn run(&mut self) -> Result<u32> {
        let start = self.instance.get_typed_func::<(), ()>(&mut self.store, "_start")?;
        match block_on(start.call_async(&mut self.store, ())).and_then(|r| r) {
            Ok(()) => Ok(0),
            Err(e) => match e.root_cause().downcast_ref::<Exit>() {
                Some(Exit(code)) => Ok(*code),
                None => Err(e),
            },
        }
    }
}
