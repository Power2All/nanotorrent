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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{RepaintBufferType, SoftwareRenderer};
use slint::platform::{
    EventLoopProxy, Platform, PointerEventButton, WindowAdapter, WindowEvent, WindowProperties,
};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize, Rgb8Pixel};

use super::{MainWindow, Row, Ui};
use crate::bittorrent::session::live_tests::{Live, folder, make, slow_peer};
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

/// What `run` hands the script: the main window, its `Ui`, and its list's model.
type Target = (slint::Weak<MainWindow>, Rc<Ui>, Rc<slint::VecModel<Row>>);

thread_local! {
    /// Weak, as a real backend's are: a window goes when its component does.
    /// Kept alive here, a dropped dialog's pending layout pass would find its
    /// window still there and its component gone, and panic inside Slint.
    static CANVASES: RefCell<Vec<Weak<Canvas>>> = const { RefCell::new(Vec::new()) };
    static TARGET: RefCell<Option<Target>> = const { RefCell::new(None) };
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
    /// What runs in place of the event loop - taken by the one run there is.
    script: RefCell<Option<Box<dyn FnOnce()>>>,
    /// Whether `set_platform` has asked for a proxy yet - it asks first.
    asked: Cell<bool>,
}

/// `set_platform` keeps one event-loop proxy for the whole process and fails
/// if a second is offered, while each test thread installs a platform of its
/// own. Every `Proxy` feeds the same [`POSTED`], so the first serves them all;
/// later requests - `spawn_local` asks per call - are answered as usual.
static PROXY_GIVEN: AtomicBool = AtomicBool::new(false);

impl Platform for Shots {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let canvas = Rc::new_cyclic(|me: &Weak<Canvas>| Canvas {
            window: slint::Window::new(me.clone() as Weak<dyn WindowAdapter>),
            renderer: SoftwareRenderer::new(),
            size: Cell::new(PhysicalSize::new(800, 600)),
            wanted: Cell::new(None),
        });
        CANVASES.with(|c| {
            let mut c = c.borrow_mut();
            c.retain(|w| w.strong_count() > 0);
            c.push(Rc::downgrade(&canvas));
        });
        Ok(canvas)
    }
    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        if !self.asked.replace(true) && PROXY_GIVEN.swap(true, Ordering::SeqCst) {
            return None;
        }
        Some(Box::new(Proxy))
    }
    /// The script, in place of an event loop: `run` calls this once the
    /// window is built, and returns when it does.
    fn run_event_loop(&self) -> Result<(), slint::PlatformError> {
        if let Some(script) = self.script.borrow_mut().take() {
            script();
        }
        Ok(())
    }
}

/// Called by `run` just before its event loop, under test only.
pub(super) fn attach(window: &MainWindow, ui: &Rc<Ui>, model: &Rc<slint::VecModel<Row>>) {
    TARGET.with(|t| *t.borrow_mut() = Some((window.as_weak(), ui.clone(), model.clone())));
}

/// The window `run` attached, its `Ui`, and the model behind its list.
pub(super) fn target() -> (MainWindow, Rc<Ui>, Rc<slint::VecModel<Row>>) {
    let (weak, ui, model) = TARGET.with(|t| t.borrow().clone()).expect("run did not attach");
    (weak.upgrade().unwrap(), ui, model)
}

