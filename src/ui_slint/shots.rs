//! Screenshots of every window, drawn in memory.
//!
//! ```text
//! cargo test window_screenshots -- --ignored
//! ```
//!
//! writes `images/tests/*.png`. Nothing reaches the screen: a Slint platform of
//! its own gives each window a software-rendered buffer instead of an OS
//! window, so there is no window to steal focus, nothing under the mouse, and
//! no keystroke goes anywhere. Clicks the test needs (a right-click for the
//! context menu) are events handed to Slint directly, not to the OS.
//!
//! It is the real program, not a mock-up: [`super::run`] runs against a
//! scratch session with real torrents in it (the live-test harness, which
//! talks to nobody), and this platform's "event loop" is the script below,
//! which opens each window through the same functions the menus call.
//!
//! What it cannot show: the title bar and frame, which the OS draws; native
//! file pickers; and the GPU renderer - this is Slint's software renderer, so
//! anti-aliasing differs slightly from the Skia one the program uses.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{RepaintBufferType, SoftwareRenderer};
use slint::platform::{
    EventLoopProxy, Platform, PointerEventButton, WindowAdapter, WindowEvent, WindowProperties,
};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize, Rgb8Pixel};

use super::{MainWindow, Ui};
use crate::bittorrent::session::live_tests::{Live, folder, make};
use crate::bittorrent::session::AddTorrentSource;
use crate::bittorrent::torrent_create::TorrentVersion;

/// The main window's size: what a first start opens at is too tall for the
/// interesting part to be visible without scrolling through empty rows.
const MAIN: PhysicalSize = PhysicalSize::new(1280, 760);

// --- the platform --------------------------------------------------------------

/// One window, drawn into memory.
struct Canvas {
    window: slint::Window,
    renderer: SoftwareRenderer,
    size: Cell<PhysicalSize>,
    /// The size the window's layout asks for, from its last properties.
    wanted: Cell<Option<PhysicalSize>>,
}

impl WindowAdapter for Canvas {
    fn window(&self) -> &slint::Window {
        &self.window
    }
    fn size(&self) -> PhysicalSize {
        self.size.get()
    }
    fn renderer(&self) -> &dyn slint::platform::Renderer {
        &self.renderer
    }
    fn request_redraw(&self) {}
    fn update_window_properties(&self, properties: WindowProperties<'_>) {
        let c = properties.layout_constraints();
        let mut want = c.preferred;
        if let Some(min) = c.min {
            want.width = want.width.max(min.width);
            want.height = want.height.max(min.height);
        }
        if let Some(max) = c.max {
            want.width = want.width.min(max.width);
            want.height = want.height.min(max.height);
        }
        let want = want.to_physical(1.0);
        self.wanted.set((want.width > 0 && want.height > 0).then_some(want));
    }
}

thread_local! {
    static CANVASES: RefCell<Vec<Rc<Canvas>>> = const { RefCell::new(Vec::new()) };
    static TARGET: RefCell<Option<(slint::Weak<MainWindow>, Rc<Ui>)>> = const { RefCell::new(None) };
}

/// Work posted from other threads with `invoke_from_event_loop`, run by
/// [`pump`].
static POSTED: Mutex<Vec<Box<dyn FnOnce() + Send>>> = Mutex::new(Vec::new());

struct Proxy;

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }
    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), slint::EventLoopError> {
        POSTED.lock().unwrap().push(event);
        Ok(())
    }
}

struct Shots {
    start: Instant,
}

impl Platform for Shots {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let canvas = Rc::new_cyclic(|me: &Weak<Canvas>| Canvas {
            window: slint::Window::new(me.clone() as Weak<dyn WindowAdapter>),
            renderer: SoftwareRenderer::new(),
            size: Cell::new(PhysicalSize::new(800, 600)),
            wanted: Cell::new(None),
        });
        CANVASES.with(|c| c.borrow_mut().push(canvas.clone()));
        Ok(canvas)
    }
    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy))
    }
    /// The script, in place of an event loop: `run` calls this once the
    /// window is built, and returns when it does.
    fn run_event_loop(&self) -> Result<(), slint::PlatformError> {
        script();
        Ok(())
    }
}

