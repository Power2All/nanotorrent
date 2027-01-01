// Port of src/picotorrent/ipc/{server,applicationoptionsconnection}.{hpp,cpp}
//
// The original used a hidden window + WM_COPYDATA to pass command line
// options (torrent files / magnet links) from a second instance to the
// running one. This port uses a loopback TCP socket which achieves the
// same single-instance behaviour in a portable way.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};

use crate::core::environment::Environment;

/// The sending end of this instance's own queue, for arguments that arrive
/// in-process rather than over the socket - on macOS, files opened from the
/// Finder come as an Apple event, not as argv. See `hand_over`.
static LOCAL: std::sync::OnceLock<Sender<Vec<String>>> = std::sync::OnceLock::new();

/// Queue `args` as if a second instance had forwarded them, so they reach the
/// window the same way: raise it, then open the Add dialog.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn hand_over(args: Vec<String>) {
    match LOCAL.get() {
        Some(tx) => {
            let _ = tx.send(args);
        }
        None => tracing::warn!("no instance queue yet; dropped {args:?}"),
    }
}

/// The single-instance port of the ordinary, per-user profile before 0.5.2,
/// and its fallback still where the profile cannot hold [`LOCK_FILE`]. Every
/// account on the machine shares it, so whoever bound it first - another
/// user's copy, or anything else - was handed the next launch's arguments and
/// its token. The lock replaced it; see [`older_copy_on`].
const DEFAULT_PORT: u16 = 37549;

/// Where a portable profile's port is picked from - just above the default.
/// Only for a portable folder that cannot hold [`LOCK_FILE`].
const PORTABLE_PORTS: std::ops::Range<u16> = 37550..38550;

/// One per PROFILE, not one per machine. With a single fixed port, starting a
/// portable copy while the installed one was open handed its arguments to the
/// installed one and quit, so the portable window never appeared - and a
/// magnet clicked in the portable copy's name landed in the other profile.
///
/// Every profile - portable or the ordinary one - is therefore claimed by an
/// OS lock on this file in its own folder, and the port its copy listens on -
/// any free one - is written beside it, in [`PORT_FILE`]. It used to be a port hashed from the folder,
/// and any other program listening there (one was found doing just that) made
/// the copy think it was already running: it refused to import settings, and
/// it handed its arguments to that program and quit without a window. A lock
/// cannot collide with anything, and the OS lets go of it when the process
/// dies, crash or not.
const LOCK_FILE: &str = "instance.lock";
const PORT_FILE: &str = "instance.port";

/// The profile's hand-off secret, owner-only. Loopback is reachable by every
/// account on the machine, and a headless copy adds what it is handed at
/// once: without this, another user could start downloads in yours. A
/// hand-off is taken only with the token, which only this account can read.
const TOKEN_FILE: &str = "instance.token";