/// Run timers, animations and posted work for `ms` milliseconds - the
/// refresh tick included, which is what fills the list and the details.
pub(super) fn pump(ms: u64) {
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
        .with(|c| c.borrow().iter().filter_map(Weak::upgrade).find(|c| std::ptr::eq(&c.window, window)))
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

/// Open the torrent list's context menu with a right-click on the first row.
/// The row is found by trying heights down the list: a right-click on a row
/// selects it, so with nothing selected, the first height that selects
/// something is on a row.
fn right_click_row(window: &MainWindow, ui: &Ui) {
    ui.selected.borrow_mut().clear();
    let row_y = (60..400).step_by(4).find(|&y| {
        click(window.window(), LogicalPosition::new(300.0, y as f32), PointerEventButton::Right);
        pump(30);
        !ui.selected.borrow().is_empty()
    });
    assert!(row_y.is_some(), "no row took the right-click");
}

/// A click at `at`, as events handed to Slint - the real mouse is not involved.
pub(super) fn click(window: &slint::Window, at: LogicalPosition, button: PointerEventButton) {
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
    let (window, ui, _) = target();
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
    // Narrower than the columns and shorter than the rows: both scrollbars,
    // the vertical one at the window's edge without scrolling right first.
    shoot(window.window(), "main-narrow", Some(PhysicalSize::new(720, 460)));
    // Scrolled sideways over the rows: the header has to follow the rows.
    window.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(300.0, 110.0),
        delta_x: -400.0,
        delta_y: 0.0,
    });
    pump(300);
    shoot(window.window(), "main-narrow-scrolled", Some(PhysicalSize::new(720, 460)));
    window.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(300.0, 110.0),
        delta_x: 4000.0,
        delta_y: 0.0,
    });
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
        if tab == 2 {
            // The downloading peer, with every column filled in: it has had
            // something from us, and is part of the way.
            let ready = || {
                slint::Model::iter(&window.get_detail_peers()).any(|p| {
                    !p.client.is_empty() && p.uploaded != "0 bytes" && p.progress.ends_with('%') && p.progress != "100.0%"
                })
            };
            let start = Instant::now();
            while !ready() && start.elapsed() < Duration::from_secs(60) {
                pump(500);
            }
            let rows: Vec<_> = slint::Model::iter(&window.get_detail_peers()).collect();
            assert!(ready(), "no peer row with its client, upload and progress: {rows:?}");
            assert!(rows.iter().all(|p| p.connection == "TCP" && p.addr.starts_with("127.0.0.1:")), "{rows:?}");
            // Issue #56: sorted by Downloaded, so the header shows its arrow.
            window.invoke_peers_sort(3);
            assert_eq!(window.get_peers_sort_column(), 3);
            pump(300);
        }
        shoot(window.window(), name, Some(MAIN));
        if tab == 2 {
            // A double-click puts the default order back.
            window.invoke_peers_sort(-1);
            assert_eq!(window.get_peers_sort_column(), -1);
        }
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
    right_click_row(&window, &ui);
    shoot(window.window(), "main-context-menu", Some(MAIN));
    // Any click elsewhere closes it.
    click(window.window(), LogicalPosition::new(5.0, (MAIN.height - 5) as f32), PointerEventButton::Left);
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
    // A plugin install, round trip: fetched on a thread of its own, the
    // answer back on this one. Refused at once on the loopback discard port,
    // so nothing leaves the machine.
    prefs.set_current_tab(5);
    prefs.invoke_install_plugin_url("https://127.0.0.1:9/a.lua".into());
    assert!(prefs.get_plugin_install_busy(), "an install did not start");
    let until = Instant::now() + Duration::from_secs(20);
    while prefs.get_plugin_install_busy() && Instant::now() < until {
        pump(50);
    }
    let status = prefs.get_plugin_install_status().to_string();
    assert!(!prefs.get_plugin_install_busy(), "the install never came back");
    assert!(status.starts_with("Could not install:"), "{status}");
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

    // The Search window, with results as an engine plugin would hand them
    // in - one with no size and no date, as sites often leave out.
    super::searchwindow::open(&ui);
    let hit = |name: &str, size: i64, seeds: i64, leechers: i64, pub_date: i64| crate::plugins::search::Hit {
        engine: String::from("search"),
        engine_title: String::from("Torrent search"),
        name: name.to_owned(),
        link: String::from("magnet:?xt=urn:btih:0000000000000000000000000000000000000000"),
        size,
        seeds,
        leechers,
        desc_link: String::from("https://example.invalid/t/1"),
        pub_date,
    };
    let search = super::searchwindow::show_hits(vec![
        hit("Open Movie Project 2026 1080p", 4_812_000_000, 412, 38, 1_765_000_000),
        hit("ubuntu-26.04-desktop-amd64.iso", 6_100_000_000, 2_311, 104, 1_776_000_000),
        hit("Holiday Photos 2026", -1, 3, 0, 0),
    ])
    .expect("the Search window did not open");
    pump(300);
    shoot(search.window(), "search", Some(PhysicalSize::new(980, 420)));
    let _ = search.hide();

    // Importing from another client: the question, then the progress window
    // part-way and at the end - as the worker would leave it, without one.
    use crate::core::migrate::Source;
    super::ask_migrate(&window, &ui, Source::QBittorrent, std::env::temp_dir());
    shoot_slot(&ui.pico_dialog, "migrate-ask");
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress = super::migrate_progress(&ui, Source::QBittorrent, cancel)
        .and_then(|p| p.upgrade())
        .expect("the progress window did not open");
    {
        let tr = ui.tr.borrow();
        progress.set_indeterminate(false);
        progress.set_current(tr.i18n("migrate_adding").into());
        progress.set_counts("12 / 40".into());
        progress.set_fraction(0.3);
        pump(300);
        shoot(progress.window(), "migrate-progress", None);
        progress.set_finished(true);
        progress.set_summary(tr.i18n_args("pico_import_done", &["38", "2"]).into());
    }
    shoot_slot(&ui.migrate_dialog, "migrate-done");

    plugin_surfaces(&window, &ui);
    // Held until here: its bar animates, and a component dropped with an
    // update pending panics in this platform's next layout pass.
    drop(progress);
}

