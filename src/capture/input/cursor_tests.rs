use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use super::*;

const SEAT: &str = "wl_seat";
/// Round trips until `run` is ready.
const START: usize = 4;

fn event(stream: &mut UnixStream, object: u32, opcode: u32, body: &[u8]) {
    let size = body.len() as u32 + 8;
    let head = [object, size << 16 | opcode].map(u32::to_ne_bytes).concat();
    let _ = stream.write_all(&[&head, body].concat());
}

fn text(value: &str) -> Vec<u8> {
    let mut bytes = (value.len() as u32 + 1).to_ne_bytes().to_vec();
    bytes.extend(value.as_bytes());
    bytes.resize(4 + (value.len() + 1).next_multiple_of(4), 0);
    bytes
}

fn global(stream: &mut UnixStream, registry: u32, name: u32) {
    let body = [
        name.to_ne_bytes().to_vec(),
        text(SEAT),
        7_u32.to_ne_bytes().to_vec(),
    ];
    event(stream, registry, 0, &body.concat());
}

/// A compositor with nothing but seats, `late` of which come after the start.
/// It goes away once everything is said.
fn compositor(mut stream: UnixStream, seats: u32, late: u32) {
    let (mut registry, mut syncs) = (0, 0);
    while syncs < START {
        let mut head = [0; 8];
        if stream.read_exact(&mut head).is_err() {
            return;
        }
        let word = |bytes: &[u8]| u32::from_ne_bytes(bytes.try_into().unwrap());
        let (object, size) = (word(&head[..4]), word(&head[4..]) >> 16);
        let opcode = word(&head[4..]) & 0xffff;
        let mut body = vec![0; size as usize - 8];
        stream.read_exact(&mut body).unwrap();
        let last = |body: &[u8]| word(&body[body.len() - 4..]);
        match (object, opcode) {
            (1, 0) => {
                event(&mut stream, last(&body), 0, &[0; 4]);
                syncs += 1;
            }
            (1, 1) => {
                registry = last(&body);
                (0..seats).for_each(|name| global(&mut stream, registry, name));
            }
            (object, 0) if object == registry => {
                event(&mut stream, last(&body), 0, &3_u32.to_ne_bytes());
                event(&mut stream, last(&body), 1, &text("seat7"));
            }
            _ => {}
        }
    }
    (0..late).for_each(|name| global(&mut stream, registry, seats + name));
    // Time to read that, before the end of the connection overtakes it.
    thread::sleep(Duration::from_millis(100));
}

/// What was said of the keymap, and what there was at the start.
fn followed(seats: u32, late: u32) -> (Vec<String>, Opened) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let limit = Some(Duration::from_secs(5));
    ours.set_read_timeout(limit).unwrap();
    theirs.set_read_timeout(limit).unwrap();
    let server = thread::spawn(move || compositor(theirs, seats, late));
    let connection = Connection::from_socket(ours).unwrap();
    let (ready, is_ready) = mpsc::channel();
    let (tell, told) = mpsc::channel();
    let on_news: OnNews = Box::new(move |news| {
        if let News::Keymap(keymap) = news {
            tell.send(keymap.unwrap_err()).unwrap();
        }
    });
    run(&connection, "DP-1".into(), &Signal::new(), &ready, on_news);
    server.join().unwrap();
    (told.iter().collect(), is_ready.recv().unwrap())
}

#[test]
fn a_second_seat_leaves_the_keymap_unknown_whenever_it_comes() {
    for (seats, late, several) in [(1, 0, false), (2, 0, true), (1, 1, true)] {
        let (told, opened) = followed(seats, late);
        let said = told.iter().any(|reason| reason.contains("more than one"));
        assert_eq!(said, several, "{seats} {late}: {told:?}");
        assert!(told.last().unwrap().contains("ended"), "{told:?}");
        assert_eq!(opened.seat.as_deref(), Some("seat7"));
        assert!(opened.problem.is_some());
    }
}

#[test]
fn a_keymap_is_read_up_to_its_zero_and_only_if_it_can_be_one() {
    let file = tempfile::tempfile().unwrap();
    file.write_all_at(b"xkb_keymap {}\0", 0).unwrap();
    assert_eq!(read_keymap(&file, 14).unwrap(), "xkb_keymap {}");
    assert!(read_keymap(&file, 15).is_err());
    assert!(read_keymap(&file, KEYMAP_LIMIT + 1).is_err());
    file.write_all_at(&[0xff], 0).unwrap();
    assert!(read_keymap(&file, 14).is_err());
}
