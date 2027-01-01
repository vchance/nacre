//! Throwaway: the allocations of one compilation, recorded, and replayed through std's heap on Nacre (`rt/src/blocks.rs`,
//! the file itself), through changed copies of it, and through two general allocators.
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

#[path = "../../wasm/engine/src/config.rs"]
mod config;
#[allow(dead_code)]
mod variant;

const PAGE: usize = 4096;

#[derive(Clone, Copy)]
struct Event {
    at: usize,
    to: usize,
    size: usize,
    align: u32,
    kind: u32,
}

static ON: AtomicBool = AtomicBool::new(false);
static BUFFER: AtomicUsize = AtomicUsize::new(0);
static COUNT: AtomicUsize = AtomicUsize::new(0);
const MOST: usize = 60_000_000;

fn note(event: Event) {
    if ON.load(SeqCst) {
        let n = COUNT.fetch_add(1, SeqCst);
        assert!(n < MOST);
        unsafe { (BUFFER.load(SeqCst) as *mut Event).add(n).write(event) };
    }
}

struct Noting;
unsafe impl GlobalAlloc for Noting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        note(Event { at: p as usize, to: 0, size: l.size(), align: l.align() as u32, kind: 0 });
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        note(Event { at: p as usize, to: 0, size: l.size(), align: l.align() as u32, kind: 1 });
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        note(Event { at: p as usize, to: q as usize, size: new, align: l.align() as u32, kind: 2 });
        q
    }
}
#[global_allocator]
static HEAP: Noting = Noting;

/// An allocator under replay.
trait Model {
    fn alloc(&mut self, l: Layout) -> *mut u8;
    fn free(&mut self, p: *mut u8, l: Layout);
    fn resize(&mut self, _p: *mut u8, _old: Layout, _new: Layout) -> bool {
        false
    }
    /// Bytes from the start ever used.
    fn used(&self) -> usize {
        0
    }
}

const REGION: usize = 2 << 30;

fn region() -> *mut u8 {
    static AT: AtomicUsize = AtomicUsize::new(0);
    if AT.load(SeqCst) == 0 {
        AT.store(unsafe { System.alloc(Layout::from_size_align(REGION, PAGE).unwrap()) } as usize, SeqCst);
    }
    AT.load(SeqCst) as *mut u8
}

/// `grow` of rust-std/sys/alloc.rs: objects, each twice the last, out of a budget of so many pages.
struct Budget {
    left: usize,
    growth: usize,
}

macro_rules! blocks_model {
    ($name:ident, $krate:ident) => {
        struct $name {
            blocks: $krate::Blocks,
            budget: Budget,
        }
        impl $name {
            fn new(pages: usize) -> Self {
                let base = region() as usize;
                Self { blocks: $krate::Blocks::new(base), budget: Budget { left: pages, growth: 16 } }
            }
        }
    };
}
use nacre_heap as current;
blocks_model!(Current, current);
blocks_model!(Changed, variant);

macro_rules! grower {
    ($budget:expr, $krate:ident) => {
        &mut |blocks: &mut $krate::Blocks, bytes: usize| {
            let budget: &mut Budget = $budget;
            let needed = bytes.div_ceil(PAGE);
            let room = (region() as usize + REGION - blocks.end()) / PAGE;
            let taken = nacre_heap::largest_object(budget.growth, needed, room, |pages| {
                let cost = pages + pages.div_ceil(512);
                if cost > budget.left {
                    return false;
                }
                budget.left -= cost;
                true
            });
            let Some(pages) = taken else { return false };
            unsafe { blocks.mapped(pages * PAGE) };
            budget.growth *= 2;
            true
        }
    };
}

impl Model for Current {
    fn alloc(&mut self, l: Layout) -> *mut u8 {
        let budget = &mut self.budget;
        self.blocks.allocate(l, grower!(budget, current))
    }
    fn free(&mut self, p: *mut u8, l: Layout) {
        unsafe { self.blocks.free(p, l) }
    }
    fn used(&self) -> usize {
        self.blocks.used_to() - region() as usize
    }
}

struct InPlace(Changed, bool);
impl Model for InPlace {
    fn alloc(&mut self, l: Layout) -> *mut u8 {
        let budget = &mut self.0.budget;
        self.0.blocks.allocate(l, grower!(budget, variant))
    }
    fn free(&mut self, p: *mut u8, l: Layout) {
        unsafe { self.0.blocks.free(p, l) }
    }
    fn resize(&mut self, p: *mut u8, old: Layout, new: Layout) -> bool {
        if !self.1 {
            return false;
        }
        let budget = &mut self.0.budget;
        unsafe { self.0.blocks.resize(p, old, new, grower!(budget, variant)) }
    }
    fn used(&self) -> usize {
        self.0.blocks.used_to() - region() as usize
    }
}

