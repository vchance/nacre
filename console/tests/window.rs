//! Windows (docs/design-ui.md 2.3 and 2.4): the messages and who may send
//! which, the ring of events with a program that writes anything in it, the
//! list and the places.


use std::cell::Cell;

use console::draw::{Canvas, Rect};
use console::protocol::{Chunk, DESK_BADGE, KEYS_BADGE, Message, WINDOW_BADGE};
use console::scene::{Title, compose, focus};
use console::stream::{Lost, Shared, TAIL};
use console::window::{
    Event, Focus, LastLine, MOST, PAGE, Places, RECORDS, Receiver, Reply, Request, Sender, Server, Windows, badge, content, focus_without,
    ORDER_BADGE, gate, number_of, outer,
};
use font::Layout;
use proptest::prelude::*;

fn all() -> Vec<Request> {
    vec![
        Request::Add { number: 7, focus: true, name: Chunk::take(b"panes") },
        Request::Remove { number: 7 },
        Request::Ring,
        Request::Size,
        Request::Picture { width: 640, height: 480 },
        Request::Show(Rect::new(1, 2, 3, 4)),
        Request::Bare,
        Request::Open { number: 7 },
        Request::Ended { number: 7 },
        Request::Where,
        Request::Copied { len: 12 },
        Request::Order { numbers: [3, 1, 2, 0, 0, 0, 0, 0] },
        Request::Space { width: 960, height: 427 },
        Request::Drawn,
        Request::Act,
    ]
}

#[test]
fn every_request_and_reply_comes_back() {
    for request in all() {
        assert_eq!(Request::decode(&request.encode()), Some(request));
    }
    for reply in [Reply::Done, Reply::Size { width: 3, height: 4, layout: 1 }, Reply::Refused, Reply::Unseen] {
        assert_eq!(Reply::decode(&reply.encode()), Some(reply));
    }
}

#[test]
fn a_request_with_the_wrong_capabilities_is_none() {
    for request in all() {
        let mut message = request.encode();
        message.caps = request.caps() ^ 1;
        assert_eq!(Request::decode(&message), None);
    }
}

#[test]
fn only_the_shell_adds_and_a_window_has_its_own_and_no_more() {
    let own = badge(7);
    let other = badge(8);
    let refused = [1, KEYS_BADGE, DESK_BADGE, WINDOW_BADGE | 1 << 32 | 7, 7];
    for server in [Server::Console, Server::Desk, Server::Term] {
        for request in all() {
            let message = request.encode();
            let may = |b| gate(server, b, &message).is_some();
            for b in refused {
                // The console's one request of the screen program.
                let console = matches!(request, Request::Order { .. }) && server == Server::Desk && b == ORDER_BADGE;
                assert_eq!(may(b), console, "{request:?} with badge {b:#x}");
            }
            let shell = match request {
                Request::Add { .. } | Request::Remove { .. } => server != Server::Term,
                Request::Where | Request::Ring | Request::Size | Request::Bare => server == Server::Console,
                Request::Space { .. } | Request::Drawn | Request::Act => server == Server::Console,
                Request::Open { .. } | Request::Ended { .. } => server == Server::Term,
                _ => false,
            };
            assert_eq!(may(0), shell, "{request:?}");
            let mine = match request {
                Request::Ring | Request::Copied { .. } => server == Server::Console,
                Request::Size | Request::Picture { .. } | Request::Show(_) | Request::Bare => server == Server::Desk,
                // Only the shell takes a window off either list.
                _ => false,
            };
            assert_eq!(may(own), mine, "{request:?}");
            assert_eq!(may(other), mine, "{request:?}");
        }
        // Not itself either, by its own number or any other.
        for number in [0, 7, 8] {
            assert_eq!(gate(server, own, &Request::Remove { number }.encode()), None);
        }
    }
    assert_eq!(number_of(own), Some(7));
    assert_eq!(number_of(0), None);
    assert_eq!(number_of(1), None);
}

/// A page as the program and the console see it.
struct Page(Vec<Cell<u32>>);

impl Page {
    fn new() -> Page {
        Page(vec![Cell::new(0); PAGE / 4])
    }
}

impl Shared for Page {
    fn load(&self, at: usize) -> Result<u32, Lost> {
        self.0.get(at / 4).map(Cell::get).ok_or(Lost)
    }
    fn store(&self, at: usize, value: u32) -> Result<(), Lost> {
        self.0.get(at / 4).map(|c| c.set(value)).ok_or(Lost)
    }
    fn fence(&self) {}
    fn read(&self, _: usize, _: &mut [u8]) -> Result<(), Lost> {
        Err(Lost)
    }
    fn write(&self, _: usize, _: &[u8]) -> Result<(), Lost> {
        Err(Lost)
    }
}

