//! Real desktop notifications: the Win10/11 bottom-right popup and Action
//! Center entry on Windows, the D-Bus notification daemon on Linux, and
//! Notification Center on macOS.
//!
//! The three platforms share nothing but the entry points below. Windows is
//! hand-rolled because of the AUMID dance described next; Linux and macOS both
//! go through `notify-rust`, which asks for nothing at startup beyond telling
//! macOS whose notification this is.
//!
//! An *unpackaged* desktop app only gets toasts if Windows can find its
//! AppUserModelID on a Start Menu shortcut - the registry key alone never
//! registers it as a notification source, which is why it never appeared under
//! Settings > Notifications. So at startup we drop a shortcut carrying the
//! AUMID (idempotent) and tag the process with the same AUMID, then fire
//! toasts against it.
//!
//! Everything here uses `winapi`, deliberately NOT the `windows` crate: the
//! latter's Win32_UI_Shell module pulls a raw-dylib `comctl32` import
//! (GetWindowSubclass) that fails to load against the classic comctl32 this
//! app runs on for dark-mode owner-drawing.

#[cfg(windows)]
const AUMID: &str = "Power2All.NanoTorrent";

// Toast images must be PNG/JPEG (an .ico won't render), so ship a PNG copy of
// the app icon and drop it on disk for the toast to reference by file path.
//
// Linux wants the same file for a different reason: see `download_complete`.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
/// The 256px derivative, not `res/app.png`.
///
/// The master is 2048x2048 and about 2 MB. It is the right source for the
/// Store, which scales it down to a dozen sizes at package time, and the wrong
/// thing to compile into the binary twice for a notification icon and a
/// favicon. `res/app-256.png` is generated from it - see res/README.md.
const TOAST_ICON_PNG: &[u8] = include_bytes!("../../res/app-256.png");

/// Stable on-disk path for the toast icon (written once from TOAST_ICON_PNG).
///
/// A real directory rather than a temporary one on both platforms: the shell
/// (Windows) or the notification daemon (Linux) reads this file when it draws
/// the popup, which can be after this process has gone, so it has to outlive
/// us.
///
/// Windows uses the per-user `%LOCALAPPDATA%\NanoTorrent` even for a portable
/// install, not the profile `get_application_data_path` would pick: the Start
/// Menu shortcut and the `.shortcut_target` marker beside it already point at
/// this file.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn icon_path() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        Some(crate::core::environment::Environment::user_data_dir()?.join("toast_icon.png"))
    }
    #[cfg(not(windows))]
    {
        Some(
            crate::core::environment::Environment::create()
                .get_application_data_path()
                .join("toast_icon.png"),
        )
    }
}

/// Ensure the toast icon PNG exists on disk; returns its path if available.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn ensure_icon_file() -> Option<std::path::PathBuf> {
    let path = icon_path()?;
    if !path.exists() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, TOAST_ICON_PNG);
    }
    path.exists().then_some(path)
}

#[cfg(windows)]
#[link(name = "shell32")]
unsafe extern "system" {
    fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
}

#[cfg(windows)]
use super::utils::wide;

/// One-time setup so Windows recognises and displays our toasts. Best-effort:
/// any failure is logged, never fatal.
#[cfg(windows)]
pub fn register() {
    // A packaged build already has an identity, from its manifest. Doing the
    // dance below on top of it tags the process with an AUMID the package does
    // not own, and Windows then has no notification registration for what the
    // toast claims to be - which is why toasts from a Store install did not
    // appear. Leave the manifest identity alone.
    if !crate::core::environment::needs_own_windows_identity() {
        tracing::debug!("toast: packaged build, keeping the manifest identity");
        return;
    }

    // Legacy/registry hint (taskbar grouping display name + notification icon).
    let key = format!("Software\\Classes\\AppUserModelId\\{AUMID}");
    let _ = crate::core::file_assoc::set_string(&key, Some("DisplayName"), "NanoTorrent");
    if let Some(icon) = ensure_icon_file() {
        let _ =
            crate::core::file_assoc::set_string(&key, Some("IconUri"), &icon.display().to_string());
    }

    if let Err(e) = ensure_shortcut() {
        tracing::warn!("toast: could not create Start Menu shortcut: {e:#}");
    }

    // Tag this process so toasts and taskbar map to the same identity.
    let id = wide(AUMID);
    unsafe {
        SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
    }
}

