//! `REVOKE` (`docs/revocation.md`): deleting everything derived from a
//! capability, by walking the derivation tree down to a leaf, deleting it, and
//! again until the capability has no children.
//!
//! # Steps
//!
//! The work runs under the global lock with every table, at most `BATCH`
//! actions at a time. An action is deleting one capability that has no
//! children, or removing one mapping: what such a leaf has mapped, or what
//! `MAP_INTO` derived from it, goes before it does. Between batches the thread
//! is left as one in a `DESTROY` is (`After::Work`): its core takes its
//! interrupts, may preempt it, and others may take the lock. The tree is whole
//! after every action, so anything may happen between batches.
//!
//! # What an action costs
//!
//! Fixed by the kernel's tables, however much is revoked. Finding the leaf
//! follows first children from where the walk was, at most `PLACES` links, and
//! over a whole walk each link is followed about once. Deleting it repoints
//! its neighbours (it has no children), looks at every
//! thread, wakes at most every thread, and may let go of one object. Removing
//! a mapping (the head of one of the leaf's two rings, `mapping.rs`) is one
//! shootdown, and a batch unmaps at most `UNMAP_PAGES` pages: a mapping
//! larger than what is left of that, of memory or of a device, is unmapped
//! in part from its end and is the head of its ring again for the next
//! batch.
//!
//! # Why it gets to the end
//!
//! A `REVOKE` that its first hold does not finish *closes* what is below the
//! root before it takes any more of it (`tree::closing`): nothing can be
//! derived from a closed capability, mapped or attached through it, or passed on
//! with it (`refuse_closed`). That pass unmaps and frees nothing, and does
//! more in a hold than all other cores can add between two. Then the walk
//! above has a fixed amount to do. It looks at each capability on its way
//! down; if one is open, because another `REVOKE` that had closed it was broken
//! off, the first pass runs again. If this one is broken off, all it closed
//! is open in that moment.

use super::*;
use crate::tree::Steps;

/// How many actions one hold of the lock does. One under loom, so that the
/// models interleave calls between actions.
const BATCH: usize = if cfg!(loom) { 1 } else { 16 };

/// Where a thread's `REVOKE` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Revocation {
    /// The slot the call named, and the id of the capability that was in it.
    slot: u64,
    root: u64,
    /// A node at or below the root's, to go on from, and the id of its
    /// capability. A capability that was below the root stays below it while
    /// both exist: deleting one between them only moves it up as far.
    cursor: Option<(u16, u64)>,
    /// Table capabilities deleted so far: the call's answer.
    deleted: u64,
}

impl<H: Host> Locked<'_, '_, H> {
    /// `REVOKE` by thread `t` of domain `d`: the first batch. `Err` is what is
    /// left of the thread if that was not all.
    pub(super) fn revoke(&mut self, t: usize, d: usize, slot: u64) -> Result<Reply, Flow> {
        let root = match self.tables[d].get(slot) {
            Ok(capability) => capability.id,
            Err(error) => return Ok(Err(status_of(error))),
        };
        self.s.metrics.revocation();
        let mut revocation = Revocation {
            slot,
            root,
            cursor: None,
            deleted: 0,
        };
        // Most are done in this hold, and close nothing.
        match self.revoke_batch(d, &mut revocation, None) {
            Some(reply) => Ok(reply),
            None => {
                self.s.working.fetch_or(1 << t, Relaxed);
                Err(self.revoke_later(t, revocation))
            }
        }
    }

    /// The next hold of thread `t`'s `REVOKE`, which is not dying (`advance`):
    /// more of the first pass and, once that is over, the next batch.
    pub(super) fn continue_revoke(&mut self, t: usize, mut revocation: Revocation) -> Flow {
        let d = self.s.domain_of(t);
        match self.revoke_batch(d, &mut revocation, Some(t)) {
            Some(reply) => {
                self.clear_work(t);
                self.s.complete(t, reply)
            }
            None => self.revoke_later(t, revocation),
        }
    }

    fn revoke_later(&mut self, t: usize, revocation: Revocation) -> Flow {
        self.s.metrics.revocation_preempted();
        self.s.thread(t).work = Some(Work::Revoke(revocation));
        Flow::Working(false)
    }