#[test]
fn events_arrive_in_order_and_a_full_ring_says_what_it_lost() {
    let page = Page::new();
    let (mut console, mut program) = (Sender::default(), Receiver::default());
    assert_eq!(program.next(&page), Ok(None));
    let events = [
        Event::key(b"\x1b[A"),
        Event::Resize { width: 10, height: 20 },
        Event::Scroll { up: true },
        Event::Seen { shown: true },
        Event::Seen { shown: false },
    ];
    for event in events {
        assert_eq!(console.send(&page, event), Ok(true));
    }
    for event in events {
        assert_eq!(program.next(&page), Ok(Some(event)));
    }
    // Filled, and then some.
    for n in 0..RECORDS + 10 {
        assert_eq!(console.send(&page, Event::key(&[n as u8])), Ok(n < RECORDS));
    }
    for n in 0..RECORDS {
        assert_eq!(program.next(&page), Ok(Some(Event::key(&[n as u8]))));
    }
    assert_eq!(program.next(&page), Ok(None));
    assert_eq!(console.send(&page, Event::key(b"z")), Ok(true));
    assert_eq!(program.next(&page), Ok(Some(Event::Lost)));
    assert_eq!(program.next(&page), Ok(Some(Event::key(b"z"))));
}

proptest! {
    /// The program writes what it likes into the page: the console's writes
    /// stay in it and nothing panics.
    #[test]
    fn a_program_cannot_send_the_console_astray(words in proptest::collection::vec((0..PAGE / 4, any::<u32>()), 0..64), sends in 0..200usize) {
        let page = Page::new();
        let (mut console, mut program) = (Sender::default(), Receiver::default());
        for (n, &(at, value)) in words.iter().cycle().take(sends).enumerate() {
            page.0[at].set(value);
            if n % 3 == 0 {
                page.0[TAIL / 4].set(value);
            }
            prop_assert!(console.send(&page, Event::key(b"a")).is_ok());
            if n % 5 == 0 {
                prop_assert!(program.next(&page).is_ok());
            }
        }
    }

    #[test]
    fn any_message_is_read_or_refused(info in any::<u64>(), words in any::<[u64; 4]>(), caps in 0u8..5, b in any::<u64>()) {
        let message = Message { info, words, caps };
        for server in [Server::Console, Server::Desk] {
            if let Some(request) = gate(server, b, &message) {
                prop_assert_eq!(request.caps(), caps);
            }
        }
        let _ = Reply::decode(&message);
    }

    #[test]
    fn the_tiles_are_inside_and_apart(width in 1usize..6000, height in 1usize..3000, count in 1usize..=MOST, scale in 1usize..=4) {
        for n in 0..count {
            let tile = outer(width, height, count, n);
            prop_assert!(tile.x + tile.width <= width && tile.y + tile.height <= height);
            let inner = content(tile, scale);
            prop_assert!(inner.width == 0 || inner.x + inner.width <= tile.x + tile.width);
            prop_assert!(inner.height == 0 || inner.y + inner.height <= tile.y + tile.height);
            for m in 0..n {
                prop_assert_eq!(tile.intersection(outer(width, height, count, m)), None);
            }
            for side in focus(tile, scale) {
                if let Some(over) = side.intersection(inner) {
                    prop_assert!(false, "the focus frame is over the content: {:?}", over);
                }
            }
        }
    }

    /// Drawing only a clip leaves everything else as it was.
    #[test]
    fn a_clip_is_kept(x in 0usize..400, y in 0usize..300, w in 0usize..400, h in 0usize..300, count in 1usize..=MOST) {
        let (width, height) = (320, 240);
        let mut pixels = vec![0x1234_5678u32; width * height];
        let mut canvas = Canvas::new(&mut pixels, width, height, Layout::Bgr).unwrap();
        let names: Vec<Title<'_>> = (0..count).map(|n| Title { number: n as u32, name: b"a name" }).collect();
        let clip = Rect::new(x, y, w, h);
        compose(&mut canvas, &names, clip, &mut |_, _, _, into| {
            into.fill(1);
            into.len()
        });
        let clip = clip.clip(width, height);
        for (n, &pixel) in pixels.iter().enumerate() {
            let (px, py) = (n % width, n / width);
            let inside = px >= clip.x && px < clip.x + clip.width && py >= clip.y && py < clip.y + clip.height;
            prop_assert_eq!(pixel != 0x1234_5678, inside);
        }
    }
}

