//! Host tests for the portable kernel logic. Each module also has property
//! tests, which run many random cases and shrink a failure to a small one.

mod allocate;
mod budget;
mod cap;
mod devices;
mod closed;
mod cores;
mod domains;
mod elf;
mod ending;
mod fast;
mod faults;
mod frames;
mod harness;
mod ipc;
mod locks;
mod mapping;
mod metrics;
mod mm;
mod object;
mod priority;
mod queue;
mod records;
mod reply;
mod revoke;
mod scheduler;
mod slots;
mod shared;
mod space;
mod sync;
mod teardown;
mod window;
mod world;
mod threads;
mod timer;
mod tree;