/// A plugin as an author would write it, declaring every surface it can add
/// to the main window and a window of its own.
const SHOT_PLUGIN: &str = r#"-- permissions: read, ui
ui_icon("M2 3h12v2H2zM2 7h12v2H2zM2 11h8v2H2z")
ui_window("Feeds")
ui_input("Feed address")
ui_buttons({ { id = "add", label = "Add feed" }, { id = "check", label = "Check now" } })
ui_rows({
    { id = "1", title = "Open Movie Project", subtitle = "2 new episodes" },
    { id = "2", title = "Linux ISOs", subtitle = "Up to date", selected = true },
})
ui_status("Checked 2 feeds, 2 new")
ui_menu("Feeds", { { id = "check", label = "Check feeds now" }, { id = "open", label = "Show feeds" } })
ui_torrent_menu({ { id = "nas", label = "Send to NAS" } })
ui_file_menu({ { id = "play", label = "Play in VLC" } })
ui_status_bar("Feeds: 2 new")
ui_details_tab("Feed")
ui_column("Feed")

function on_session_start()
    local values = {}
    for _, t in ipairs(torrents()) do
        values[t.hash] = "Linux ISOs"
    end
    ui_column_values(values)
end

function on_details(hash)
    ui_details(hash, { { label = "Feed", value = "Linux ISOs" }, { label = "Found", value = "2026-12-20" } })
end
"#;

