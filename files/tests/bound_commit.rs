//! `bound/` in the budget of a small machine, 32 MiB: transactions only; the
//! mappings and the conflict log are empty.
//!
//! No test harness.

mod bound;
mod budget;

fn main() {
    // Minutes on a drive of gigabytes: with the daily run, not a pull request's.
    if std::env::var("NACRE_SHORT").is_ok_and(|short| short == "1") {
        println!("bound_commit: left to the daily run");
        return;
    }
    bound::run(false);
}
