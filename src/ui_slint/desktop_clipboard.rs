//! The desktop's real clipboard, between two programs: a magnet link copied in
//! one turns up in the other's Add magnet box.
//!
//! Every other test gets an in-memory clipboard (`super::CLIPBOARD`), because
//! the developer's must be neither read nor overwritten. These two are the
//! exception, and only for a display of their own: `tools/desktop-clipboard-test.sh`
//! runs them inside a nested, off-screen KWin - once on Wayland, once on X11
//! through its Xwayland - and in VMs: GNOME's, which differs from KWin (see
//! `listen_to_clipboard`), and Windows'. Never against
//! the session you are working in.
//!
//! Two processes, because that is the case that matters: on Wayland a program
//! only learns what is on the clipboard when its window gets focus, and on X11
//! the program that copied serves the copy itself for as long as it holds it -
//! neither of which a program talking to itself would notice.

use std::io::BufRead;
use std::process::{Command, Stdio};
use std::time::Duration;

use slint::ComponentHandle;

use super::AddMagnetDialog;

const MAGNET: &str = "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=clipboard%20test";

/// Run the event loop for `ms`, then return.
fn run_for(ms: u64) {
    slint::Timer::single_shot(Duration::from_millis(ms), || {
        let _ = slint::quit_event_loop();
    });
    slint::run_event_loop().expect("no event loop on this display");
}

/// The other program: shows a window, copies `NT_CLIPBOARD_COPY` once it is
/// up, says so on stdout, and stays up `NT_CLIPBOARD_HOLD_MS` - as a browser
/// stays open after "Copy link".
#[test]
#[ignore = "needs a display of its own; run by tools/desktop-clipboard-test.sh"]
fn copy_on_the_desktop_clipboard() {
    let Ok(text) = std::env::var("NT_CLIPBOARD_COPY") else {
        return;
    };
    let hold = std::env::var("NT_CLIPBOARD_HOLD_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(5000);
    super::REAL_CLIPBOARD.set(true);
    super::select_default_renderer(None);
    let window = AddMagnetDialog::new().unwrap();
    window.show().unwrap();
    // Copied twice, the second time well after the window is up: Wayland
    // takes a copy only from a window that has keyboard focus, which arrives
    // a moment after it is shown, and a copy made before that is dropped
    // without a word. (A browser's "Copy link" is made from a focused window.)
    for at in [700, 1500] {
        let (weak, text) = (window.as_weak(), text.clone());
        slint::Timer::single_shot(Duration::from_millis(at), move || {
            let window = weak.upgrade().unwrap();
            super::with_clipboard(window.window(), |clip| clip.set_contents(text)).expect("could not copy");
            if at == 1500 {
                println!("NT-COPIED");
            }
        });
    }
    run_for(hold);
}

/// A magnet link another program copied fills the Add magnet box, through
/// the same function the menu's Add magnet uses.
#[test]
#[ignore = "needs a display of its own; run by tools/desktop-clipboard-test.sh"]
fn a_magnet_copied_in_another_program_fills_add_magnet() {
    if std::env::var_os("NT_CLIPBOARD_DESKTOP").is_none() {
        eprintln!("skipped: run by tools/desktop-clipboard-test.sh, on a display of its own");
        return;
    }
    super::REAL_CLIPBOARD.set(true);
    // As the program draws, not as Slint would by default: that is a GPU
    // surface, and a Windows VM whose Direct3D 12 is vkd3d-proton crashes
    // creating one (0xC0000005) before anything is copied.
    super::select_default_renderer(None);

    let mut copier = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "ui_slint::desktop_clipboard::copy_on_the_desktop_clipboard", "--nocapture"])
        .env("NT_CLIPBOARD_COPY", format!("{MAGNET}\n"))
        .env("NT_CLIPBOARD_HOLD_MS", "8000")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let copied = std::io::BufReader::new(copier.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .any(|line| line.contains("NT-COPIED"));
    assert!(copied, "the other program never copied");

    // Opened from inside the running program, as the menu opens it, and with
    // no other window of ours up first - the case of a program in the tray,
    // where the clipboard has not been listened to before. The other
    // program's window has focus until ours takes it, which on Wayland is
    // when the copy reaches us - the reason Add magnet reads more than once.
    let dialog = AddMagnetDialog::new().unwrap();
    let weak = dialog.as_weak();
    slint::Timer::single_shot(Duration::from_millis(200), move || {
        let dialog = weak.upgrade().unwrap();
        dialog.show().unwrap();
        super::prefill_magnets_soon(&dialog);
    });
    run_for(2200);
    let links = dialog.get_links().to_string();
    let _ = copier.kill();
    let _ = copier.wait();
    assert_eq!(links, MAGNET, "the box did not get the copied link");
}