/// Called by `run` just before its event loop, under test only.
pub(super) fn attach(window: &MainWindow, ui: &Rc<Ui>) {
    TARGET.with(|t| *t.borrow_mut() = Some((window.as_weak(), ui.clone())));
}

/// Run timers, animations and posted work for `ms` milliseconds - the
/// refresh tick included, which is what fills the list and the details.
fn pump(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        slint::platform::update_timers_and_animations();
        let posted = std::mem::take(&mut *POSTED.lock().unwrap());
        for job in posted {
            job();
        }
        if Instant::now() >= end {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn out_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("images").join("tests")
}

/// Draw `window` at `size` - or, without one, at the size its layout asks
/// for - and write it to `images/tests/<name>.png`.
fn shoot(window: &slint::Window, name: &str, size: Option<PhysicalSize>) {
    let canvas = CANVASES
        .with(|c| c.borrow().iter().find(|c| std::ptr::eq(&c.window, window)).cloned())
        .expect("a window this platform did not make");
    let fixed = size;
    let mut size = PhysicalSize::new(0, 0);
    // A dialog's preferred height depends on its width: text wraps onto more
    // lines when narrower. It was measured at whatever size the canvas had
    // before, so resize, let the layout ask again, and repeat until it settles
    // - or wider fonts (DejaVu, Segoe) push the buttons off the bottom.
    for _ in 0..4 {
        let next = fixed
            .or(canvas.wanted.get())
            .unwrap_or(PhysicalSize::new(640, 480));
        let next = PhysicalSize::new(next.width.clamp(64, 4096), next.height.clamp(64, 4096));
        if next == size {
            break;
        }
        size = next;
        canvas.size.set(size);
        window.dispatch_event(WindowEvent::Resized { size: size.to_logical(1.0) });
        pump(120);
    }

    let (w, h) = (size.width as usize, size.height as usize);
    let mut pixels = vec![Rgb8Pixel::new(0, 0, 0); w * h];
    canvas.renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
    canvas.renderer.render(&mut pixels, w);

    let path = out_dir().join(format!("{name}.png"));
    let file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let mut png = png::Encoder::new(file, size.width, size.height);
    png.set_color(png::ColorType::Rgb);
    png.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    png.write_header().unwrap().write_image_data(&bytes).unwrap();
    println!("wrote {}", path.display());
}

/// Shoot the dialog in `slot`, then close it so the next one is not stacked
/// on it.
fn shoot_slot<T: ComponentHandle>(slot: &RefCell<Option<T>>, name: &str) {
    pump(400);
    let taken = slot.borrow_mut().take();
    let Some(dialog) = taken else {
        panic!("{name}: the dialog did not open");
    };
    shoot(dialog.window(), name, None);
    let _ = dialog.hide();
}

/// A click at `at`, as events handed to Slint - the real mouse is not involved.
fn click(window: &slint::Window, at: LogicalPosition, button: PointerEventButton) {
    window.dispatch_event(WindowEvent::PointerMoved { position: at });
    window.dispatch_event(WindowEvent::PointerPressed { position: at, button });
    window.dispatch_event(WindowEvent::PointerReleased { position: at, button });
}

/// Right-click down a column at `x` until `opened` says a menu came up.
/// Fonts differ per platform, so rows are found rather than assumed.
fn right_click_until(window: &slint::Window, x: f32, ys: std::ops::Range<u32>, opened: impl Fn() -> bool) -> bool {
    ys.step_by(4).any(|y| {
        click(window, LogicalPosition::new(x, y as f32), PointerEventButton::Right);
        pump(30);
        opened()
    })
}

// --- the script ------------------------------------------------------------------

fn script() {
    let (weak, ui) = TARGET.with(|t| t.borrow().clone()).expect("run did not attach");
    let window = weak.upgrade().unwrap();
    std::fs::create_dir_all(out_dir()).unwrap();

    // The list fills on the refresh tick, once a second.
    pump(2500);

    // --- the main window ---
    window.invoke_row_pressed(0, false, false);
    for (theme, name) in [("light", "main-light"), ("dark", "main-dark")] {
        window.set_theme_id(theme.into());
        window.set_current_tab(0);
        pump(1200);
        shoot(window.window(), name, Some(MAIN));
    }
    // Issue #50: the selected row on an orange selection, its text plain,
    // outlined, shadowed and both - read from the settings on the next tick.
    ui.cfg.set("ui.state_color.selection", &"#e8740c");
    for theme in ["light", "dark"] {
        window.set_theme_id(theme.into());
        for (outline, shadow, name) in
            [(false, false, "plain"), (true, false, "outline"), (false, true, "shadow"), (true, true, "both")]
        {
            ui.cfg.set("ui.selected_text_outline", &outline);
            ui.cfg.set("ui.selected_text_shadow", &shadow);
            pump(1200);
            shoot(window.window(), &format!("main-selected-{name}-{theme}"), Some(MAIN));
        }
    }
    ui.cfg.set("ui.state_color.selection", &"");
    ui.cfg.set("ui.selected_text_outline", &false);
    ui.cfg.set("ui.selected_text_shadow", &false);

    window.set_theme_id("light".into());
    for (tab, name) in [(1, "main-details-files"), (2, "main-details-peers"), (3, "main-details-trackers")] {
        window.set_current_tab(tab);
        pump(1200);
        shoot(window.window(), name, Some(MAIN));
    }
    // Issue #40: a file's priority menu, from a right-click on it. The first
    // rows may be folders, which have none, so keep going until one opens.
    window.set_current_tab(1);
    pump(1200);
    window.set_file_menu_index(-1);
    let w = window.clone_strong();
    assert!(
        right_click_until(window.window(), 150.0, 500..740, || w.get_file_menu_index() >= 0),
        "no file in the Files tab took the right-click"
    );
    shoot(window.window(), "main-files-priority-menu", Some(MAIN));
    click(window.window(), LogicalPosition::new(5.0, (MAIN.height - 5) as f32), PointerEventButton::Left);
    pump(200);

    window.set_current_tab(0);
    for (menu, name) in [(1, "menu-file"), (2, "menu-view"), (3, "menu-help"), (4, "menu-plugins")] {
        window.set_open_menu(menu);
        pump(200);
        shoot(window.window(), name, Some(MAIN));
    }
    window.set_open_menu(0);

    // A right-click on the first row, as an event handed to Slint - the real
    // mouse is not involved. The row is found by trying heights down the
    // list: a right-click on a row selects it, so with nothing selected, the
    // first height that selects something is on a row.
    ui.selected.borrow_mut().clear();
    let row_y = (60..400).step_by(4).find(|&y| {
        let at = LogicalPosition::new(300.0, y as f32);
        window.window().dispatch_event(WindowEvent::PointerMoved { position: at });
        window.window().dispatch_event(WindowEvent::PointerPressed {
            position: at,
            button: PointerEventButton::Right,
        });
        window.window().dispatch_event(WindowEvent::PointerReleased {
            position: at,
            button: PointerEventButton::Right,
        });
        pump(30);
        !ui.selected.borrow().is_empty()
    });
    assert!(row_y.is_some(), "no row took the right-click");
    shoot(window.window(), "main-context-menu", Some(MAIN));
    // Any click elsewhere closes it.
    let away = LogicalPosition::new(5.0, (MAIN.height - 5) as f32);
    window.window().dispatch_event(WindowEvent::PointerMoved { position: away });
    window.window().dispatch_event(WindowEvent::PointerPressed { position: away, button: PointerEventButton::Left });
    window.window().dispatch_event(WindowEvent::PointerReleased { position: away, button: PointerEventButton::Left });
    window.invoke_row_pressed(0, false, false);
    pump(300);

    // Column order: Status moved to the front, then the header's menu - from a
    // right-click on the Name column, wherever it now is.
    window.invoke_column_move_to(4, 0);
    pump(300);
    click(window.window(), LogicalPosition::new(300.0, 82.0), PointerEventButton::Right);
    pump(200);
    shoot(window.window(), "main-header-menu", Some(MAIN));
    click(window.window(), LogicalPosition::new(5.0, (MAIN.height - 5) as f32), PointerEventButton::Left);
    window.invoke_column_move_to(-1, 0);
    pump(200);

    // The same by dragging: Name's header pressed and let go over Status.
    let w = window.window();
    w.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(60.0, 82.0) });
    w.dispatch_event(WindowEvent::PointerPressed { position: LogicalPosition::new(60.0, 82.0), button: PointerEventButton::Left });
    for x in (80..=600).step_by(40) {
        w.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x as f32, 82.0) });
        pump(10);
    }
    // Mid-drag: the caption follows the mouse and a line shows where it lands.
    shoot(window.window(), "main-column-drag", Some(MAIN));
    w.dispatch_event(WindowEvent::PointerReleased { position: LogicalPosition::new(600.0, 82.0), button: PointerEventButton::Left });
    assert!(window.global::<super::Cols>().get_drop_x() < 0.0, "the drop line stayed after letting go");
    pump(200);
    let order: Vec<i32> = slint::Model::iter(&window.global::<super::Cols>().get_order()).collect();
    assert_ne!(order.first(), Some(&0), "dragging the Name header did not move it: {order:?}");
    window.invoke_column_move_to(-1, 0);
    pump(200);
    // A click without a drag still sorts: "#", queue order, which is the order
    // the list is in anyway.
    click(window.window(), LogicalPosition::new(280.0, 82.0), PointerEventButton::Left);
    pump(200);
    assert_eq!(window.get_sort_column(), 1, "a click on the # header did not sort");
    window.invoke_row_pressed(0, false, false);
    pump(300);

    // --- dialogs, through the functions the menus call ---
    window.invoke_action("add-magnet".into());
    shoot_slot(&ui.magnet_dialog, "add-magnet");

    let source = folder(&std::env::temp_dir().join(format!("nt-shots-add-{}", std::process::id())));
    ui.pending.borrow_mut().push(AddTorrentSource::TorrentFileBytes(make(&source, TorrentVersion::Hybrid)));
    super::show_next_pending(&ui);
    pump(400);
    let add = ui.torrent_dialog.borrow_mut().take().expect("add-torrent: the dialog did not open");
    shoot(add.window(), "add-torrent", None);
    // Issue #40: the priority menu, from a right-click on the first file.
    add.set_prio_y(-1.0);
    let a = add.clone_strong();
    assert!(
        right_click_until(add.window(), 300.0, 150..500, || a.get_prio_y() >= 0.0),
        "no file in the Add dialog took the right-click"
    );
    shoot(add.window(), "add-torrent-priority-menu", None);
    let _ = add.hide();
    let _ = std::fs::remove_dir_all(&source);

    let hash = ui.rows.borrow()[0].info_hash.clone();
    super::open_rename(&ui, &hash);
    shoot_slot(&ui.rename_dialog, "rename");
    super::ask_keep_rename(&ui, &hash, "Old name", "Permission denied (os error 13)");
    shoot_slot(&ui.rename_prompt, "rename-folder-failed");

    super::ask_restart(&ui, "cpu");
    shoot_slot(&ui.restart_prompt, "restart-renderer");

    super::open_remove_prompt(&ui, None);
    shoot_slot(&ui.remove_dialog, "remove");

    window.invoke_action("preferences".into());
    pump(400);
    let prefs = ui.prefs_dialog.borrow_mut().take().expect("preferences did not open");
    for tab in 0..10 {
        prefs.set_current_tab(tab);
        pump(200);
        shoot(prefs.window(), &format!("preferences-{:02}", tab + 1), None);
    }
    // The colour chooser, from the Downloading swatch on the General tab.
    // Shot again first, for the window to take this tab's height - a popup is
    // kept inside the window, and the last tab's is shorter.
    prefs.set_current_tab(0);
    pump(200);
    shoot(prefs.window(), "preferences-01", None);
    click(prefs.window(), LogicalPosition::new(266.0, 414.0), PointerEventButton::Left);
    pump(200);
    shoot(prefs.window(), "preferences-color-chooser", None);
    // A swatch in the chooser fills in its code: the top-left one, dark red.
    click(prefs.window(), LogicalPosition::new(264.0, 444.0), PointerEventButton::Left);
    pump(200);
    let picked = slint::Model::row_data(&prefs.get_state_color_texts(), 0).unwrap_or_default();
    assert_eq!(picked, "#800000", "picking a colour did not fill in its code");
    shoot(prefs.window(), "preferences-color-picked", None);
    // Typed into the Seeding field: only "#" and hex digits get in.
    click(prefs.window(), LogicalPosition::new(345.0, 456.0), PointerEventButton::Left);
    pump(100);
    for ch in "zz12AB#34gg56".chars() {
        let text: slint::SharedString = ch.to_string().into();
        prefs.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        prefs.window().dispatch_event(WindowEvent::KeyReleased { text });
    }
    pump(100);
    let typed = slint::Model::row_data(&prefs.get_state_color_texts(), 1).unwrap_or_default();
    assert_eq!(typed, "#12ab34", "the colour field let something other than # and hex digits in");
    // A paste - several characters in one go - of a colour in another
    // spelling replaces what is there.
    let pasted: slint::SharedString = "rgb(163, 113, 247)".into();
    prefs.window().dispatch_event(WindowEvent::KeyPressed { text: pasted.clone() });
    prefs.window().dispatch_event(WindowEvent::KeyReleased { text: pasted });
    pump(100);
    let after = slint::Model::row_data(&prefs.get_state_color_texts(), 1).unwrap_or_default();
    assert_eq!(after, "#a371f7", "a pasted colour did not replace the field");
    // Issue #50: the example rows follow what is set, before Ok - an orange
    // selection with its text outlined and shadowed.
    let mut texts: Vec<slint::SharedString> = slint::Model::iter(&prefs.get_state_color_texts()).collect();
    texts[7] = "#e8740c".into();
    prefs.set_state_color_texts(slint::ModelRc::new(slint::VecModel::from(texts)));
    prefs.set_selected_outline(true);
    prefs.set_selected_shadow(true);
    pump(200);
    shoot(prefs.window(), "preferences-selection-example", None);
    let _ = prefs.hide();

    window.invoke_action("about".into());
    shoot_slot(&ui.about_dialog, "about");
    window.invoke_action("cli-help".into());
    shoot_slot(&ui.cli_help_dialog, "cli-help");
    window.invoke_action("create".into());
    shoot_slot(&ui.create_dialog, "create-torrent");
    super::open_update(
        &ui,
        &crate::updatechecker::UpdateInfo {
            version: String::from("9.9.9"),
            url: String::from("https://example.invalid/release"),
        },
    );
    shoot_slot(&ui.update_dialog, "update-available");
    super::open_db_prompt(&ui);
    shoot_slot(&ui.db_prompt, "database-encryption");
    super::ask_on_close(&window, &ui);
    shoot_slot(&ui.close_prompt, "close-prompt");
}

