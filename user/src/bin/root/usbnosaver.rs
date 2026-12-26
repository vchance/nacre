//! What stands where `usbsaver.rs` is in every kernel that has no `usbfat`
//! beside its stick's driver: there are no reports, and no value of its types.

use super::disk::{Clients, Running};
use super::Boot;

pub(super) const CLIENTS: Clients = Clients::One;
/// The badge of the driver's first client.
pub(super) const BADGE: u64 = nacre_blk::CLIENT_BADGE;

pub(super) enum Saver {}

impl Saver {
    pub(super) fn name(&self) -> &'static str {
        match *self {}
    }

    pub(super) fn silent(&mut self, _: u64) -> bool {
        match *self {}
    }

    pub(super) fn domain(&self) -> u64 {
        match *self {}
    }

    pub(super) fn ended(&self) -> bool {
        match *self {}
    }

    pub(super) fn stop(self) -> Result<(), &'static str> {
        match self {}
    }
}

pub(super) enum Reports {}

impl Reports {
    pub(super) fn new(_: &Boot) -> Result<Option<Reports>, &'static str> {
        Ok(None)
    }

    pub(super) fn join(&mut self, _: &Boot, _: &mut Running, _: u64, _: u64, _: u64) -> Result<bool, &'static str> {
        match *self {}
    }

    pub(super) fn refuse(&mut self) {
        match *self {}
    }

    pub(super) fn wake(&self, _: bool) -> u64 {
        match *self {}
    }

    pub(super) fn tick(&mut self, _: u64, _: Option<u64>, _: Option<u64>) {
        match *self {}
    }
}
