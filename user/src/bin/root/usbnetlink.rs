//! `usbroot`'s half of the link to the network's supervisor
//! (`docs/design-usb.md` 7.4, "Joining it"): one call taken at a look, the
//! session of the adapter bound when it is offered, unbound when it is over.
//! What to answer and what counts is `nacre_supervise::adapter::Port`; here
//! are the calls to `xhci` and the capabilities.

use nacre_supervise::adapter::{Answer, Bind, Port, Say, Seen, Serve, CALL};
use user::link::usb::{
    doorbell_bit, verdict, At, Record, AGAIN as BIND_AGAIN, BIND, FULL, GONE, NAME_NET, OK, PORT_OFF, SESSIONS,
    SUPERVISOR_NET_LINK, UNBIND,
};
use user::rights::{GRANT, SEND, SIGNAL};
use user::{clock, delete, derive, println, receive, reply, Message, NO_SLOT};

use super::Xhci;

/// The link is looked at this often at the least.
pub(super) const LOOK_NS: u64 = 250_000_000;

pub(super) struct NetLink {
    /// The path of the adapter's port.
    path: u32,
    port: Port,
    /// Test only: the first bind is held past the caller's patience.
    #[cfg(feature = "usb-crash-test")]
    pub(super) slow: bool,
}

/// The record of the adapter on the port `path`.
fn adapter(records: &[[u64; 4]], path: u32) -> Option<Record> {
    records
        .iter()
        .map(|&w| Record::from_words(w))
        .find(|r| r.place() == path && matches!(r.verdict, verdict::ECM | verdict::NCM))
}

impl NetLink {
    pub(super) fn new(path: u32) -> Option<NetLink> {
        Some(NetLink {
            path,
            port: Port::new()?,
            #[cfg(feature = "usb-crash-test")]
            slow: false,
        })
    }