// --- the test --------------------------------------------------------------------

#[test]
#[ignore = "writes images/tests/*.png; run with: cargo test window_screenshots -- --ignored"]
fn window_screenshots() {
    slint::platform::set_platform(Box::new(Shots { start: Instant::now() }))
        .expect("another Slint platform is already set in this test process");

    // A seeding multi-file torrent, a single-file one, and one stopped with
    // nothing downloaded, so the list shows more than one state.
    let mut live = Live::start("shots");
    let photos = folder(&live.data().join("Holiday Photos 2026"));
    live.seed(&photos, TorrentVersion::V1);
    let single = live.data().join("ubuntu-26.04-desktop-amd64.iso");
    std::fs::write(&single, vec![7u8; 300_000]).unwrap();
    live.seed(&single, TorrentVersion::Hybrid);
    let elsewhere = live.root.join("source");
    let pending = folder(&elsewhere.join("Open Movie Project"));
    let empty = live.root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    live.add(make(&pending, TorrentVersion::V2), &empty, false);

    let db = live.db.clone();
    let cfg = std::sync::Arc::new(crate::core::configuration::Configuration::new(db.clone()));
    // No update check reaching out from inside a test.
    cfg.set("update_checks.enabled", &false);
    // Asked on a first start, and modal: left to itself it blocks the main
    // window's input from 600 ms in. It is shot on its own below.
    cfg.set("database.encryption_prompted", &true);
    let env = std::sync::Arc::new(crate::core::environment::Environment::at(live.root.join("profile")));
    let session = std::sync::Arc::new(live.session.take().unwrap());
    let ctx = crate::AppContext {
        translator: crate::ui::translator::Translator::load(&env.get_lang_path(), "en-US"),
        env,
        db,
        cfg,
        session: session.clone(),
        ipc: None,
        args: Vec::new(),
        update_slot: Default::default(),
        geoip: crate::core::geoip::GeoIp::new(),
        web: None,
    };
    super::run(ctx).expect("the UI did not run");
    session.stop();
}