#[test]
fn the_keys_of_a_window_that_went_are_nobodys_until_the_person_chooses() {
    let mut list = Windows::<()>::new();
    for n in [1, 2, 3] {
        list.add(n, Chunk::take(b"x"), ());
    }
    list.remove(2);
    assert_eq!(focus_without(Focus::Window(2), 2), Focus::Nobody, "no neighbour and no shell takes them");
    assert_eq!(focus_without(Focus::Window(1), 2), Focus::Window(1));
    assert_eq!(focus_without(Focus::Shell, 2), Focus::Shell);
    // 1, 3, the shell's pane, and round.
    let order = [Focus::Window(1), Focus::Window(3), Focus::Shell];
    for (n, &focus) in order.iter().enumerate() {
        assert_eq!(list.cycled(focus, false), order[(n + 1) % 3]);
        assert_eq!(list.cycled(focus, true), order[(n + 2) % 3]);
    }
    assert_eq!(list.cycled(Focus::Nobody, false), Focus::Window(1));
    assert_eq!(list.cycled(Focus::Nobody, true), Focus::Shell);
    assert_eq!(Windows::<()>::new().cycled(Focus::Shell, false), Focus::Nobody);
}

/// However many programs are started, a window that is still there keeps its
/// place: what ends another never names it.
#[test]
fn a_place_is_one_windows_until_it_is_off_the_screen() {
    let places = Places::new();
    let stays = places.take(1).unwrap();
    for number in 2..500 {
        let place = places.take(number).unwrap();
        assert_ne!(place, stays);
        assert_eq!(places.number(place), Some(number));
        places.free(place);
    }
    assert_eq!(places.number(stays), Some(1));
    for number in 500..507 {
        assert!(places.take(number).is_some());
    }
    assert_eq!(places.take(600), None, "all taken");
}

#[test]
fn a_window_takes_the_keys_only_if_it_was_just_asked_for_in_the_pane() {
    let pane_line = || {
        let mut line = LastLine::new();
        line.typed(b'x', true, true);
        line.typed(b'\r', true, true);
        line
    };
    assert!(pane_line().from_pane() && pane_line().asks());
    // A chord, or a key for a window, and the person has chosen since.
    let mut line = pane_line();
    line.acted();
    assert!(line.from_pane() && !line.asks());
    // A line from the serial port ends with either byte, and is not the pane's.
    for end in [b'\r', b'\n'] {
        let mut line = pane_line();
        line.typed(b'y', false, false);
        assert!(line.asks(), "typing there is not the person at the keyboard");
        line.typed(end, false, false);
        assert!(!line.from_pane() && !line.asks());
    }
}

#[test]
fn the_list_keeps_its_order() {
    let mut list = Windows::<u8>::new();
    for n in 1..=MOST as u32 {
        assert!(list.add(n, Chunk::take(b"x"), n as u8));
    }
    assert!(!list.add(99, Chunk::take(b"x"), 0), "full");
    assert_eq!(list.remove(3).map(|w| w.own), Some(3));
    assert_eq!(list.remove(3).map(|w| w.own), None);
    assert!(!list.add(4, Chunk::take(b"x"), 0), "there already");
    assert!(list.add(99, Chunk::take(b"x"), 99));
    let order: Vec<u32> = list.iter().map(|w| w.number).collect();
    assert_eq!(order, [1, 2, 4, 5, 6, 7, 8, 99]);
    assert_eq!(list.index_of(99), Some(7));
}

#[test]
fn two_windows_change_places_only_once_the_new_order_is_taken() {
    let mut list = Windows::<()>::new();
    for number in [3, 4, 5] {
        assert!(list.add(number, Chunk::take(b"x"), ()));
    }
    let order = |list: &Windows<()>| list.iter().map(|w| w.number).collect::<Vec<u32>>();
    let mut asked = Some((3, 5));
    // The screen program is not waiting, however often it is tried: this list stays as its picture is.
    for _ in 0..3 {
        assert!(!list.swap_when_taken(&mut asked, |sent| {
            assert_eq!(sent, [5, 4, 3, 0, 0, 0, 0, 0]);
            false
        }));
        assert_eq!(order(&list), [3, 4, 5]);
        assert_eq!(asked, Some((3, 5)));
    }
    assert!(list.swap_when_taken(&mut asked, |_| true));
    assert_eq!((order(&list), asked), (vec![5, 4, 3], None));
    // One of the two goes before it is taken: nothing is sent, and nothing is left to do.
    asked = Some((5, 4));
    list.remove(4);
    assert!(!list.swap_when_taken(&mut asked, |_| panic!("sent")));
    assert_eq!((order(&list), asked), (vec![5, 3], None));
}
