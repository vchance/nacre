//! What Wasmtime's `custom` platform asks its embedder for, with `std`, on a system it does not know: enough to link. The
//! compiler maps nothing, so each that would map says it failed. `unsafe` only for the names they are exported under,
//! which Wasmtime's own declarations give.

use std::sync::atomic::{AtomicPtr, Ordering::Relaxed};

static TLS: [AtomicPtr<u8>; 2] = [const { AtomicPtr::new(std::ptr::null_mut()) }; 2];

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    TLS[slot].load(Relaxed)
}
#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    TLS[slot].store(ptr, Relaxed)
}
#[unsafe(no_mangle)]
extern "C" fn wasmtime_page_size() -> usize {
    4096
}
#[unsafe(no_mangle)]
extern "C" fn wasmtime_mmap_new(_: usize, _: u32, _: &mut *mut u8) -> i32 {
    1
}
#[unsafe(no_mangle)]
extern "C" fn wasmtime_mmap_remap(_: *mut u8, _: usize, _: u32) -> i32 {
    1
}
#[unsafe(no_mangle)]
extern "C" fn wasmtime_munmap(_: *mut u8, _: usize) -> i32 {
    1
}
#[unsafe(no_mangle)]
extern "C" fn wasmtime_mprotect(_: *mut u8, _: usize, _: u32) -> i32 {
    1
}
#[unsafe(no_mangle)]
extern "C" fn wasmtime_memory_image_new(_: *const u8, _: usize, ret: &mut *mut u8) -> i32 {
    *ret = std::ptr::null_mut();
    0
}
#[unsafe(no_mangle)]
extern "C" fn wasmtime_memory_image_map_at(_: *mut u8, _: *mut u8, _: usize) -> i32 {
    1
}
#[unsafe(no_mangle)]
extern "C" fn wasmtime_memory_image_free(_: *mut u8) {}