struct Talc(talc::Talc<talc::ErrOnOom>);
impl Model for Talc {
    fn alloc(&mut self, l: Layout) -> *mut u8 {
        unsafe { self.0.malloc(l).map_or(std::ptr::null_mut(), |p| p.as_ptr()) }
    }
    fn free(&mut self, p: *mut u8, l: Layout) {
        unsafe { self.0.free(std::ptr::NonNull::new(p).unwrap(), l) }
    }
    fn resize(&mut self, p: *mut u8, old: Layout, new: Layout) -> bool {
        let p = std::ptr::NonNull::new(p).unwrap();
        if new.size() >= old.size() {
            unsafe { self.0.grow_in_place(p, old, new.size()).is_ok() }
        } else {
            unsafe { self.0.shrink(p, old, new.size()) };
            true
        }
    }
}

struct Tlsf(rlsf::Tlsf<'static, u64, u64, 40, 16>);
impl Model for Tlsf {
    fn alloc(&mut self, l: Layout) -> *mut u8 {
        self.0.allocate(l).map_or(std::ptr::null_mut(), |p| p.as_ptr())
    }
    fn free(&mut self, p: *mut u8, l: Layout) {
        unsafe { self.0.deallocate(std::ptr::NonNull::new(p).unwrap(), l.align()) }
    }
}

/// The events through `model`: false where it had no memory.
fn replay(events: &[Event], model: &mut dyn Model, mut seen: impl FnMut(usize, &dyn Model, Option<Layout>, Option<Layout>)) -> bool {
    let mut live: HashMap<usize, (usize, Layout)> = HashMap::new();
    for (n, e) in events.iter().enumerate() {
        let layout = Layout::from_size_align(e.size, e.align as usize).unwrap();
        match e.kind {
            0 => {
                let p = model.alloc(layout);
                if p.is_null() {
                    return false;
                }
                live.insert(e.at, (p as usize, layout));
                seen(n, model, Some(layout), None);
            }
            1 => {
                if let Some((p, l)) = live.remove(&e.at) {
                    model.free(p as *mut u8, l);
                    seen(n, model, None, Some(l));
                }
            }
            _ => {
                let old = live.remove(&e.at);
                if let Some((p, l)) = old {
                    if model.resize(p as *mut u8, l, layout) {
                        live.insert(e.to, (p, layout));
                        seen(n, model, Some(layout), Some(l));
                        continue;
                    }
                }
                let q = model.alloc(layout);
                if q.is_null() {
                    return false;
                }
                live.insert(e.to, (q as usize, layout));
                seen(n, model, Some(layout), None);
                if let Some((p, l)) = old {
                    model.free(p as *mut u8, l);
                    seen(n, model, None, Some(l));
                }
            }
        }
    }
    true
}

fn least(mut fits: impl FnMut(usize) -> bool) -> usize {
    let (mut low, mut high) = (1, (REGION / PAGE) - 16);
    assert!(fits(high), "does not fit the region");
    while low < high {
        let middle = (low + high) / 2;
        if fits(middle) { high = middle } else { low = middle + 1 }
    }
    low
}

const MIB: f64 = 1048576.0;

fn rounded(l: Layout) -> (usize, Option<usize>) {
    let size = l.size().max(l.align()).max(16);
    if size <= 2048 {
        let size = size.next_power_of_two();
        (size, Some(size.trailing_zeros() as usize - 4))
    } else {
        (l.size().div_ceil(PAGE) * PAGE, None)
    }
}

fn report(events: &[Event]) {
    // The sizes asked for.
    let mut by: [(usize, usize); 40] = [(0, 0); 40];
    let (mut grows, mut copied, mut biggest) = (0usize, 0usize, Vec::new());
    for e in events {
        if e.kind != 1 {
            let b = e.size.max(1).next_power_of_two().trailing_zeros() as usize;
            by[b].0 += 1;
            by[b].1 += e.size;
        }
        if e.kind == 2 {
            grows += 1;
            copied += e.size;
            biggest.push(e.size);
        }
    }
    biggest.sort_unstable_by(|a, b| b.cmp(a));
    biggest.truncate(8);
    println!("events {}, reallocs {grows} (new sizes sum {:.1} MiB), largest {biggest:?}", events.len(), copied as f64 / MIB);
    for (b, (n, bytes)) in by.iter().enumerate().filter(|(_, x)| x.0 > 0) {
        println!("  up to {:>9}: {n:>9} requests, {:>8.1} MiB in all", 1usize << b, *bytes as f64 / MIB);
    }

    // The current heap with no limit: what is live, and where the room goes.
    let mut current = Current::new(REGION / PAGE - 16);
    let (mut asked, mut round, mut large) = (0usize, 0usize, 0usize);
    let (mut asked_most, mut round_most, mut large_most) = (0, 0, 0);
    let mut count = [0usize; 8];
    let mut count_most = [0usize; 8];
    let mut used = 0;
    let mut at_peak = (0, [0usize; 8], 0, 0);
    replay(events, &mut current, |_, model, new, old| {
        if let Some(l) = new {
            let (r, class) = rounded(l);
            asked += l.size();
            round += r;
            match class {
                Some(c) => {
                    count[c] += 1;
                    count_most[c] = count_most[c].max(count[c]);
                }
                None => large += r,
            }
            asked_most = asked_most.max(asked);
            round_most = round_most.max(round);
            large_most = large_most.max(large);
        }
        if let Some(l) = old {
            let (r, class) = rounded(l);
            asked -= l.size();
            round -= r;
            match class {
                Some(c) => count[c] -= 1,
                None => large -= r,
            }
        }
        if model.used() > used {
            used = model.used();
            at_peak = (asked, count, large, round);
        }
    });
    let pinned: usize = (0..8).map(|c| count_most[c] * (16 << c)).sum();
    let live_small: usize = (0..8).map(|c| at_peak.1[c] * (16 << c)).sum();
    println!("most asked for at once        {:8.1} MiB", asked_most as f64 / MIB);
    println!("most at once, rounded up      {:8.1} MiB", round_most as f64 / MIB);
    println!("large blocks, most at once    {:8.1} MiB", large_most as f64 / MIB);
    println!("heap used                     {:8.1} MiB", used as f64 / MIB);
    println!("  of it small lists hold      {:8.1} MiB (the sum of each size's own most)", pinned as f64 / MIB);
    println!("  of it large region          {:8.1} MiB", (used - pinned.min(used)) as f64 / MIB);
    println!("when it last grew: asked {:.1}, rounded {:.1}, small live {:.1} (free in small lists {:.1}), large live {:.1} MiB",
        at_peak.0 as f64 / MIB, at_peak.3 as f64 / MIB, live_small as f64 / MIB, (pinned - live_small) as f64 / MIB, at_peak.2 as f64 / MIB);
    for c in 0..8 {
        println!("  size {:>5}: most {:>8} = {:6.2} MiB, live when it last grew {:6.2} MiB", 16 << c, count_most[c], (count_most[c] * (16 << c)) as f64 / MIB, (at_peak.1[c] * (16 << c)) as f64 / MIB);
    }

    // The least heap budget for each allocator.
    let say = |name: &str, pages: usize| println!("least heap budget, {name:<42} {:8.1} MiB", (pages * PAGE) as f64 / MIB);
    say("today's heap", least(|p| replay(events, &mut Current::new(p), |_, _, _, _| {})));
    for (name, from_free, in_place) in [("small runs from free pages", true, false), ("realloc in place", false, true), ("both", true, true)] {
        say(
            name,
            least(|p| {
                let mut m = InPlace(Changed::new(p), in_place);
                m.0.blocks.runs_from_free = from_free;
                replay(events, &mut m, |_, _, _, _| {})
            }),
        );
    }
    say(
        "talc (boundary tags), one region",
        least(|p| {
            let mut talc = talc::Talc::new(talc::ErrOnOom);
            if unsafe { talc.claim(talc::Span::from_base_size(region(), p * PAGE)) }.is_err() {
                return false;
            }
            replay(events, &mut Talc(talc), |_, _, _, _| {})
        }),
    );
    say(
        "rlsf (TLSF), one region, realloc copies",
        least(|p| {
            let mut tlsf = rlsf::Tlsf::new();
            let pool: &'static mut [std::mem::MaybeUninit<u8>] = unsafe { std::slice::from_raw_parts_mut(region().cast(), p * PAGE) };
            tlsf.insert_free_block(pool);
            replay(events, &mut Tlsf(tlsf), |_, _, _, _| {})
        }),
    );
}

fn main() {
    let buffer = unsafe { System.alloc(Layout::array::<Event>(MOST).unwrap()) };
    BUFFER.store(buffer as usize, SeqCst);
    for path in std::env::args().skip(1) {
        let wasm = std::fs::read(&path).unwrap();
        COUNT.store(0, SeqCst);
        ON.store(true, SeqCst);
        let compiled = wasmtime::Engine::new(&config::config().unwrap()).unwrap().precompile_component(&wasm).unwrap();
        ON.store(false, SeqCst);
        println!("=== {path}: {} bytes -> {}", wasm.len(), compiled.len());
        let events = unsafe { std::slice::from_raw_parts(buffer as *const Event, COUNT.load(SeqCst)) };
        report(events);
    }
}