/// Everything a plugin can add to the main window, and its own window: a real
/// plugin, loaded by the real host, declaring each from its top level.
fn plugin_surfaces(window: &MainWindow, ui: &Rc<Ui>) {
    let dir = crate::plugins::plugin_dir(&ui.env);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("feeds.lua"), SHOT_PLUGIN).unwrap();
    ui.cfg.set(crate::plugins::ENABLED_KEY, &true);
    crate::plugins::grant(&ui.cfg, "feeds", &crate::plugins::declared(SHOT_PLUGIN).0);
    crate::plugins::reload(ui.session.clone(), ui.cfg.clone(), ui.env.clone());
    let until = Instant::now() + Duration::from_secs(10);
    while crate::plugins::ui::status_bar_text().is_empty() && Instant::now() < until {
        pump(100);
    }
    assert!(!crate::plugins::ui::status_bar_text().is_empty(), "the plugin did not load");

    // Its column and status-bar line, on the next refresh tick.
    window.set_current_tab(0);
    window.invoke_row_pressed(0, false, false);
    pump(2500);
    // It is added at the end, past the window's edge: moved up beside Name,
    // as someone would drag it, for the picture.
    window.invoke_column_move_to(super::PLUGIN_COLUMN, 1);
    pump(300);
    shoot(window.window(), "plugin-main", Some(MAIN));
    window.invoke_column_move_to(-1, 0);

    // Its dropdown in the menu bar: clicked along the bar until one opens.
    let opened = (60..900).step_by(8).any(|x| {
        click(window.window(), LogicalPosition::new(x as f32, 12.0), PointerEventButton::Left);
        pump(30);
        let open = window.get_open_menu();
        if open != 4 {
            window.set_open_menu(0);
        }
        open == 4
    });
    assert!(opened, "the plugin's menu did not open");
    pump(200);
    shoot(window.window(), "plugin-menu", Some(MAIN));
    window.set_open_menu(0);

    // Its item on the torrent list's context menu.
    right_click_row(window, ui);
    shoot(window.window(), "plugin-context-menu", Some(MAIN));
    click(window.window(), LogicalPosition::new(5.0, (MAIN.height - 5) as f32), PointerEventButton::Left);
    window.invoke_row_pressed(0, false, false);

    // Its section on the details panel's Plugins tab - asked of the plugin
    // when the tab is shown, and drawn on the tick after it answers.
    window.set_current_tab(4);
    pump(2500);
    shoot(window.window(), "plugin-details", Some(MAIN));

    // Its item on a file's context menu.
    window.set_current_tab(1);
    pump(1200);
    window.set_file_menu_index(-1);
    let w = window.clone_strong();
    assert!(
        right_click_until(window.window(), 150.0, 500..740, || w.get_file_menu_index() >= 0),
        "no file in the Files tab took the right-click"
    );
    shoot(window.window(), "plugin-file-menu", Some(MAIN));
    click(window.window(), LogicalPosition::new(5.0, (MAIN.height - 5) as f32), PointerEventButton::Left);
    window.set_current_tab(0);
    pump(200);

    // Its own window.
    super::pluginwindow::open("feeds");
    pump(400);
    let own = super::pluginwindow::opened("feeds").expect("the plugin's window did not open");
    shoot(own.window(), "plugin-window", None);
    let _ = own.hide();

    // Its row in Preferences, approved, with what it may do.
    window.invoke_action("preferences".into());
    pump(400);
    let prefs = ui.prefs_dialog.borrow_mut().take().expect("preferences did not open");
    prefs.set_current_tab(5);
    pump(300);
    shoot(prefs.window(), "plugin-preferences", None);
    let _ = prefs.hide();
    drop(prefs);

    // The shipped search plugin: its Configure form, a gear after the index
    // that has settings of its own, and that index's form. Beside it a
    // torznab.lua such as a 0.5.0 profile still has, which Preferences warns
    // about.
    let search = include_str!("../../docs/plugins/search.lua");
    // An older copy than this build carries, as a profile that had a
    // previous version would: Preferences offers the newer one.
    std::fs::write(dir.join("search.lua"), search.replacen("-- version: ", "-- version: 0.", 1)).unwrap();
    std::fs::write(dir.join("search_translations.json"), include_str!("../../docs/plugins/search_translations.json")).unwrap();
    std::fs::write(dir.join("torznab.lua"), "-- permissions:\n").unwrap();
    crate::plugins::grant(&ui.cfg, "search", &crate::plugins::declared(search).0);
    crate::plugins::reload(ui.session.clone(), ui.cfg.clone(), ui.env.clone());
    let until = Instant::now() + Duration::from_secs(10);
    while !crate::plugins::ui::configurable("search") && Instant::now() < until {
        pump(100);
    }
    assert!(crate::plugins::ui::configurable("search"), "the search plugin did not load");
    crate::plugins::ui::post(crate::plugins::ui::UiEvent::Configure { plugin: "search".into() });
    pump(800);
    let own = super::pluginwindow::opened("search").expect("Configure did not open the search plugin's form");
    shoot(own.window(), "plugin-search-configure", None);
    own.invoke_form_configure("torznab".into());
    pump(800);
    shoot(own.window(), "plugin-search-torznab", None);
    own.invoke_form_cancelled();
    pump(500);
    own.invoke_form_cancelled();
    pump(500);
    assert!(!own.window().is_visible(), "a window that was only a form stayed up without it");

    window.invoke_action("preferences".into());
    pump(400);
    let prefs = ui.prefs_dialog.borrow_mut().take().expect("preferences did not open");
    prefs.set_current_tab(5);
    pump(300);
    shoot(prefs.window(), "plugin-preferences-search", None);
    let _ = prefs.hide();

    // Stopped before the session is: its last handler runs now, not into a
    // session that has gone.
    ui.cfg.set(crate::plugins::ENABLED_KEY, &false);
    crate::plugins::reload(ui.session.clone(), ui.cfg.clone(), ui.env.clone());
    pump(500);
}

