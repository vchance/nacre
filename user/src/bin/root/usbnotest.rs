//! What stands where `usbtest.rs` is in every kernel but `usb-restart-test`:
//! there is no test, and no value of its type.

use super::disk::Running;
use super::{Boot, Xhci};

#[allow(dead_code)]
pub(super) struct Where<'a> {
    pub xhci: &'a Xhci,
    pub xhci_domain: u64,
    pub disk: Option<u64>,
    pub memory: u64,
    /// And its pages.
    pub pages: usize,
}

pub(super) enum Test {}

impl Test {
    pub(super) fn from_options(_: &Boot) -> Result<Option<Test>, &'static str> {
        Ok(None)
    }

    pub(super) fn xhci_flags(&mut self) -> u64 {
        match *self {}
    }

    pub(super) fn disk_flags(&mut self) -> u64 {
        match *self {}
    }

    pub(super) fn port_off(&mut self) {
        match *self {}
    }

    pub(super) fn ready(&mut self, _: &Running) -> Result<(), &'static str> {
        match *self {}
    }

    pub(super) fn deadline(&self) -> u64 {
        match *self {}
    }

    pub(super) fn tick(&mut self, _: &Where) -> Result<(), &'static str> {
        match *self {}
    }

    pub(super) fn given_up(&mut self) -> Result<(), &'static str> {
        match *self {}
    }
}
