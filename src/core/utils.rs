// Port of src/picotorrent/core/utils.{hpp,cpp}

use std::path::Path;

/// Percent-encode for a URL: everything outside the RFC 3986 unreserved set
/// becomes `%XX`.
///
/// `keep_slash` leaves `/` alone too - a path wants it kept, a query parameter
/// does not.
pub fn percent_encode(bytes: &[u8], keep_slash: bool) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC};
    const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    const PATH: &AsciiSet = &UNRESERVED.remove(b'/');
    percent_encoding::percent_encode(bytes, if keep_slash { PATH } else { UNRESERVED }).to_string()
}

/// Mimics Win32 StrFormatByteSize64 which PicoTorrent used via
/// Utils::toHumanFileSize.
pub fn to_human_file_size(bytes: i64) -> String {
    const UNITS: [&str; 7] = ["bytes", "KB", "MB", "GB", "TB", "PB", "EB"];

    if bytes < 0 {
        return String::from("-");
    }

    if bytes < 1024 {
        return format!("{} {}", bytes, UNITS[0]);
    }

    let mut value = bytes as f64;
    let mut unit = 0usize;

    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }

    // StrFormatByteSize shows up to two decimals
    format!("{:.2} {}", value, UNITS[unit])
}

/// A transfer rate as a human-readable string, e.g. `1.4 MB/s`.
///
/// Formats whatever it is given; deciding that a rate is too small to be worth
/// showing belongs to the caller (see `ui::format::speed_text`).
pub fn to_human_speed(bytes_per_second: i64) -> String {
    format!("{}/s", to_human_file_size(bytes_per_second))
}

/// Hand a URL, file or folder to whatever the desktop opens it with.
///
/// The association is the user's and was made long before NanoTorrent existed,
/// which is what makes this useful to a plugin: it reaches "the player they
/// chose" without being told which one that is, and without naming a program.
///
/// Returns whether the handler could be started - not whether it did anything.
/// Nothing here can see what happens after the shell takes over.
pub fn open_target(target: &str) -> bool {
    if recorded(target) {
        return true;
    }
    match open::that_detached(target) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!("could not open {target:?}: {err}");
            false
        }
    }
}

/// What tests asked to open, in order - recorded in place of opening it.
#[cfg(test)]
pub static OPENED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// True under test, having recorded `target` in [`OPENED`]: a test run must not
/// start programs on the developer's desktop, and a test can still check that
/// something would have been opened.
fn recorded(target: &str) -> bool {
    #[cfg(test)]
    {
        OPENED.lock().unwrap().push(target.to_owned());
        true
    }
    #[cfg(not(test))]
    {
        let _ = target;
        false
    }
}

/// Show a downloaded torrent's folder in the desktop's file manager.
///
/// Port of Utils::openAndSelect. Windows selects the folder inside its parent,
/// which is what explorer's /select does; everywhere else the folder is simply
/// opened, there being no portable equivalent of "reveal this item".
pub fn open_and_select(path: &Path) {
    if recorded(&path.to_string_lossy()) {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // A '"' in the path would close the quoting below and inject extra
        // explorer arguments (explorer can launch programs). A real Windows
        // path can't contain one, so treat its presence as hostile and just
        // open the parent folder instead of selecting.
        if path.to_string_lossy().contains('"') {
            if let Some(parent) = path.parent() {
                let _ = open::that(parent);
            }
            return;
        }
        // explorer parses "/select,<path>" itself and is picky about it. The
        // path MUST be quoted, or spaces / parentheses in it break the parse
        // and explorer silently opens Documents instead. Rust's normal arg
        // quoting would wrap the whole "/select,<path>" token (which explorer
        // misreads), so pass it verbatim with raw_arg and quote the path only.
        if let Err(err) = std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
        {
            tracing::error!("cannot open explorer for {}: {err}", path.display());
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        // The path IS the folder holding the download, so open it - not its
        // parent. Mirroring the Windows call was wrong: explorer's /select
        // highlights the folder inside its parent, whereas open::that simply
        // opens whatever it is given, so this used to land a level too high
        // (the home directory instead of the download folder).
        //
        // There is no portable "reveal this item" equivalent; opening the
        // containing folder is what the menu entry promises anyway.
        //
        // Under a sandbox this goes through the desktop's OpenURI portal, and
        // a save path outside what the sandbox can reach may be refused - which
        // is why the error is logged rather than dropped.
        if let Err(err) = open::that(path) {
            tracing::error!("cannot open {}: {err}", path.display());
        }
    }
}

/// A string as the NUL-terminated UTF-16 that Win32's `W` functions take.
#[cfg(windows)]
pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Free and total bytes on the filesystem holding `path`, or `None` if it
/// cannot be determined (a path that does not exist, a permission error, an
/// unsupported platform).
///
/// There is no std API for this, so it is one small platform call each. The
/// caller must treat `None` as "do not know" and take no action on it -
/// pausing every torrent because a stat failed would be worse than the disk
/// filling.
#[cfg(windows)]
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    // GetDiskFreeSpaceExW takes a directory; walk up until one exists, so a
    // save path that has not been created yet still reports its drive.
    let mut dir = path;
    while !dir.is_dir() {
        dir = dir.parent()?;
    }

    let wide = wide(dir);

    // SAFETY: a zeroed ULARGE_INTEGER is a valid value of the union, `wide` is
    // NUL-terminated and outlives the call, and both outputs are ours.
    unsafe {
        let mut avail: winapi::um::winnt::ULARGE_INTEGER = std::mem::zeroed();
        let mut total: winapi::um::winnt::ULARGE_INTEGER = std::mem::zeroed();
        // Available-to-caller rather than total free, so a disk quota is
        // respected - the same reason the unix arm reads f_bavail.
        let ok = winapi::um::fileapi::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut avail,
            &mut total,
            std::ptr::null_mut(),
        );
        (ok != 0).then(|| (*avail.QuadPart(), *total.QuadPart()))
    }
}

