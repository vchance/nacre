//! Host tests for the portable kernel logic. Each module also has property
//! tests, which run many random cases and shrink a failure to a small one.

mod cap;
mod elf;
mod frames;
mod mm;
mod object;
mod queue;
mod space;
mod sync;