// --- running the program ----------------------------------------------------------

/// Held for the whole of a UI test: they share [`POSTED`], the clipboard, the
/// plugin host and the other process-wide state the program keeps.
static UI: Mutex<()> = Mutex::new(());

/// Run the real program against `live`'s session, with `script` in place of
/// its event loop, on this thread's own in-memory platform.
pub(super) fn run_scripted(live: &mut Live, script: impl FnOnce() + 'static) {
    let _one_at_a_time = UI.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // The program starts the plugin host, which is one per process: the
    // plugin tests' lock, so none of them starts or clears a host under this
    // one, and none finds this one still running after it.
    let _plugins = crate::plugins::testing::exclusive();
    POSTED.lock().unwrap().clear();
    slint::platform::set_platform(Box::new(Shots {
        start: Instant::now(),
        script: RefCell::new(Some(Box::new(script))),
        asked: Cell::new(false),
    }))
    .expect("another Slint platform is already set on this test thread");

    let db = live.db.clone();
    let cfg = std::sync::Arc::new(crate::core::configuration::Configuration::new(db.clone()));
    // No update check reaching out from inside a test.
    cfg.set("update_checks.enabled", &false);
    // Asked on a first start, and modal: left to itself it blocks the main
    // window's input from 600 ms in. It is shot on its own below.
    cfg.set("database.encryption_prompted", &true);
    let env = std::sync::Arc::new(crate::core::environment::Environment::at(live.root.join("profile")));
    let session = live.session.take().unwrap();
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
    let cfg = ctx.cfg.clone();
    let env = ctx.env.clone();
    super::run(ctx).expect("the UI did not run");
    // Whatever the script left switched on, off - and gone before the lock is
    // let go.
    cfg.set(crate::plugins::ENABLED_KEY, &false);
    crate::plugins::reload(session.clone(), cfg, env);
    let until = Instant::now() + Duration::from_secs(30);
    while crate::plugins::testing::running() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    session.stop();
}

// --- the test --------------------------------------------------------------------

#[test]
#[ignore = "writes images/tests/*.png; run with: cargo test window_screenshots -- --ignored"]
fn window_screenshots() {
    // A seeding multi-file torrent, a single-file one, and one stopped with
    // nothing downloaded, so the list shows more than one state.
    let mut live = Live::start("shots");
    let photos = folder(&live.data().join("Holiday Photos 2026"));
    // Through a tracker, to a slow downloader, so the Peers tab has a real peer.
    let (_, _tracker, _peer) = slow_peer("shots-peer", &live, &photos);
    let single = live.data().join("ubuntu-26.04-desktop-amd64.iso");
    std::fs::write(&single, vec![7u8; 300_000]).unwrap();
    live.seed(&single, TorrentVersion::Hybrid);
    let elsewhere = live.root.join("source");
    let pending = folder(&elsewhere.join("Open Movie Project"));
    let empty = live.root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    live.add(make(&pending, TorrentVersion::V2), &empty, false);

    run_scripted(&mut live, script);
}
