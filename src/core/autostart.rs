//! Start NanoTorrent when the user logs in.
//!
//! The `ui.autostart` setting is the source of truth and the login item is
//! made to match it - written when on, removed when off - at every start and
//! after every save. So a `--set start-with-system` from the command line or
//! the web interface takes effect the next time the window opens, and a login
//! item left pointing at an old copy of the program is rewritten to this one.
//!
//! The item runs the program with `--autostart`, which is what tells a start
//! at login apart from someone opening it, so only the former goes to the
//! tray or starts minimised (`ui.startup_window`).
//!
//! One file or value per platform, per user, nothing system-wide:
//! - Windows: a value under `HKCU\...\CurrentVersion\Run`
//! - Linux and the BSDs: an XDG autostart entry in `~/.config/autostart`
//! - macOS: a LaunchAgent in `~/Library/LaunchAgents`

use crate::core::configuration::Configuration;

/// The flag the login item passes. See [`crate::AUTOSTART_FLAG`].
const FLAG: &str = "--autostart";

/// The reverse-DNS id the desktop file and metainfo use, which the login item
/// is named after so it is recognisably ours.
#[cfg(unix)]
const APP_ID: &str = "org.nanotorrent.NanoTorrent";

/// False in the Microsoft Store build: inside the MSIX container a Run value
/// is virtualised where the shell never looks, and a packaged app starts at
/// login through its manifest's StartupTask instead, which this build does not
/// declare.
pub fn available() -> bool {
    #[cfg(windows)]
    return crate::core::environment::needs_own_windows_identity();
    #[cfg(not(windows))]
    true
}

/// Make the login item match `ui.autostart`. Failures are logged, not raised:
/// a start-up that cannot write a login item should still start.
pub fn sync(cfg: &Configuration) {
    // The login item is the real user's, not a test's: Preferences OK in the
    // screenshot run and `/api/settings/apply` in the endpoint tests both reach
    // this, and would add or remove the real one.
    if cfg!(test) {
        return;
    }
    let want = cfg.get_bool("ui.autostart");
    let result = if want { program().and_then(|exe| install(&exe)) } else { remove() };
    match result {
        Ok(()) => tracing::debug!("login item {}", if want { "in place" } else { "absent" }),
        Err(err) => tracing::warn!("could not {} the login item: {err:#}", if want { "write" } else { "remove" }),
    }
}

/// The program a login should run: the AppImage when this is one - the
/// executable inside it lives in a mount that is gone after a reboot - and
/// this executable otherwise.
pub fn program() -> anyhow::Result<std::path::PathBuf> {
    if let Some(image) = std::env::var_os("APPIMAGE") {
        return Ok(image.into());
    }
    Ok(std::env::current_exe()?)
}

// --- Windows -----------------------------------------------------------------

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "NanoTorrent";

#[cfg(windows)]
fn install(exe: &std::path::Path) -> anyhow::Result<()> {
    if !available() {
        anyhow::bail!("not available in the Microsoft Store build");
    }
    crate::core::file_assoc::set_string(RUN_KEY, Some(RUN_VALUE), &format!("\"{}\" {FLAG}", exe.display()))
}

#[cfg(windows)]
fn remove() -> anyhow::Result<()> {
    use crate::core::utils::wide;
    use winapi::um::winreg::{HKEY_CURRENT_USER, RegDeleteKeyValueW};
    let (key, value) = (wide(RUN_KEY), wide(RUN_VALUE));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr()) };
    // Not there is what was wanted.
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    match rc {
        0 | ERROR_FILE_NOT_FOUND => Ok(()),
        rc => anyhow::bail!("RegDeleteKeyValueW failed: {rc}"),
    }
}

// --- Linux and the other XDG desktops ------------------------------------------

#[cfg(all(unix, not(target_os = "macos")))]
fn item() -> anyhow::Result<std::path::PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config")))
        .ok_or_else(|| anyhow::anyhow!("neither XDG_CONFIG_HOME nor HOME is set"))?;
    Ok(config.join("autostart").join(format!("{APP_ID}.desktop")))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn install(exe: &std::path::Path) -> anyhow::Result<()> {
    let item = item()?;
    if let Some(dir) = item.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&item, desktop_entry(exe))?;
    Ok(())
}

/// The autostart entry. Exec quotes the path, and escapes what the Desktop
/// Entry spec says must be escaped inside quotes, so a path with a space or a
/// quote in it still runs.
#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_entry(exe: &std::path::Path) -> String {
    let path = exe.display().to_string();
    let mut quoted = String::with_capacity(path.len() + 2);
    for c in path.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    format!(
        "[Desktop Entry]\nType=Application\nName=NanoTorrent\nExec=\"{quoted}\" {FLAG}\n\
         Icon={}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        APP_ID
    )
}

#[cfg(all(unix, not(target_os = "macos")))]
fn remove() -> anyhow::Result<()> {
    match std::fs::remove_file(item()?) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

// --- macOS -------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn item() -> anyhow::Result<std::path::PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    Ok(std::path::Path::new(&home)
        .join("Library/LaunchAgents")
        .join(format!("{APP_ID}.plist")))
}

#[cfg(target_os = "macos")]
fn install(exe: &std::path::Path) -> anyhow::Result<()> {
    let item = item()?;
    if let Some(dir) = item.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let exe = quick_xml::escape::escape(exe.display().to_string()).into_owned();
    std::fs::write(
        &item,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n<dict>\n\
             \t<key>Label</key><string>{}</string>\n\
             \t<key>ProgramArguments</key><array><string>{exe}</string><string>{FLAG}</string></array>\n\
             \t<key>RunAtLoad</key><true/>\n\
             </dict>\n</plist>\n",
            APP_ID
        ),
    )?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn remove() -> anyhow::Result<()> {
    match std::fs::remove_file(item()?) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    /// A path with a space and a quote in it still comes out as one argument.
    #[test]
    fn the_desktop_entry_quotes_the_program() {
        let entry = super::desktop_entry(std::path::Path::new("/opt/my \"apps\"/nanotorrent"));
        assert!(entry.contains("Exec=\"/opt/my \\\"apps\\\"/nanotorrent\" --autostart\n"), "{entry}");
    }
}
