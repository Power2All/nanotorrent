//! Making the main window modal while a dialog is open.
//!
//! Three parts, and all three are needed:
//!
//! * **Ownership.** Each dialog is made an owned window of the main one. An
//!   owned window stays above its owner and, when it is destroyed, Windows
//!   hands activation back to that owner. Without this the dialog is an
//!   unrelated top-level, and closing it dropped the main window behind
//!   whatever happened to be next in the Z-order - usually another
//!   application, which looked like the main window had minimised itself.
//! * **`EnableWindow(owner, false)`.** What makes a real modal: the title bar
//!   stops responding, and clicking the blocked window flashes the dialog
//!   rather than raising itself over it. Nothing in Slint can do that part.
//! * **A `blocked` flag** the window reads to lay a transparent TouchArea over
//!   its content, so the behaviour degrades to "inert" rather than to nothing
//!   on platforms without the two calls above.

use slint::ComponentHandle;

use super::{AppTheme, MainWindow};

/// Bring a window to the front and give it focus.
///
/// `slint::Window` has no raise or focus call, so restoring from the tray left
/// the window behind whatever was in front of it.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn raise(window: &MainWindow) {
    #[cfg(windows)]
    {
        let Some(hwnd) = hwnd(window) else { return };
        unsafe {
            // SW_RESTORE first: a window that was minimised comes back
            // minimised otherwise, and SetForegroundWindow will not un-do that.
            winapi::um::winuser::ShowWindow(hwnd, winapi::um::winuser::SW_RESTORE);
            winapi::um::winuser::SetForegroundWindow(hwnd);
        }
    }
}

/// Block or unblock the main window.
pub fn set_blocked(window: &MainWindow, blocked: bool) {
    window.set_blocked(blocked);
    #[cfg(windows)]
    enable_native(window, !blocked);
}

/// Make `dialog` an owned window of `owner`, if it is not already.
///
/// Called from the modal poll rather than at each `show()`, so a dialog opened
/// by any path is covered and re-showing an existing one costs one comparison.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn own<T: ComponentHandle>(dialog: &T, owner: &MainWindow) {
    #[cfg(windows)]
    {
        use winapi::um::winuser::{GWLP_HWNDPARENT, GetWindowLongPtrW, SetWindowLongPtrW};

        let (Some(dialog), Some(owner)) = (hwnd(dialog), hwnd(owner)) else {
            return;
        };
        unsafe {
            if GetWindowLongPtrW(dialog, GWLP_HWNDPARENT) != owner as isize {
                SetWindowLongPtrW(dialog, GWLP_HWNDPARENT, owner as isize);
            }
        }
    }
}

/// Enable or disable the main window at the Win32 level, which is what makes
/// it refuse clicks while a dialog is up.
#[cfg(windows)]
fn enable_native(window: &MainWindow, enabled: bool) {
    let Some(hwnd) = hwnd(window) else { return };
    unsafe {
        // No SetForegroundWindow to follow: callers re-enable BEFORE the
        // dialog hides, so Windows picks this window - the owner, and now
        // enabled - on its own. Grabbing the foreground afterwards worked but
        // showed another application for a frame first.
        winapi::um::winuser::EnableWindow(hwnd, i32::from(enabled));
    }
}

/// The app's theme: 0 system, 1 dark, 2 light.
static THEME: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[cfg(any(windows, target_os = "macos"))]
fn winit_theme() -> Option<slint::winit_030::winit::window::Theme> {
    use slint::winit_030::winit::window::Theme;
    match THEME.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(Theme::Dark),
        2 => Some(Theme::Light),
        _ => None,
    }
}

/// Pick Slint's backend now, with every window it creates born in the app's
/// theme (see `theme_title_bar`). Honours `SLINT_BACKEND`, which is how the
/// renderer choice reaches it. Once per process; a second call - or one after
/// a test has installed its own platform - finds one set and changes nothing.
/// On Linux the hook only adds the activation token - see `activate_next`.
pub fn install_backend() {
    if let Err(e) = slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|attrs| {
            #[cfg(any(windows, target_os = "macos"))]
            let attrs = attrs.with_theme(winit_theme());
            with_activation(attrs)
        })
        .select()
    {
        tracing::debug!("Slint backend not installed here: {e}");
    }
}