#[cfg(unix)]
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;

    let mut dir = path;
    while !dir.is_dir() {
        dir = dir.parent()?;
    }

    let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed statvfs is a valid starting state and c_path is a valid
    // NUL-terminated string that outlives the call.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
        return None;
    }

    // f_bavail, not f_bfree: the reserved blocks root can still use are not
    // available to this process and counting them would report space that
    // cannot actually be written.
    let unit = st.f_frsize as u64;
    Some((st.f_bavail as u64 * unit, st.f_blocks as u64 * unit))
}

/// Free space as a percentage of the volume, for the low-disk guard.
pub fn free_space_percent(path: &Path) -> Option<f64> {
    let (free, total) = disk_space(path)?;
    (total > 0).then(|| free as f64 * 100.0 / total as f64)
}

/// The work area of the monitor nearest `(x, y)` - its left, top, right and
/// bottom edge, in PHYSICAL pixels on the virtual screen - or `None` when it
/// cannot be determined.
///
/// Work area, not screen: it excludes the taskbar, which is exactly the space
/// a window may actually occupy. Edges rather than a height, because a
/// dialog does not open at the corner of it: Windows cascades it below and to
/// the right of its owner, and one as tall as the work area then ends under
/// the taskbar.
#[cfg(windows)]
pub fn work_area_at(x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
    use winapi::um::winuser::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };

    // Was SPI_GETWORKAREA, which answers for the PRIMARY monitor and nothing
    // else. On a second screen - shorter, or scaled differently - the caller
    // divided the primary's height by this window's scale factor and got a
    // limit taller than the monitor the window was actually on, so the clamp
    // never engaged and tall dialogs ran off the bottom of the screen.
    let point = winapi::shared::windef::POINT { x, y };
    // SAFETY: a by-value POINT and a documented flag; the returned handle is
    // not owned and is only passed straight back to GetMonitorInfoW.
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() {
        return None;
    }

    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    // SAFETY: cbSize is set, which is the whole contract of this call.
    let ok = unsafe { GetMonitorInfoW(monitor, &mut info) };
    let w = info.rcWork;
    (ok != 0).then_some((w.left, w.top, w.right, w.bottom))
}

/// Whether any monitor shows the point `(x, y)`, in physical pixels. Off
/// Windows there is no asking, so the answer is yes and `--reset-window` is
/// the way back from a window left off screen.
#[cfg(windows)]
pub fn on_a_monitor(x: i32, y: i32) -> bool {
    use winapi::um::winuser::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
    let point = winapi::shared::windef::POINT { x, y };
    // SAFETY: a by-value POINT and a documented flag; the handle is only
    // compared with null.
    !unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) }.is_null()
}

#[cfg(not(windows))]
pub fn on_a_monitor(_x: i32, _y: i32) -> bool {
    true
}

