//! Virtual pointer for headless tests. Reads commands from stdin:
//! `move X Y`, `press [BUTTON]`, `release [BUTTON]`, `sleep MS`. Coordinates are output pixels (WIDTH HEIGHT args).
//! Buttons are numbered as in GDK: 1 left (the default), 2 middle, 3 right, 8 back, 9 forward.
use std::{
    io::BufRead,
    thread::sleep,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_pointer::ButtonState, wl_registry, wl_seat},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as Manager,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1 as Pointer,
};

struct S;
macro_rules! ignore { ($($t:ty, $d:ty);*) => { $(impl Dispatch<$t, $d> for S {
    fn event(_: &mut S, _: &$t, _: <$t as wayland_client::Proxy>::Event, _: &$d, _: &Connection, _: &QueueHandle<S>) {}
})* } }
ignore!(wl_registry::WlRegistry, GlobalListContents; wl_seat::WlSeat, (); Manager, (); Pointer, ());

/// The evdev code of a GDK button number.
fn code(button: &[&str]) -> u32 {
    match button {
        [] | ["1"] => 0x110,
        ["2"] => 0x112,
        ["3"] => 0x111,
        ["8"] => 0x113,
        ["9"] => 0x114,
        _ => panic!("unknown button {button:?}"),
    }
}

fn main() {
    let dims: Vec<u32> = std::env::args().skip(1).map(|a| a.parse().unwrap()).collect();
    let conn = Connection::connect_to_env().unwrap();
    let (globals, mut queue) = registry_queue_init::<S>(&conn).unwrap();
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).unwrap();
    let manager: Manager = globals.bind(&qh, 1..=1, ()).unwrap();
    let pointer = manager.create_virtual_pointer(Some(&seat), &qh, ());
    queue.roundtrip(&mut S).unwrap();
    let start = Instant::now();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let words: Vec<&str> = line.split_whitespace().collect();
        let now = start.elapsed().as_millis() as u32;
        match words.as_slice() {
            ["move", x, y] => pointer.motion_absolute(now, x.parse().unwrap(), y.parse().unwrap(), dims[0], dims[1]),
            ["press", b @ ..] => pointer.button(now, code(b), ButtonState::Pressed),
            ["release", b @ ..] => pointer.button(now, code(b), ButtonState::Released),
            ["sleep", ms] => {
                sleep(Duration::from_millis(ms.parse().unwrap()));
                continue;
            }
            _ => continue,
        }
        pointer.frame();
        queue.roundtrip(&mut S).unwrap();
        println!("{line}");
    }
}