/// The profile's token, made on first use and kept - so a copy that crashed
/// leaves nothing stale, and a first and second copy starting together read
/// the same one. `None` where the profile folder cannot hold it (read-only):
/// then no hand-off is taken, and a second copy opens a window of its own.
fn token(dir: &std::path::Path) -> Option<String> {
    let path = dir.join(TOKEN_FILE);
    let valid = |t: &str| t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit());
    let fresh = crate::webui::streamtoken::new_token;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && valid(text.trim())
        {
            return Some(text.trim().to_owned());
        }
        // Created new, so of two copies starting at once one writes it and
        // the other reads it; the reader may catch it empty, hence the loop.
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        match open.open(&path) {
            Ok(mut file) => {
                let t = fresh();
                return file.write_all(t.as_bytes()).ok().map(|()| t);
            }
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => {
                tracing::warn!("cannot create {} ({err}); a second copy cannot hand over", path.display());
                return None;
            }
            Err(_) if std::time::Instant::now() >= until => {
                // There, but not a token after a second: a crash mid-write.
                let t = fresh();
                return crate::core::utils::write_private(&path, t.as_bytes()).ok().map(|()| t);
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
}

/// What a second copy sends: its arguments, the token proving it runs as the
/// same user, and the desktop's activation token, if it was given one.
#[derive(serde::Serialize, serde::Deserialize)]
struct HandOff {
    token: String,
    args: Vec<String>,
    /// Absent from an older copy's hand-off.
    #[serde(default)]
    activation: Option<String>,
}

fn hand_off_payload(args: &[String], dir: &std::path::Path) -> Vec<u8> {
    let token = token(dir).unwrap_or_default();
    let hand_off = HandOff { token, args: forwardable(args), activation: launch_activation() };
    serde_json::to_vec(&hand_off).unwrap_or_default()
}

/// The token the desktop gave this launch for bringing a window to the front:
/// Wayland's xdg-activation, or X11's startup notification. Without it KDE
/// and GNOME on Wayland keep a new window behind the one in front - and the
/// window to bring forward is the first copy's Add dialog, so it is passed on.
fn launch_activation() -> Option<String> {
    ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .iter()
        .find_map(|v| std::env::var(v).ok())
        .filter(|t| !t.is_empty() && t.len() < 512)
}

/// The activation token of the latest launch - this one's own at first, then
/// a second copy's - until a window is made with it. One slot: of two
/// launches close together, the later one's token is the one still valid.
static ACTIVATION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn keep_activation(token: Option<String>) {
    if let (Some(token), Ok(mut slot)) = (token, ACTIVATION.lock()) {
        *slot = Some(token);
    }
}

/// Take the token kept for the next window brought to the front.
pub fn take_activation() -> Option<String> {
    ACTIVATION.lock().ok()?.take()
}

/// The profile's lock file, open and NOT yet locked, and its folder. `None`
/// for a folder that cannot hold one (read-only): that goes by [`address`].
fn lock_file(env: &Environment) -> Option<(std::fs::File, std::path::PathBuf)> {
    let dir = env.get_application_data_path();
    let path = dir.join(LOCK_FILE);
    match std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path) {
        Ok(file) => Some((file, dir)),
        Err(err) => {
            tracing::warn!("cannot open {} ({err}); falling back to a port", path.display());
            None
        }
    }
}

/// Is the lock held by another copy? `None`: this file system does not lock.
fn locked_by_another(file: &std::fs::File) -> Option<bool> {
    match file.try_lock() {
        Ok(()) => Some(false),
        Err(std::fs::TryLockError::WouldBlock) => Some(true),
        Err(std::fs::TryLockError::Error(err)) => {
            tracing::warn!("cannot lock the profile ({err}); falling back to a port");
            None
        }
    }
}

/// Wait, up to `within`, for the copy holding this profile to let go of it -
/// for a copy started by a restart, which would otherwise hand its arguments
/// to the one still shutting down and exit.
pub fn wait_until_free(env: &Environment, within: std::time::Duration) {
    let Some((file, _)) = lock_file(env) else {
        return wait_for_port(address(env), within);
    };
    let until = std::time::Instant::now() + within;
    while std::time::Instant::now() < until {
        match locked_by_another(&file) {
            Some(true) => std::thread::sleep(std::time::Duration::from_millis(200)),
            Some(false) => return,
            None => return wait_for_port(address(env), until - std::time::Instant::now()),
        }
    }
    tracing::warn!("the previous instance still holds this profile; starting anyway");
}

fn wait_for_port(addr: SocketAddr, within: std::time::Duration) {
    let until = std::time::Instant::now() + within;
    while std::time::Instant::now() < until {
        match TcpListener::bind(addr) {
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            _ => return,
        }
    }
    tracing::warn!("the previous instance still holds {addr}; starting anyway");
}

/// The single-instance address used when no lock can be: the ordinary
/// profile's fixed port, or a portable folder's hashed one.
pub fn address(env: &Environment) -> SocketAddr {
    let port = if env.is_portable() {
        portable_port(&env.get_application_data_path())
    } else {
        DEFAULT_PORT
    };
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// FNV-1a of the folder, folded into [`PORTABLE_PORTS`]. Case-folded on
/// Windows, where `D:\NanoTorrent` and `d:\nanotorrent` are the same folder
/// and must not come out as two instances.
fn portable_port(dir: &std::path::Path) -> u16 {
    let text = dir.to_string_lossy();
    let text = if cfg!(windows) { text.to_lowercase() } else { text.into_owned() };
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let span = u32::from(PORTABLE_PORTS.end - PORTABLE_PORTS.start);
    PORTABLE_PORTS.start + (hash % span) as u16
}

pub enum Instance {
    /// This is the first (main) instance. The receiver yields the argument
    /// lists sent by subsequently launched instances.
    Primary(Server),
    /// Another instance is already running and the arguments were forwarded
    /// to it - the caller should exit.
    Secondary,
}

/// The argument lists sent by later instances. Polled with `try_recv`.
pub type Server = Receiver<Vec<String>>;

/// Is a NanoTorrent already running?
///
/// Tested by taking the profile's lock (or, without one, its port) for an
/// instant and giving it straight back, so unlike [`init`] it forwards nothing
/// and claims nothing.
///
/// A hint rather than a lock: the answer can go stale the moment it is
/// returned. That is enough to refuse "do not do this while the application is
/// open" and not enough to build anything else on.
pub fn another_instance_running(env: &Environment) -> bool {
    if let Some((file, _)) = lock_file(env)
        && let Some(locked) = locked_by_another(&file)
    {
        // Taken just now if it was free; let go again with the file. An older
        // copy holds the port instead of the lock.
        return locked || legacy_port(env).is_some_and(|addr| TcpListener::bind(addr).is_err());
    }
    TcpListener::bind(address(env)).is_err()
}

/// Where a copy from before 0.5.2 sits on the ordinary profile: it claimed
/// the profile by this port, not by the lock. Portable copies always locked.
fn legacy_port(env: &Environment) -> Option<SocketAddr> {
    (!env.is_portable()).then(|| SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)))
}