/// Are these the same folder?
///
/// Compared through the filesystem where possible, so `D:\dl` and `D:\dl\` -
/// and on Windows `d:\DL` - are one place rather than three. Falls back to
/// comparing the paths for ones that do not exist yet, which is the honest
/// answer when there is nothing to canonicalise.
pub(crate) fn same_folder(a: impl AsRef<std::path::Path>, b: impl AsRef<std::path::Path>) -> bool {
    let (a, b) = (a.as_ref(), b.as_ref());
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Write a secret - a key - readable by its owner only, from the moment the
/// file exists.
///
/// Created with the mode rather than chmod'd afterwards: between the two there
/// is a window in which the key is world-readable, and a key that was briefly
/// readable is a key that leaked. The mode is set again after opening, because
/// `mode()` only applies to a file it creates, and an older version may have
/// left one behind readable by everyone.
#[cfg(unix)]
pub(crate) fn write_private(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(bytes)?;
    Ok(())
}

/// Windows has no mode bits to set: both callers write under the per-user
/// `%LOCALAPPDATA%`, whose ACL is the owner-only part, and the database key is
/// DPAPI ciphertext besides.
#[cfg(not(unix))]
pub(crate) fn write_private(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    use anyhow::Context;
    std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    /// A key is owner-only, also when it replaces one an older version left
    /// readable by everyone.
    #[cfg(unix)]
    #[test]
    fn a_private_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nt-private-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key.pem");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        super::write_private(&path, b"new").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let body = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((mode, body.as_slice()), (0o600, &b"new"[..]));
    }

    /// The probe must agree with itself and stay in range on a path that
    /// certainly exists. Exact figures are the filesystem's business, but a
    /// percentage outside 0-100, or free exceeding total, means the union
    /// fields or the block-size multiply are wrong - and this silently decides
    /// whether every torrent gets paused.
    #[test]
    fn disk_space_is_self_consistent() {
        let here = std::env::temp_dir();
        let (free, total) = super::disk_space(&here).expect("temp dir is on a real volume");
        assert!(total > 0, "volume reports zero size");
        assert!(free <= total, "free {free} exceeds total {total}");

        let pct = super::free_space_percent(&here).unwrap();
        assert!((0.0..=100.0).contains(&pct), "percentage out of range: {pct}");

        // A path that cannot exist reports "do not know" rather than zero -
        // the guard must never read a failure as a full disk.
        let missing = std::path::Path::new("nanotorrent-no-such-dir-9f3a2b");
        assert!(super::disk_space(missing).is_none());
    }

    /// One folder spelled two ways is one folder - the portable copy must not
    /// offer to copy a profile onto itself - and two folders are two, whether
    /// or not they exist yet.
    #[test]
    fn same_folder_compares_places_not_spellings() {
        let tmp = std::env::temp_dir();
        let dotted = tmp.join(".");
        assert!(super::same_folder(&tmp, &dotted), "{tmp:?} and {dotted:?}");
        assert!(!super::same_folder(&tmp, tmp.join("..")));

        let ghost = tmp.join("nanotorrent-no-such-dir-9f3a2b");
        assert!(super::same_folder(&ghost, &ghost), "a folder that does not exist yet");
        assert!(!super::same_folder(&ghost, &tmp));
    }

    /// Every byte value, against the rule the hand-written encoder this
    /// replaced spelled out: unreserved stays, `/` stays only when asked,
    /// everything else is `%XX` in upper case.
    #[test]
    fn percent_encoding_keeps_exactly_the_unreserved_set() {
        let all: Vec<u8> = (0..=255).collect();
        for keep_slash in [false, true] {
            let mut want = String::new();
            for &b in &all {
                if b.is_ascii_alphanumeric()
                    || matches!(b, b'-' | b'_' | b'.' | b'~')
                    || (keep_slash && b == b'/')
                {
                    want.push(b as char);
                } else {
                    want.push_str(&format!("%{b:02X}"));
                }
            }
            assert_eq!(super::percent_encode(&all, keep_slash), want);
        }
        assert_eq!(super::percent_encode(b"a b/c", true), "a%20b/c");
        assert_eq!(super::percent_encode(b"a b/c", false), "a%20b%2Fc");
    }

    use super::*;

    #[test]
    fn human_file_size_boundaries() {
        assert_eq!(to_human_file_size(-1), "-");
        assert_eq!(to_human_file_size(0), "0 bytes");
        assert_eq!(to_human_file_size(1023), "1023 bytes");
        assert_eq!(to_human_file_size(1024), "1.00 KB");
        assert_eq!(to_human_file_size(1536), "1.50 KB");
        assert_eq!(to_human_file_size(1024 * 1024), "1.00 MB");
        assert_eq!(to_human_file_size(1024i64.pow(3)), "1.00 GB");
        assert_eq!(to_human_file_size(1024i64.pow(4)), "1.00 TB");
    }

    #[test]
    fn human_speed_suffixes_per_second() {
        assert_eq!(to_human_speed(1024), "1.00 KB/s");
        assert_eq!(to_human_speed(0), "0 bytes/s");
    }
}


#[cfg(test)]
mod work_area {
    /// A point nowhere near a monitor still gets an answer rather than None -
    /// None means "unclamped", and silently unclamping is the bug.
    #[test]
    #[cfg(windows)]
    fn a_far_off_point_still_clamps() {
        let area = super::work_area_at(-100_000, -100_000);
        assert!(
            area.is_some_and(|(l, t, r, b)| r - l > 200 && b - t > 200),
            "got {area:?}"
        );
    }
}