/// macOS attributes a notification to a bundle identifier and falls back to
/// Terminal's when it is never told one, which would put "Terminal" above every
/// finished download. Claim our own, once.
///
/// Failure is expected and harmless for a binary run outside the .app bundle
/// (`cargo run`), so it is logged rather than treated as a problem.
#[cfg(target_os = "macos")]
pub fn register() {
    if let Err(e) = notify_rust::set_application(IDENTITY) {
        tracing::warn!("toast: could not claim the notification identity: {e}");
    }
}

/// Nothing to register: the D-Bus daemon takes the application name and icon
/// with each notification rather than up front.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn register() {}

/// Create `%APPDATA%\..\Start Menu\Programs\NanoTorrent\NanoTorrent.lnk` with
/// the AUMID property, unless it already exists. This is what lets Windows deliver
/// toasts to an unpackaged app and list it in notification settings.
#[cfg(windows)]
fn ensure_shortcut() -> anyhow::Result<()> {
    use winapi::shared::winerror::SUCCEEDED;
    use winapi::shared::wtypes::VT_LPWSTR;
    use winapi::um::combaseapi::{CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, CoTaskMemFree};
    use winapi::um::objbase::COINIT_APARTMENTTHREADED;
    use winapi::um::objidl::IPersistFile;
    use winapi::um::propidl::PROPVARIANT;
    use winapi::um::propkey::PKEY_AppUserModel_ID;
    use winapi::um::propsys::IPropertyStore;
    use winapi::um::shobjidl_core::{IShellLinkW, ShellLink};
    use winapi::{Class, Interface};

    // CLSCTX_INPROC_SERVER; keep as a literal to avoid winapi module churn.
    const CLSCTX_INPROC_SERVER: u32 = 0x1;

    let Some(appdata) = std::env::var_os("APPDATA") else {
        return Ok(());
    };
    // The installer's folder, and the installer's own shortcut in it: the
    // installer runs in the user's shell context, so this is the same file,
    // now carrying the AUMID. Up to 0.4.9 this shortcut sat beside the folder
    // instead. Start deduplicates two shortcuts to one exe, which left the
    // folder holding only "Uninstall NanoTorrent", and Windows 11 shows a
    // one-entry folder as that entry: two loose items, no folder (issue #46).
    let dir = std::path::Path::new(&appdata)
        .join(r"Microsoft\Windows\Start Menu\Programs\NanoTorrent");
    let lnk = dir.join("NanoTorrent.lnk");
    let _ = std::fs::remove_file(dir.with_extension("lnk"));
    let exe = std::env::current_exe()?;
    // Rewrite the shortcut whenever it does not point at the running exe.
    //
    // This used to early-out on the mere existence of the .lnk plus a marker
    // file, which meant a shortcut written by an older install pointed at that
    // install forever. That is not cosmetic: `register` below tags this process
    // with the AUMID, and Windows resolves the TASKBAR icon through the
    // shortcut carrying it - so a stale target left the taskbar on the generic
    // app glyph. Renaming the executable (0.2.5 split the GUI out as
    // nanotorrent-gui.exe) is exactly the case that broke it.
    //
    // The marker holds the path it was last written for, so the common case is
    // still one small file read and no COM at all. A shortcut newer than the
    // marker was rewritten by someone else - an upgrade's installer, without
    // the AUMID - and is written again.
    let marker = icon_path().map(|p| p.with_file_name(".shortcut_target"));
    let want = exe.display().to_string();
    let current = marker
        .as_ref()
        .and_then(|m| std::fs::read_to_string(m).ok());
    let modified = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let ours = matches!(
        (modified(&lnk), marker.as_deref().and_then(modified)),
        (Some(lnk), Some(mark)) if lnk <= mark
    );
    if ours && current.as_deref() == Some(want.as_str()) {
        return Ok(());
    }
    std::fs::create_dir_all(&dir)?;

    unsafe {
        CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED);

        let mut link: *mut IShellLinkW = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &ShellLink::uuidof(),
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IShellLinkW::uuidof(),
            &mut link as *mut _ as *mut _,
        );
        if !SUCCEEDED(hr) || link.is_null() {
            anyhow::bail!("CoCreateInstance(ShellLink) failed: {hr:#010x}");
        }

        (*link).SetPath(wide(exe.as_os_str()).as_ptr());
        // The shortcut's icon is what Windows shows as the toast/Action-Center
        // attribution icon; use the exe's embedded icon (index 0).
        (*link).SetIconLocation(wide(exe.as_os_str()).as_ptr(), 0);

        // Stamp the AUMID onto the shortcut via IPropertyStore.
        let mut store: *mut IPropertyStore = std::ptr::null_mut();
        if SUCCEEDED(
            (*link).QueryInterface(&IPropertyStore::uuidof(), &mut store as *mut _ as *mut _),
        ) && !store.is_null()
        {
            // Build a VT_LPWSTR PROPVARIANT holding the AUMID. SetValue copies
            // it, so the CoTaskMem buffer is freed again right after.
            let src = wide(AUMID);
            let buf = CoTaskMemAlloc(src.len() * 2) as *mut u16;
            if !buf.is_null() {
                std::ptr::copy_nonoverlapping(src.as_ptr(), buf, src.len());
                let mut pv: PROPVARIANT = std::mem::zeroed();
                pv.vt = VT_LPWSTR as u16;
                *pv.data.pwszVal_mut() = buf;
                (*store).SetValue(&PKEY_AppUserModel_ID, &pv);
                (*store).Commit();
                CoTaskMemFree(buf as *mut _);
            }
            (*store).Release();
        }

        // Persist the .lnk.
        let mut pf: *mut IPersistFile = std::ptr::null_mut();
        let hr = (*link).QueryInterface(&IPersistFile::uuidof(), &mut pf as *mut _ as *mut _);
        if SUCCEEDED(hr) && !pf.is_null() {
            if SUCCEEDED((*pf).Save(wide(lnk.as_os_str()).as_ptr(), 1))
                && let Some(m) = &marker
            {
                let _ = std::fs::write(m, want.as_bytes());
            }
            (*pf).Release();
        }
        (*link).Release();
    }
    Ok(())
}