thread_local! {
    static ACTIVATION: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Have the next window made come to the front with the desktop's activation
/// `token`: Slint never passes one, and without it a Wayland compositor opens
/// a window from a program in the background behind the one in front.
/// Called right before the window is constructed, which is when the
/// attributes hook below runs.
pub fn activate_next(token: Option<String>) {
    ACTIVATION.with(|a| *a.borrow_mut() = token);
}

fn with_activation(attrs: slint::winit_030::winit::window::WindowAttributes) -> slint::winit_030::winit::window::WindowAttributes {
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(token) = ACTIVATION.with(|a| a.borrow_mut().take()) {
        use slint::winit_030::winit::platform::startup_notify::WindowAttributesExtStartupNotify;
        use slint::winit_030::winit::window::ActivationToken;
        return attrs.with_activation_token(ActivationToken::from_raw(token));
    }
    attrs
}

/// Give a window's title bar - and every window created after it - the app's
/// theme rather than the system's.
///
/// Windows draws the title bar itself and paints it light unless told
/// otherwise, so with NanoTorrent set to Dark every window had a white strip
/// across the top. `theme_id` is the setting: "dark", "light", or "system".
///
/// Through winit rather than DwmSetWindowAttribute: winit owns that state and
/// re-applies the system theme on every WM_SETTINGCHANGE unless the window was
/// created with a theme of its own - which the hook in `install_backend` gives
/// it. `set_theme` covers a window that already exists.
/// ponytail: a window that was born "system" and is switched to light or dark
/// while open can drift back on a settings broadcast; restart fixes it.
///
/// macOS the same way: winit sets the window's NSAppearance, so the title
/// bar - and Slint's palette, which follows the window's theme - match the
/// setting rather than System Settings.
///
/// On Linux the window manager draws the decorations and has no per-window
/// say in their colour, so only the content is themed - through `AppTheme`,
/// which a Dialog puts into its palette (globals.slint).
///
/// Called as each window is shown, so it is also where a window gets its icon
/// on Wayland, which has to be sent per window (see `wayland_icon`).
pub fn theme_title_bar<T>(window: &T, theme_id: &str)
where
    T: ComponentHandle + 'static,
    for<'a> AppTheme<'a>: slint::Global<'a, T>,
{
    remember_theme(theme_id);
    window.global::<AppTheme>().set_id(theme_id.into());
    #[cfg(target_os = "linux")]
    once_created(window.as_weak(), super::wayland_icon::set);
    #[cfg(any(windows, target_os = "macos"))]
    {
        use slint::winit_030::WinitWindowAccessor;
        window.window().with_winit_window(|w| w.set_theme(winit_theme()));
    }
}

/// The theme windows created from now on are born in; see `theme_title_bar`.
pub fn remember_theme(theme_id: &str) {
    THEME.store(
        match theme_id {
            "dark" => 1,
            "light" => 2,
            _ => 0,
        },
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The theme last given to `remember_theme`, as its setting string - for a
/// window opened where the configuration is not to hand (a plugin's).
pub fn remembered_theme() -> &'static str {
    match THEME.load(std::sync::atomic::Ordering::Relaxed) {
        1 => "dark",
        2 => "light",
        _ => "system",
    }
}

/// Run `f` once a window that was just shown has its native window. Slint
/// creates that when its event loop gets there, which can be after `show()`
/// returned, and drops what is asked of it before then (a minimise: "winit is
/// missing attributes"), so this waits for it - up to 50 tries of 20 ms, and
/// then runs `f` anyway: late is better than never for what it carries.
pub fn once_created<T: ComponentHandle + 'static>(weak: slint::Weak<T>, f: impl FnOnce(&T) + 'static) {
    fn attempt<T: ComponentHandle + 'static>(weak: slint::Weak<T>, f: impl FnOnce(&T) + 'static, tries: u32) {
        use slint::winit_030::WinitWindowAccessor;
        let Some(c) = weak.upgrade() else { return };
        if tries == 0 || c.window().with_winit_window(|_| ()).is_some() {
            f(&c);
        } else {
            slint::Timer::single_shot(std::time::Duration::from_millis(20), move || {
                attempt(weak, f, tries - 1)
            });
        }
    }
    attempt(weak, f, 50);
}

/// The Win32 handle behind a Slint window, or `None` before it is shown.
#[cfg(windows)]
fn hwnd<T: ComponentHandle>(component: &T) -> Option<winapi::shared::windef::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = component.window().window_handle();
    let handle = handle.window_handle().ok()?;
    match handle.as_raw() {
        // isize::from is how the 0.6 NonZeroIsize reaches the winapi HWND.
        RawWindowHandle::Win32(win32) => Some(isize::from(win32.hwnd) as _),
        _ => None,
    }
}