    /// At most `BATCH` actions of `revocation`, by a thread of domain `d`. The
    /// call's reply when there is nothing left to do, and `None` until then.
    ///
    /// From the second hold on `closer` is the thread: nothing is then
    /// taken before all of it is closed.
    fn revoke_batch(
        &mut self,
        d: usize,
        revocation: &mut Revocation,
        closer: Option<usize>,
    ) -> Option<Reply> {
        // The pages one hold unmaps; how many things it does, `BATCH` says.
        let mut allowance = Allowance::new((usize::MAX, self.g.unmap_step.1));
        let mut steps = Steps::new(self.g.cores);
        if let Some(t) = closer {
            if self.tables[d].get(revocation.slot).map(|c| c.id) != Ok(revocation.root) {
                return Some(Err(status::GONE));
            }
            let place = slot_place(d, revocation.slot as usize);
            let root = self.g.tree.node(place).expect("a capability has a node");
            if !self.g.tree.closes(t) {
                self.g.tree.begin_closing(t, root);
            }
            self.g.tree.resume_closing(t);
            if !self.g.tree.close_some(t, &mut steps) {
                return None;
            }
        }
        for _ in 0..BATCH {
            // The capability revoked through is no longer where it was named:
            // deleted, moved away, or revoked by another. What was derived
            // from it may be another's child by now, so the walk stops.
            if self.tables[d].get(revocation.slot).map(|c| c.id) != Ok(revocation.root) {
                return Some(Err(status::GONE));
            }
            let root = self
                .g
                .tree
                .node(slot_place(d, revocation.slot as usize))
                .expect("a capability has a node");
            let from = revocation
                .cursor
                .filter(|&(node, id)| {
                    let at = self.g.tree.at(node);
                    at.and_then(|at| self.capability_at(at)).map(|c| c.id) == Some(id)
                })
                .map_or(root, |(node, _)| node);
            let leaf = match closer {
                None => self.g.tree.leaf_below(from),
                Some(t) => match self.g.tree.closed_leaf_below(from, root) {
                    Some(leaf) => leaf,
                    // One is open. All are closed again first, from the root:
                    // while only some were, its holder could open another.
                    None => {
                        revocation.cursor = None;
                        self.g.tree.close_again(t);
                        if !self.g.tree.close_some(t, &mut steps) {
                            return None;
                        }
                        continue;
                    }
                },
            };
            let place = self.g.tree.at(leaf).expect("a node in the tree is somewhere");
            let id = self.capability_at(place).expect("a node has a capability").id;
            revocation.cursor = Some((leaf, id));
            // The revoked capability's own mappings stay; what was mapped into
            // others through it goes. Below it, what stands in the way of
            // deleting a capability goes too (`blocking`).
            let own = leaf != root && place < TABLE_PLACES;
            let mapped = self.first_mapped(place, mapping::DERIVED).or_else(|| {
                own.then(|| self.blocking(place / cap::SLOTS, place % cap::SLOTS))?
            });
            if let Some(record) = mapped {
                // As many pages as one hold may unmap end it; a mapping not
                // finished is found here again by the next.
                if allowance.spent() {
                    return None;
                }
                self.unmap_within(record, &mut allowance);
                continue;
            }
            // And what a device was let reach through it (`dma_blocks`).
            if own && self.dma_blocks(place / cap::SLOTS, place % cap::SLOTS) {
                if allowance.spent() {
                    return None;
                }
                self.dma_unblock(place / cap::SLOTS, place % cap::SLOTS, &mut allowance);
                continue;
            }
            // No pagers to close first (`pagers_block`): a capability below the
            // root has `RECEIVE` only if the root has it, so none deleted here
            // is the last that receives.
            if leaf == root {
                return Some(Ok(Some(short([status::OK, revocation.deleted, 0, 0]))));
            }
            let parent = self.g.tree.parent(leaf).expect("below the root");
            let at = self.g.tree.at(parent).expect("a parent is somewhere");
            let parent_id = self.capability_at(at).expect("a node has a capability").id;
            revocation.cursor = Some((parent, parent_id));
            if place < TABLE_PLACES {
                self.delete_finish(place / cap::SLOTS, place % cap::SLOTS);
                revocation.deleted += 1;
                self.s.metrics.capability_revoked();
            } else {
                self.delete_handler(place);
            }
        }
        None
    }

    /// Takes the fault handler at `place`, which the walk has reached, from
    /// its domain or thread.
    fn delete_handler(&mut self, place: usize) {
        if place >= PAGER_BASE {
            self.close_pager(place);
            return;
        }
        let handler = if place < TABLE_PLACES + MAX_DOMAINS {
            self.domain(place - TABLE_PLACES).handler.take()
        } else {
            let t = place - TABLE_PLACES - MAX_DOMAINS;
            self.s.thread(t).handler.take()
        };
        self.drop_handler(place, handler.expect("a node has a capability"));
    }
}