/// Configuration key gating the notification below.
pub const ENABLED_KEY: &str = "notifications.download_complete";

/// One string doing two jobs on the two platforms that need it: the icon name
/// Linux looks up in the icon theme (matching `Icon=` in the `.desktop` entry
/// installed by `packaging/linux/install-desktop-entry.sh`) and the bundle
/// identifier macOS attributes notifications to (matching `CFBundleIdentifier`
/// in the .app built by the release workflow). Windows uses `AUMID` above
/// instead. Changing this means changing all three.
#[cfg(unix)]
const IDENTITY: &str = "org.nanotorrent.NanoTorrent";

/// The notifications tests raised, `(title, text)` - recorded in place of shown.
#[cfg(test)]
pub static SHOWN: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// True under test, having recorded the notification in [`SHOWN`]: a test run
/// must not put notifications on the developer's desktop, and a test can still
/// check that one would have been shown.
fn recorded(title: &str, name: &str) -> bool {
    #[cfg(test)]
    {
        if super::REAL_DESKTOP.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        SHOWN.lock().unwrap().push((title.to_owned(), name.to_owned()));
        true
    }
    #[cfg(not(test))]
    {
        let _ = (title, name);
        false
    }
}

/// Show a "download complete" toast for the given torrent.
///
/// The caller checks [`ENABLED_KEY`] first; this stays unconditional so the
/// setting is read in one place rather than plumbing a Configuration in here.
#[cfg(windows)]
pub fn download_complete(title: &str, name: &str) {
    if recorded(title, name) {
        return;
    }
    use tauri_winrt_notification::{IconCrop, Toast};
    let mut toast = Toast::new(AUMID).title(title).text1(name);
    if let Some(icon) = icon_path().filter(|p| p.exists()) {
        toast = toast.icon(&icon, IconCrop::Square, "NanoTorrent");
    }
    if let Err(e) = toast.show() {
        tracing::warn!("failed to show toast notification: {e:#}");
    }
}