    /// Names the port to a new `xhci`, which waits for that before it looks at
    /// any, and turns it off again if it was.
    pub(super) fn new_instance(&mut self, xhci: &Xhci) -> Result<(), &'static str> {
        if xhci.call3(NAME_NET, [u64::from(self.path), 0, 0])?.label != OK {
            println!("root: usb: xhci did not take the network adapter's port; there is no adapter until it restarts");
        }
        self.turn_off(xhci)
    }

    /// Whether a session was bound in this instance of `xhci`.
    pub(super) fn drove(&self) -> bool {
        self.port.drove()
    }

    /// The controller's driver is gone. `off`: the adapter's port is to be off
    /// for its DMA faults.
    pub(super) fn reaped(&mut self, off: bool) {
        if off {
            self.port.turn_off();
        }
        self.port.new_instance();
    }

    fn turn_off(&mut self, xhci: &Xhci) -> Result<(), &'static str> {
        if self.port.take_turn_off() {
            let why = if self.port.off_for_faults() {
                "DMA faults of the controller's driver, again and again"
            } else {
                "the network adapter failed too often"
            };
            println!(
                "root: usb: port {}: turned off: {why}; take it out, wait a few seconds and put it back to try again",
                At(self.path)
            );
            xhci.call(PORT_OFF, u64::from(self.path))?;
        }
        Ok(())
    }

    /// What there is now. `listed`: the list of this `xhci` has been read.
    fn seen(&self, records: &[[u64; 4]], listed: bool, busy: bool) -> Seen {
        let adapter = adapter(records, self.path).map(|r| (r.connection, r.generation));
        Seen { adapter, listed, busy }
    }

    /// The list was read whole.
    pub(super) fn listed(&mut self, xhci: &Xhci, records: &[[u64; 4]]) -> Result<(), &'static str> {
        self.port.listed(self.seen(records, true, false), clock());
        self.turn_off(xhci)?;
        self.unbind(xhci)
    }

    /// Asks `xhci` once for the session that is over, if there is one: it says
    /// `AGAIN` while the driver still holds its memory.
    fn unbind(&mut self, xhci: &Xhci) -> Result<(), &'static str> {
        let Some(badge) = self.port.unbind() else { return Ok(()) };
        match xhci.call3(UNBIND, [badge, 0, 0])?.label {
            BIND_AGAIN => Ok(()),
            label => {
                if label != OK {
                    println!("root: usb: xhci refused the UNBIND of the network adapter");
                }
                self.port.unbound();
                Ok(())
            }
        }
    }

    /// Takes one call of the network's supervisor, if one waits, and answers
    /// it with the reply object `answer`.
    pub(super) fn look(
        &mut self,
        xhci: &Xhci,
        records: &[[u64; 4]],
        listed: bool,
        busy: bool,
        answer: u64,
    ) -> Result<(), &'static str> {
        self.unbind(xhci)?;
        let Ok(got) = receive(SUPERVISOR_NET_LINK, answer, 0, clock()) else { return Ok(()) };
        if !got.message.called() {
            return Ok(());
        }
        let [say, named, ..] = got.message.words;
        let say = Say::from_word(say).filter(|_| got.message.label == CALL);
        let Some(say) = say else {
            let _ = reply(answer, &Message::new(Answer::Later.label(), [0; 4]));
            return Ok(());
        };
        let serve = self.port.heard(say, named, clock(), self.seen(records, listed, busy));
        match serve {
            Serve::Answer(said) => {
                // A supervisor that gave up waiting asks again.
                let _ = reply(answer, &Message::new(said.label(), [0; 4]));
            }
            Serve::Bind(badge) => self.offer(xhci, records, badge, answer)?,
        }
        self.turn_off(xhci)?;
        self.unbind(xhci)
    }

    /// Binds the adapter and answers with the session.
    fn offer(&mut self, xhci: &Xhci, records: &[[u64; 4]], badge: u64, answer: u64) -> Result<(), &'static str> {
        let (how, place) = match adapter(records, self.path) {
            None => (Bind::Gone, 0),
            Some(record) => {
                let device = u64::from(record.place()) | u64::from(record.generation) << 32;
                let answered = match xhci.call3(BIND, [badge, device, u64::from(record.interface)]) {
                    Ok(answered) => answered,
                    // Answered first: the reply object is left bound otherwise,
                    // and the drivers' reports use it.
                    Err(why) => {
                        let said = self.port.bound(Bind::Later, clock());
                        let _ = reply(answer, &Message::new(said.label(), [0; 4]));
                        return Err(why);
                    }
                };
                match answered.label {
                    OK => {
                        let place = usize::try_from(answered.words[0]).ok().filter(|&n| n < SESSIONS);
                        (Bind::Ok, place.ok_or("xhci named a place there is not")?)
                    }
                    FULL | BIND_AGAIN => (Bind::Later, 0),
                    GONE => (Bind::Gone, 0),
                    _ => {
                        println!("root: usb: port {}: xhci refused the BIND of the network adapter", At(self.path));
                        (Bind::Failed, 0)
                    }
                }
            }
        };
        if how != Bind::Ok {
            let said = self.port.bound(how, clock());
            let _ = reply(answer, &Message::new(said.label(), [0; 4]));
            return Ok(());
        }
        let session = derive(xhci.service, SEND | GRANT, badge);
        let doorbell = derive(xhci.bell, SIGNAL, doorbell_bit(place));
        let (Ok(session), Ok(doorbell)) = (&session, &doorbell) else {
            for slot in [session, doorbell].into_iter().flatten() {
                let _ = delete(slot);
            }
            println!("root: usb: port {}: no capability for usbnet could be made", At(self.path));
            // This program's table being full is nothing of the adapter's.
            let said = self.port.bound(Bind::Later, clock());
            // What was bound is let go by the next call that sees it.
            self.port.abandon(badge);
            let _ = reply(answer, &Message::new(said.label(), [0; 4]));
            return Ok(());
        };
        let (session, doorbell) = (*session, *doorbell);
        #[cfg(feature = "usb-crash-test")]
        if core::mem::take(&mut self.slow) {
            println!("root: usb: holding the bind, as the boot options ask");
            let never = user::create_notification(super::BUDGET).map_err(|_| "no notification")?;
            let _ = user::wait_until(never, u64::MAX, clock().saturating_add(7_000_000_000));
            delete(never).map_err(|_| "could not delete")?;
        }
        let said = self.port.bound(Bind::Ok, clock());
        let mut slots = [NO_SLOT; 2];
        for (to, from) in slots.iter_mut().zip([session, doorbell]) {
            *to = u16::try_from(from).map_err(|_| "a slot out of range")?;
        }
        let here = Message::new(said.label(), [badge, 0, 0, 0]).with_capabilities(&slots, true);
        if reply(answer, &here).is_err() {
            // The supervisor gave up waiting: `xhci` took that long.
            for slot in [session, doorbell] {
                delete(slot).map_err(|_| "could not delete")?;
            }
            println!("root: usb: port {}: the offer of the network adapter was not received", At(self.path));
            self.port.lost();
        } else {
            println!("root: usb: port {}: the network adapter is offered", At(self.path));
            println!("root: usb: {} slots are free, {} at the least so far", user::slots::free(), user::slots::lowest());
        }
        Ok(())
    }
}
