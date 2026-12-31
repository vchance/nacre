//! `bound/` with everything held at once, in the budget of the largest step, which
//! a PC or laptop gets
//! (`FILES_PAGES_MOST` in the root task): the conflict log, the mappings, the
//! transactions and content not yet written.
//!
//! No test harness.

mod bound;
mod budget;

fn main() {
    // As `bound_commit`: with the daily run.
    if std::env::var("NACRE_SHORT").is_ok_and(|short| short == "1") {
        println!("bound_full_most: left to the daily run");
        return;
    }
    budget::on_a_larger_machine("FILES_PAGES_MOST");
    bound::run(true);
}