/// Refuse to start beside an older copy of the same profile - two copies on
/// one database - without handing it anything: whatever holds the port may
/// not be NanoTorrent at all, and the hand-off carries the profile's token.
/// Said, rather than exiting quietly, so a stranger on the port is visible.
// ponytail: drop once nobody upgrades from 0.5.1 or older with it running.
fn older_copy_on(addr: Option<SocketAddr>) -> anyhow::Result<()> {
    if let Some(addr) = addr
        && let Err(err) = TcpListener::bind(addr)
        && err.kind() == std::io::ErrorKind::AddrInUse
    {
        anyhow::bail!(
            "An older NanoTorrent, or another program, is using {addr}.

Close the older NanoTorrent and start this one again. If none is open, another program holds that port."
        );
    }
    Ok(())
}

/// Claim the single-instance role, or hand `args` to whoever already has it.
///
/// Whoever takes the profile's lock - or where there can be none, binds its
/// port - is primary, and the rest connect, write their argv as JSON and
/// exit. Neither can be left stale: the OS releases both when the process
/// dies, which a pid file would not.
///
/// Loopback only, so nothing off this machine can reach it.
///
/// Returns `Err` when the port is taken by something that will not accept the
/// hand-off. That case used to exit silently with a success code - no window,
/// no message, nothing in a log, because this runs before logging exists. The
/// caller turns an `Err` into a console line and a message box.
pub fn init(args: &[String], env: &Environment) -> anyhow::Result<Instance> {
    keep_activation(launch_activation());
    if let Some((file, dir)) = lock_file(env) {
        match locked_by_another(&file) {
            Some(false) => {
                older_copy_on(legacy_port(env))?;
                return Ok(primary_by_lock(file, &dir));
            }
            Some(true) => return hand_off_by_lock(args, &dir),
            None => {}
        }
    }
    init_on_port(args, address(env), &env.get_application_data_path())
}

/// This copy holds the profile's lock: keep it until the process ends, and
/// listen on whatever port is free, written down for the next copy to find.
fn primary_by_lock(lock: std::fs::File, dir: &std::path::Path) -> Instance {
    // Held for the life of the process - the OS lets go when it ends.
    std::mem::forget(lock);
    let port_file = dir.join(PORT_FILE);
    // A crashed copy's port first, so nobody reads it while this one binds.
    let _ = std::fs::remove_file(&port_file);
    let (tx, rx) = channel();
    let _ = LOCAL.set(tx.clone());
    // Before the port is written: a second copy waits for that, then reads this.
    let token = token(dir);
    match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => {
            let port = listener.local_addr().map(|a| a.port()).unwrap_or_default();
            // Whole or not at all: written aside, then renamed into place.
            let part = dir.join(format!("{PORT_FILE}.part"));
            if let Err(err) = std::fs::write(&part, port.to_string()).and_then(|()| std::fs::rename(&part, &port_file)) {
                tracing::warn!("cannot write {} ({err}); a second copy cannot hand over", port_file.display());
            }
            spawn_accept_loop(listener, tx, token);
        }
        Err(err) => tracing::warn!("cannot listen on loopback ({err}); a second copy cannot hand over"),
    }
    Instance::Primary(rx)
}