/// The icon to hand the notification daemon.
///
/// An absolute path to the PNG, not the icon-theme name: the freedesktop
/// specification says `app_icon` may be either, and the theme name only
/// resolves once `packaging/linux/install-desktop-entry.sh` has installed the
/// `.desktop` entry and the icon beside it. A binary run straight out of
/// `target/release`, or an AppImage nobody integrated, has neither - and used
/// to get the generic glyph. The file is written from the copy compiled into
/// this executable, so it is always there to point at.
///
/// Falls back to the theme name if the file cannot be written (a read-only or
/// full data directory), which is exactly the old behaviour.
#[cfg(all(unix, not(target_os = "macos")))]
fn notification_icon() -> String {
    ensure_icon_file().map_or_else(|| IDENTITY.into(), |p| p.to_string_lossy().into_owned())
}

/// macOS ignores both `icon` and `appname` - it uses the bundle claimed in
/// [`register`] - so there is nothing to look up.
#[cfg(target_os = "macos")]
fn notification_icon() -> String {
    String::from(IDENTITY)
}

/// Linux and macOS, both through `notify-rust`.
///
/// The returned handle is dropped straight away. That is not neglect: on Linux
/// it holds nothing, and on macOS dropping an unused handle is what actually
/// posts the notification.
#[cfg(unix)]
pub fn download_complete(title: &str, name: &str) {
    if recorded(title, name) {
        return;
    }
    if let Err(e) = notify_rust::Notification::new()
        .appname("NanoTorrent")
        .icon(&notification_icon())
        .summary(title)
        .body(name)
        .show()
    {
        // A headless box with no session bus lands here for every completed
        // torrent. That is worth saying once per download and no louder: the
        // download itself succeeded.
        tracing::warn!("failed to show desktop notification: {e}");
    }
}

#[cfg(test)]
mod tests {
    // Read here rather than imported: the toast copy is configured out on
    // macOS, and the packaging check below applies there too.
    const TOAST_ICON_PNG: &[u8] = include_bytes!("../../res/app-256.png");

    /// Read a PNG's dimensions out of its IHDR, which is at a fixed offset:
    /// 8-byte signature, 4-byte chunk length, the tag, then width and height
    /// as big-endian u32s.
    fn png_size(bytes: &[u8]) -> (u32, u32) {
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
        assert_eq!(&bytes[12..16], b"IHDR", "IHDR is not the first chunk");
        let at = |o: usize| u32::from_be_bytes(bytes[o..o + 4].try_into().unwrap());
        (at(16), at(20))
    }

    /// `res/app-256.png` has to BE 256x256, because Linux packaging installs it
    /// into `hicolor/256x256` and `linuxdeploy` refuses an icon whose size is
    /// not one of the standard ones outright - it fails the AppImage build
    /// rather than merely looking wrong. This has been broken once already, by
    /// the master growing from 256 to 2048 while the packaging still pointed at
    /// it, so the size is pinned here rather than assumed.
    #[test]
    fn the_packaged_icon_is_the_size_its_directory_claims() {
        assert_eq!(png_size(TOAST_ICON_PNG), (256, 256));
    }

    /// And the packaging points at that file rather than at the 2048px master.
    ///
    /// Checked as text because `cargo deb`, `cargo generate-rpm`, the AppImage
    /// step and the per-user installer each name it separately, and nothing
    /// else makes them agree.
    #[test]
    fn every_linux_consumer_installs_the_256_icon() {
        for (what, src) in [
            ("Cargo.toml", include_str!("../../Cargo.toml")),
            (
                "install-desktop-entry.sh",
                include_str!("../../packaging/linux/install-desktop-entry.sh"),
            ),
            (
                "release.yml",
                include_str!("../../.github/workflows/release.yml"),
            ),
        ] {
            for line in src.lines() {
                // macOS builds its .icns by downscaling with `sips`, so that one
                // genuinely wants the master.
                if line.contains("sips") || line.trim_start().starts_with('#') {
                    continue;
                }
                assert!(
                    !line.contains("res/app.png"),
                    "{what} still installs the 2048px master: {}",
                    line.trim()
                );
            }
        }
    }
}