/// Another copy holds the profile: give it `args`. It is certainly
/// NanoTorrent, so a port not written yet - it is still starting - is waited
/// for rather than taken as an answer.
fn hand_off_by_lock(args: &[String], dir: &std::path::Path) -> anyhow::Result<Instance> {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let port = std::fs::read_to_string(dir.join(PORT_FILE)).ok().and_then(|t| t.trim().parse::<u16>().ok());
        if let Some(port) = port
            && let Ok(mut stream) = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
        {
            stream.write_all(&hand_off_payload(args, dir))?;
            let _ = stream.shutdown(std::net::Shutdown::Write);
            return Ok(Instance::Secondary);
        }
        if std::time::Instant::now() >= until {
            anyhow::bail!(
                "NanoTorrent is already running with this profile ({}), but did not answer.",
                dir.display()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn spawn_accept_loop(listener: TcpListener, tx: Sender<Vec<String>>, token: Option<String>) {
    std::thread::Builder::new()
        .name(String::from("pt-ipc"))
        .spawn(move || accept_loop(listener, tx, token))
        .expect("failed to spawn IPC thread");
}

/// The single-instance check on a fixed port: binding it IS the lock.
fn init_on_port(args: &[String], addr: SocketAddr, dir: &std::path::Path) -> anyhow::Result<Instance> {
    match TcpListener::bind(addr) {
        Ok(listener) => {
            let (tx, rx) = channel();
            let _ = LOCAL.set(tx.clone());
            spawn_accept_loop(listener, tx, token(dir));
            Ok(Instance::Primary(rx))
        }
        // Nothing holds the port - the port itself is unusable. A sandbox
        // with no usable loopback looks exactly like this, and so does a
        // machine where a policy blocks the bind.
        //
        // Carrying on is the only sensible answer. Single-instance detection
        // is a convenience; refusing to start over it means the application
        // does not run at all, which is the very thing the error below was
        // written to avoid. The hand-off is lost, so a second copy opens its
        // own window instead of passing its arguments over.
        Err(bind_err) if bind_err.kind() != std::io::ErrorKind::AddrInUse => {
            tracing::warn!(
                "cannot use {addr} for single-instance detection ({bind_err}); carrying on as the only instance"
            );
            // Nothing can reach this receiver over the socket, but the
            // in-process hand-off (`hand_over`) still can.
            let (tx, rx) = channel();
            let _ = LOCAL.set(tx);
            Ok(Instance::Primary(rx))
        }
        Err(bind_err) => {
            // The port IS held. Normally that is another NanoTorrent and the
            // hand-off is the whole point - but if it will not take our
            // arguments it is not one, and exiting quietly would leave the
            // user with an application that simply does not start.
            let mut stream = TcpStream::connect(addr).map_err(|connect_err| {
                anyhow::anyhow!(
                    "Another program is using {addr}, which NanoTorrent uses to spot a second copy of itself.

could not listen: {bind_err}
could not connect: {connect_err}"
                )
            })?;

            stream.write_all(&hand_off_payload(args, dir)).map_err(|err| {
                anyhow::anyhow!(
                    "Another program is using {addr} and refused NanoTorrent's hand-off.

NanoTorrent uses that port to spot a second copy of itself.

{err}"
                )
            })?;
            let _ = stream.shutdown(std::net::Shutdown::Write);

            Ok(Instance::Secondary)
        }
    }
}

/// `args` as the running instance needs them: every file name made absolute.
///
/// The running instance has a working directory of its own, so a relative
/// name - `nanotorrent file.torrent` from a terminal - was looked up there,
/// and the file was not found, or worse, a different one was. Magnet links
/// and flags pass through as they are. `std::path::absolute` touches no disk,
/// so a name that does not exist still arrives, and still fails, by name.
fn forwardable(args: &[String]) -> Vec<String> {
    args.iter()
        .map(|arg| {
            if arg.starts_with("magnet:") || arg.starts_with('-') {
                return arg.clone();
            }
            std::path::absolute(arg)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|_| arg.clone())
        })
        .collect()
}

/// Read forwarded argv from secondary instances until the process ends.
///
/// Runs on its own thread and never fails a connection loudly: a malformed
/// payload is dropped rather than being allowed to take the listener down and
/// silently end single-instance handling for the rest of the session. So is
/// one without the profile's token - see [`TOKEN_FILE`].
fn accept_loop(listener: TcpListener, tx: Sender<Vec<String>>, token: Option<String>) {
    let Some(token) = token else {
        return;
    };
    for stream in listener.incoming().flatten() {
        // A hand-off is a few paths written at once. Bounded in time and size,
        // so one connection that never closes cannot stall every later one.
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        let mut buf = Vec::new();
        if stream.take(1 << 20).read_to_end(&mut buf).is_ok()
            && let Ok(hand_off) = serde_json::from_slice::<HandOff>(&buf)
        {
            if same_secret(&hand_off.token, &token) {
                keep_activation(hand_off.activation.filter(|t| !t.is_empty() && t.len() < 512));
                let _ = tx.send(hand_off.args);
            } else {
                tracing::warn!("a hand-off without this profile's token was refused");
            }
        }
    }
}

/// Compared without stopping at the first difference, so how long a refusal
/// takes says nothing about how much of a guess was right.
fn same_secret(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A restarted copy waits for the old one to let go of the port, and no
    /// longer than that.
    #[test]
    fn a_restart_waits_for_the_port_and_no_longer() {
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap();
        let start = std::time::Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            drop(held);
        });
        wait_for_port(addr, std::time::Duration::from_secs(10));
        let took = start.elapsed();
        assert!(took >= std::time::Duration::from_millis(500), "returned while still held: {took:?}");
        assert!(took < std::time::Duration::from_secs(5), "kept waiting once free: {took:?}");
    }

    /// A portable profile's port has to be the SAME every time for the same
    /// folder - a second launch of that copy must find the first - different
    /// for different folders, never the ordinary profile's, and inside the
    /// range it is documented to come from.
    #[test]
    fn a_portable_port_is_stable_distinct_and_in_range() {
        let a = portable_port(std::path::Path::new("/media/usb/NanoTorrent"));
        assert_eq!(a, portable_port(std::path::Path::new("/media/usb/NanoTorrent")));
        assert!(PORTABLE_PORTS.contains(&a), "{a} is outside {PORTABLE_PORTS:?}");
        assert_ne!(a, DEFAULT_PORT);

        let others: std::collections::HashSet<u16> = ["/a", "/b", "/media/other", "/opt/nt"]
            .iter()
            .map(|p| portable_port(std::path::Path::new(p)))
            .collect();
        assert!(others.len() > 1, "every folder hashed to one port");
    }

    /// Windows paths are case-insensitive; one folder spelled two ways is
    /// still one instance.
    #[test]
    #[cfg(windows)]
    fn a_portable_port_ignores_case_on_windows() {
        assert_eq!(
            portable_port(std::path::Path::new(r"D:\NanoTorrent")),
            portable_port(std::path::Path::new(r"d:\nanotorrent"))
        );
    }

    /// The whole single-instance round trip, over a real loopback socket: the
    /// first launch on a profile becomes primary and holds its port; a second
    /// launch on the same profile hands its arguments over - names made
    /// absolute - and is told to exit; a garbled hand-off is dropped without
    /// taking the listener down; and an in-process hand-over (the macOS
    /// Finder route) arrives on the same queue.
    ///
    /// The profile is a scratch folder, so the port is a portable one hashed
    /// from it - never 37549, which a running NanoTorrent holds.
    #[test]
    fn a_second_launch_hands_its_arguments_to_the_first() {
        let dir = crate::bittorrent::scratch_dir("ipc-handoff");
        let env = Environment::at(dir.clone());
        assert_ne!(address(&env).port(), DEFAULT_PORT);
        // Another program on the port a portable copy used to hash to: not
        // NanoTorrent, and no longer mistaken for it.
        let stranger = TcpListener::bind(address(&env)).ok();
        assert!(stranger.is_some(), "{} is taken by something already", address(&env));
        assert!(!another_instance_running(&env), "a stranger on the old port looks like a running copy");

        let Ok(Instance::Primary(rx)) = init(&[], &env) else {
            panic!("the first launch did not become primary");
        };
        assert!(another_instance_running(&env), "the primary does not hold its profile");
        let port: u16 = std::fs::read_to_string(dir.join(PORT_FILE)).unwrap().parse().unwrap();

        // Not JSON, the old bare list, and a wrong token: each dropped, and
        // the listener carries on.
        let forged = |payload: &[u8]| {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.write_all(payload).unwrap();
        };
        forged(b"this is not an argument list");
        forged(br#"["/tmp/evil.torrent"]"#);
        forged(format!(r#"{{"token":"{}","args":["/tmp/evil.torrent"]}}"#, "0".repeat(64)).as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(TOKEN_FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "the token is readable by other users");
        }

        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let args = vec![String::from("relative.torrent"), String::from(magnet)];
        assert!(matches!(init(&args, &env), Ok(Instance::Secondary)));

        let got = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("nothing arrived");
        assert_eq!(got, forwardable(&args), "the garbled hand-off arrived, or the real one changed");
        assert!(std::path::Path::new(&got[0]).is_absolute());

        hand_over(vec![String::from("from the finder")]);
        let got = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("hand_over lost it");
        assert_eq!(got, ["from the finder"]);

        // The desktop's activation token travels with the arguments, for the
        // Add dialog to come to the front with - from the profile's own
        // copies only.
        let secret = std::fs::read_to_string(dir.join(TOKEN_FILE)).unwrap();
        forged(format!(r#"{{"token":"{}","args":["x"],"activation":"evil"}}"#, "0".repeat(64)).as_bytes());
        forged(format!(r#"{{"token":"{}","args":["y"],"activation":"kwin-42"}}"#, secret.trim()).as_bytes());
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)).expect("nothing arrived"), ["y"]);
        assert_eq!(take_activation().as_deref(), Some("kwin-42"));
        assert_eq!(take_activation(), None, "a token is for one window");
        drop(stranger);
        // The lock stays held for this test process's life; on Windows its
        // file cannot be deleted under it, and the folder is scratch anyway.
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The ordinary profile's route - a fixed port, no lock file - takes a
    /// hand-off with the token and drops one without it, like a portable one.
    #[test]
    fn the_fixed_port_route_also_wants_the_token() {
        let dir = crate::bittorrent::scratch_dir("ipc-port");
        // The primary half as init_on_port sets it up, minus the in-process
        // queue, which only one test in this process may claim.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = channel();
        spawn_accept_loop(listener, tx, token(&dir));
        let mut forged = TcpStream::connect(addr).unwrap();
        forged.write_all(br#"{"token":"","args":["forged"]}"#).unwrap();
        drop(forged);
        let magnet = String::from("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567");
        assert!(matches!(init_on_port(std::slice::from_ref(&magnet), addr, &dir), Ok(Instance::Secondary)));
        let got = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("nothing arrived");
        assert_eq!(got, [magnet], "the forged hand-off arrived");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Something on the pre-0.5.2 port - an older copy, or a stranger - stops
    /// a start with a message, and is sent nothing: no token, no arguments.
    #[test]
    fn a_holder_of_the_old_port_is_refused_and_told_nothing() {
        let holder = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = holder.local_addr().unwrap();
        let err = older_copy_on(Some(addr)).expect_err("started beside the old port's holder");
        assert!(err.to_string().contains(&addr.to_string()), "{err}");
        holder.set_nonblocking(true).unwrap();
        assert!(holder.accept().is_err(), "the start connected to the old port");
        drop(holder);
        assert!(older_copy_on(Some(addr)).is_ok(), "a free port still refused");
        assert!(older_copy_on(None).is_ok());
    }

    /// A restart gives up waiting after the time it was given, rather than
    /// hanging on a port that is never released.
    #[test]
    fn a_restart_stops_waiting_for_a_port_that_stays_held() {
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let start = std::time::Instant::now();
        wait_for_port(held.local_addr().unwrap(), std::time::Duration::from_millis(500));
        let took = start.elapsed();
        assert!(took >= std::time::Duration::from_millis(400), "gave up early: {took:?}");
        assert!(took < std::time::Duration::from_secs(5), "kept waiting: {took:?}");

        // And with the port free, the profile's own wait returns at once.
        let dir = crate::bittorrent::scratch_dir("ipc-free");
        let env = Environment::at(dir.clone());
        let start = std::time::Instant::now();
        wait_until_free(&env, std::time::Duration::from_secs(30));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A file named relative to the second launch's folder reaches the
    /// running instance as a full path, which its own folder cannot change;
    /// links and flags arrive untouched.
    #[test]
    fn a_handed_over_file_name_is_absolute() {
        let here = std::env::current_dir().unwrap();
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let full = here.join("already").join("full.torrent");
        let sent = forwardable(&[
            "sub/file.torrent".to_owned(),
            magnet.to_owned(),
            "--portable".to_owned(),
            full.to_string_lossy().into_owned(),
        ]);
        assert_eq!(std::path::Path::new(&sent[0]), here.join("sub").join("file.torrent"));
        assert_eq!(sent[1], magnet);
        assert_eq!(sent[2], "--portable");
        assert_eq!(std::path::Path::new(&sent[3]), full);
    }
}
