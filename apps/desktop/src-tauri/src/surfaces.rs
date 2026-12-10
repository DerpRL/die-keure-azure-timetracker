//! The three windows ("surfaces") of the single React bundle, which renders by window label:
//!
//! - `main`: the overview and settings window. Hidden at launch; closing it hides it.
//! - `panel`: the tray panel (1.x's menu-bar popover). Hidden until the tray icon, the shortcut or
//!   the engine shows it; anchored to the tray icon on every show; hides when it loses focus.
//! - `mini`: an optional always-on-top elapsed-time window, created on demand (mainly for Windows,
//!   whose tray cannot show text).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{
    AppHandle, Emitter, Manager, Monitor, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Window,
    WindowEvent,
};
#[cfg(target_os = "macos")]
use tauri::{LogicalPosition, LogicalSize};
#[cfg(not(target_os = "macos"))]
use tauri::{PhysicalPosition, PhysicalSize};
#[cfg(not(target_os = "macos"))]
use tauri_plugin_positioner::{Position as Anchor, WindowExt as _};
use tauri_plugin_window_state::{AppHandleExt as _, StateFlags};

use crate::native;
use crate::shell::{
    HideReason, MINI_CLOSED_EVENT, NAVIGATE_EVENT, PANEL_HIDDEN_EVENT, PANEL_SHOWN_EVENT,
    PanelHidden, PanelShown, ShellError, lock,
};
use crate::tray::{self, PxRect};

pub const MAIN: &str = "main";
pub const PANEL: &str = "panel";
pub const MINI: &str = "mini";

/// Logical size of the mini timer window.
const MINI_SIZE: (f64, f64) = (260.0, 72.0);
/// Logical distance of the mini timer from the work-area corner.
const MINI_MARGIN: f64 = 16.0;

#[cfg(not(target_os = "macos"))]
const TRAY_ANCHOR: Anchor = Anchor::TrayCenter;
/// Logical gap between the tray icon and the panel (macOS popover distance, Windows 11 flyout
/// margin), also kept from the work-area edge on the tray side.
#[cfg(target_os = "macos")]
const PANEL_GAP: f64 = 6.0;
#[cfg(not(target_os = "macos"))]
const PANEL_GAP: f64 = 12.0;
/// Logical distance the panel keeps from the left and right work-area edges.
const PANEL_MARGIN: f64 = 8.0;

/// Logical size of the main window when `tauri.conf.json` has none.
const MAIN_FALLBACK_SIZE: (f64, f64) = (1200.0, 820.0);
/// How far the main window's content may exceed a work area and still count as fitting it, in
/// points (pixels on Windows): rounding, and window borders that reach past the work area.
const MAIN_FRAME_SLACK: f64 = 16.0;

/// A tray click right after the panel hid itself on losing focus is the click that took the
/// focus away (Windows moves focus to the taskbar on mouse down): it closes, not reopens.
const CLICK_AFTER_BLUR: Duration = Duration::from_millis(400);
/// Windows reports a double click as click, double click, click; the trailing click is ignored.
#[cfg(windows)]
const CLICK_AFTER_DOUBLE_CLICK: Duration = Duration::from_millis(600);
/// macOS may refuse to activate the app when nothing the user did asked for it (an engine
/// prompt with `focus: true`); the panel then resigns key right after showing. A blur this soon
/// after a show leaves the panel open without focus instead of hiding it at once.
const BLUR_GRACE_AFTER_SHOW: Duration = Duration::from_millis(300);

#[derive(Default)]
pub struct PanelState {
    flags: Mutex<PanelFlags>,
}

#[derive(Default)]
struct PanelFlags {
    shown_at: Option<Instant>,
    hidden_by_blur_at: Option<Instant>,
    #[cfg(windows)]
    double_click_at: Option<Instant>,
}

/// One-time window setup after the windows from `tauri.conf.json` exist.
///
/// The window-state plugin has asked for the main window's saved frame by now. Where the change
/// is synchronous (Windows) it is checked here; on macOS tao applies it later, and the
/// `Resized` / `Moved` events in [`on_window_event`] check it then.
pub fn prepare(app: &AppHandle) -> Result<(), ShellError> {
    native::float_on_all_spaces(&window(app, PANEL)?)?;
    fit_main_or_log(app);
    Ok(())
}

pub fn show_panel(app: &AppHandle, focus: bool) -> Result<(), ShellError> {
    let panel = window(app, PANEL)?;
    if panel.is_visible()? {
        if focus {
            panel.set_focus()?;
        }
        return Ok(());
    }
    anchor_panel(app, &panel);
    {
        // Before showing: the focus events of this show may be handled on the main thread
        // before this function returns.
        let state = app.state::<PanelState>();
        let mut flags = lock(&state.flags);
        flags.shown_at = Some(Instant::now());
        flags.hidden_by_blur_at = None;
    }
    if focus {
        panel.show()?;
        panel.set_focus()?;
    } else {
        native::show_without_focus(&panel, true)?;
    }
    #[cfg(debug_assertions)]
    crate::debug::trace(|| format!("panel shown (focus {focus})"));
    app.emit(PANEL_SHOWN_EVENT, PanelShown { focused: focus })?;
    Ok(())
}

/// The panel lost focus: hide it, unless the focus never really arrived (see
/// [`BLUR_GRACE_AFTER_SHOW`]).
fn panel_blurred(app: &AppHandle) -> Result<(), ShellError> {
    let just_shown = lock(&app.state::<PanelState>().flags)
        .shown_at
        .is_some_and(|at| at.elapsed() < BLUR_GRACE_AFTER_SHOW);
    if just_shown {
        #[cfg(debug_assertions)]
        crate::debug::trace(|| "panel blur right after showing: kept open".to_string());
        return Ok(());
    }
    hide_panel_because(app, HideReason::Blur)
}

pub fn hide_panel(app: &AppHandle) -> Result<(), ShellError> {
    hide_panel_because(app, HideReason::Request)
}

pub fn toggle_panel(app: &AppHandle) -> Result<(), ShellError> {
    if window(app, PANEL)?.is_visible()? { hide_panel(app) } else { show_panel(app, true) }
}

fn hide_panel_because(app: &AppHandle, reason: HideReason) -> Result<(), ShellError> {
    let panel = window(app, PANEL)?;
    if !panel.is_visible()? {
        return Ok(());
    }
    panel.hide()?;
    #[cfg(debug_assertions)]
    crate::debug::trace(|| format!("panel hidden ({reason:?})"));
    if reason == HideReason::Blur {
        lock(&app.state::<PanelState>().flags).hidden_by_blur_at = Some(Instant::now());
    }
    app.emit(PANEL_HIDDEN_EVENT, PanelHidden { reason })?;
    Ok(())
}

/// Left click on the tray icon (button released).
pub fn tray_clicked(app: &AppHandle) {
    #[cfg(debug_assertions)]
    crate::debug::trace(|| "tray clicked".to_string());
    {
        let state = app.state::<PanelState>();
        let mut flags = lock(&state.flags);
        #[cfg(windows)]
        if flags.double_click_at.take().is_some_and(|at| at.elapsed() < CLICK_AFTER_DOUBLE_CLICK) {
            return;
        }
        if flags.hidden_by_blur_at.take().is_some_and(|at| at.elapsed() < CLICK_AFTER_BLUR) {
            return;
        }
    }
    if let Err(error) = toggle_panel(app) {
        tracing::warn!(%error, "tray click could not toggle the panel");
    }
}

/// Windows convention: double-clicking a tray icon opens the app's main window.
#[cfg(windows)]
pub fn tray_double_clicked(app: &AppHandle) {
    lock(&app.state::<PanelState>().flags).double_click_at = Some(Instant::now());
    show_main_or_log(app, None);
}

/// Shows and focuses the main window, like 1.x's `showOverview()`, which first dismissed the
/// menu panel.
pub fn show_main(app: &AppHandle, page: Option<&str>) -> Result<(), ShellError> {
    #[cfg(debug_assertions)]
    crate::debug::trace(|| format!("show main (page {page:?})"));
    hide_panel(app)?;
    let main = window(app, MAIN)?;
    if main.is_minimized()? {
        main.unminimize()?;
    }
    // A screen may have been disconnected since launch.
    fit_main_or_log(app);
    main.show()?;
    main.set_focus()?;
    if let Some(page) = page {
        app.emit_to(MAIN, NAVIGATE_EVENT, page)?;
    }
    Ok(())
}

pub fn show_main_or_log(app: &AppHandle, page: Option<&str>) {
    if let Err(error) = show_main(app, page) {
        tracing::warn!(%error, "could not show the main window");
    }
}

/// Puts the main window back at its configured size, centred on the primary screen, when its
/// frame cannot be shown: larger than every screen, or on none of them.
///
/// The window-state plugin saves and restores physical pixels. On macOS tao converts those with
/// the scale factor of the screen the window is on at that moment, so a frame saved on a 2x
/// screen can come back twice as large on a 1x one, and the next save keeps it. Over a few
/// rounds a 2560×1410 window grew to 81920×45120 points (32×); WebKit then needed tens of
/// gigabytes for the hidden page, and terminated and reloaded it every 30 seconds. Checking
/// whenever the frame changes resets such a frame as soon as it is applied, before the plugin
/// can save it again.
fn fit_main_to_screens(app: &AppHandle) -> Result<(), ShellError> {
    let main = window(app, MAIN)?;
    // Windows moves a minimized window far outside every screen.
    if main.is_minimized()? {
        return Ok(());
    }
    let monitors = app.available_monitors()?;
    let areas: Vec<PxRect> = monitors.iter().map(shared_work_area).collect();
    if areas.is_empty() || frame_fits(shared_frame(&main)?, &areas, MAIN_FRAME_SLACK) {
        return Ok(());
    }
    let Some(primary) = app.primary_monitor()?.or_else(|| monitors.into_iter().next()) else {
        return Ok(());
    };
    let size = main_default_size(app);
    tracing::warn!(frame = ?shared_frame(&main)?, "main window frame fits no screen; reset it");
    #[cfg(target_os = "macos")]
    {
        let (x, y) = centred_origin(size, shared_work_area(&primary));
        main.set_size(LogicalSize::new(size.0, size.1))?;
        main.set_position(LogicalPosition::new(x, y))?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let scale = primary.scale_factor();
        let size = (size.0 * scale, size.1 * scale);
        let (x, y) = centred_origin(size, shared_work_area(&primary));
        main.set_size(PhysicalSize::new(size.0.round() as u32, size.1.round() as u32))?;
        main.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32))?;
    }
    Ok(())
}

fn fit_main_or_log(app: &AppHandle) {
    if let Err(error) = fit_main_to_screens(app) {
        tracing::warn!(%error, "could not check the main window frame");
    }
}

fn main_default_size(app: &AppHandle) -> (f64, f64) {
    app.config()
        .app
        .windows
        .iter()
        .find(|config| config.label == MAIN)
        .map_or(MAIN_FALLBACK_SIZE, |config| (config.width, config.height))
}

/// A monitor's work area in the coordinate space all screens share: points on macOS, where each
/// screen reports physical pixels of its own scale factor; physical pixels on Windows.
fn shared_work_area(monitor: &Monitor) -> PxRect {
    #[cfg(target_os = "macos")]
    return in_points(work_area(monitor), monitor.scale_factor());
    #[cfg(not(target_os = "macos"))]
    return work_area(monitor);
}

/// The window's position and content size in the space of [`shared_work_area`]. The content
/// size, so a maximized Windows window (whose borders reach past the work area) still fits.
fn shared_frame(window: &WebviewWindow) -> Result<PxRect, ShellError> {
    let position = window.outer_position()?;
    let size = window.inner_size()?;
    let frame = PxRect {
        x: f64::from(position.x),
        y: f64::from(position.y),
        w: f64::from(size.width),
        h: f64::from(size.height),
    };
    #[cfg(target_os = "macos")]
    return Ok(in_points(frame, window.scale_factor()?));
    #[cfg(not(target_os = "macos"))]
    return Ok(frame);
}

pub fn validate_page(page: &str) -> Result<String, ShellError> {
    let valid = (1..=64).contains(&page.len())
        && page.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/'));
    if valid {
        Ok(page.to_string())
    } else {
        Err(ShellError::Invalid(format!(
            "“{page}” is not a page id. Use 1–64 letters, digits, '-', '_' or '/'."
        )))
    }
}

pub fn set_mini_timer(app: &AppHandle, enabled: bool) -> Result<(), ShellError> {
    match (enabled, app.get_webview_window(MINI)) {
        (true, Some(mini)) => {
            if !mini.is_visible()? {
                native::show_without_focus(&mini, false)?;
            }
        }
        (true, None) => {
            // Not focusable: clicking the timer never takes focus from the app being worked in.
            let mini = WebviewWindowBuilder::new(app, MINI, WebviewUrl::App("index.html".into()))
                .title("Azure timetracker")
                .inner_size(MINI_SIZE.0, MINI_SIZE.1)
                .resizable(false)
                .maximizable(false)
                .minimizable(false)
                .decorations(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .shadow(true)
                .visible_on_all_workspaces(true)
                .accept_first_mouse(true)
                .focusable(false)
                .focused(false)
                .visible(false)
                .build()?;
            native::float_on_all_spaces(&mini)?;
            place_mini(app, &mini)?;
            native::show_without_focus(&mini, false)?;
        }
        (false, Some(mini)) => mini.destroy()?,
        (false, None) => {}
    }
    Ok(())
}

/// Window events of all three surfaces.
pub fn on_window_event(window: &Window, event: &WindowEvent) {
    let app = window.app_handle();
    #[cfg(debug_assertions)]
    if let WindowEvent::Focused(focused) = event {
        crate::debug::trace(|| format!("{} focused: {focused}", window.label()));
    }
    match (window.label(), event) {
        (MAIN, WindowEvent::CloseRequested { api, .. }) => {
            // Closing the overview returns to tray-only operation, as in 1.x.
            api.prevent_close();
            if let Err(error) = window.hide() {
                tracing::warn!(%error, "could not hide the main window");
            }
            // The plugin saves on exit only; saving now also covers a forced quit.
            if let Err(error) = app.save_window_state(StateFlags::SIZE | StateFlags::POSITION) {
                tracing::warn!(%error, "could not save the main window frame");
            }
        }
        // Also how the frame restored by the window-state plugin arrives on macOS.
        (MAIN, WindowEvent::Resized(_) | WindowEvent::Moved(_)) => fit_main_or_log(app),
        (PANEL, WindowEvent::CloseRequested { api, .. }) => {
            api.prevent_close();
            log_hide(hide_panel(app));
        }
        (PANEL, WindowEvent::Focused(false)) => log_hide(panel_blurred(app)),
        (MINI, WindowEvent::CloseRequested { .. }) => {
            if let Err(error) = app.emit(MINI_CLOSED_EVENT, ()) {
                tracing::warn!(%error, "could not report the closed mini timer");
            }
        }
        _ => {}
    }
}

fn log_hide(result: Result<(), ShellError>) {
    if let Err(error) = result {
        tracing::warn!(%error, "could not hide the panel");
    }
}

fn window(app: &AppHandle, label: &'static str) -> Result<WebviewWindow, ShellError> {
    app.get_webview_window(label).ok_or(ShellError::MissingWindow(label))
}

/// Puts the hidden panel under the status item, on the screen whose menu bar holds it.
///
/// Computed in logical points from AppKit, not with the positioner plugin and physical pixels:
/// tao moves windows asynchronously, so the panel's monitor read right after a move is still
/// its old one (the panel then got clamped back onto the main screen), and physical pixels of
/// screens with different scale factors do not form one coordinate space.
#[cfg(target_os = "macos")]
fn anchor_panel(app: &AppHandle, panel: &WebviewWindow) {
    if let Err(error) = place_panel_under_status_item(app, panel) {
        tracing::warn!(%error, "could not position the panel");
    }
}

#[cfg(target_os = "macos")]
fn place_panel_under_status_item(app: &AppHandle, panel: &WebviewWindow) -> Result<(), ShellError> {
    let size = panel.outer_size()?.to_logical::<f64>(panel.scale_factor()?);
    let size = (size.width, size.height);
    let placement = match app.tray_by_id(tray::TRAY_ID) {
        Some(tray) => native::status_item_placement(&tray)?,
        None => None,
    };
    #[cfg(debug_assertions)]
    crate::debug::trace(|| format!("status item and screen (points): {placement:?}"));
    let (x, y) = match placement {
        Some((item, work)) => anchored_origin(item, size, work, PANEL_GAP, PANEL_MARGIN, true),
        None => {
            let Some(monitor) = app.primary_monitor()? else {
                return Ok(());
            };
            corner_origin(
                size,
                in_points(work_area(&monitor), monitor.scale_factor()),
                PANEL_GAP,
                true,
            )
        }
    };
    panel.set_position(LogicalPosition::new(x, y))?;
    Ok(())
}

/// Puts the hidden panel above the tray icon (Windows taskbar).
///
/// The positioner plugin anchors to the tray position it last saw. It is refreshed from the live
/// tray rectangle first, because pointer events over the icon are its only other source and the
/// shortcut can open the panel before the pointer ever touched the icon. Its result moves the
/// panel onto the tray's monitor, so the size read afterwards is in that monitor's scale. The
/// final position is then computed here: positioner clamps to the whole monitor rather than the
/// work area (taskbar).
#[cfg(not(target_os = "macos"))]
fn anchor_panel(app: &AppHandle, panel: &WebviewWindow) {
    let tray_rect = tray::current_rect(app);
    let anchored = tray_rect.is_some() && panel.move_window(TRAY_ANCHOR).is_ok();
    if let Err(error) = place_panel(app, panel, tray_rect, anchored) {
        tracing::warn!(%error, "could not position the panel");
    }
}

#[cfg(not(target_os = "macos"))]
fn place_panel(
    app: &AppHandle,
    panel: &WebviewWindow,
    tray_rect: Option<PxRect>,
    anchored: bool,
) -> Result<(), ShellError> {
    let monitor = match if anchored { panel.current_monitor()? } else { None } {
        Some(monitor) => Some(monitor),
        None => target_monitor(app, tray_rect)?,
    };
    let Some(monitor) = monitor else {
        return Ok(());
    };
    let scale = monitor.scale_factor();
    let work = work_area(&monitor);
    let size = panel.outer_size()?;
    let panel_size = (f64::from(size.width), f64::from(size.height));
    let (x, y) = match tray_rect {
        Some(tray) => {
            anchored_origin(tray, panel_size, work, PANEL_GAP * scale, PANEL_MARGIN * scale, false)
        }
        None => corner_origin(panel_size, work, PANEL_GAP * scale, false),
    };
    panel.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32))?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn target_monitor(
    app: &AppHandle,
    tray_rect: Option<PxRect>,
) -> Result<Option<Monitor>, ShellError> {
    if let Some(tray) = tray_rect
        && let Some(monitor) =
            app.monitor_from_point(tray.x + tray.w / 2.0, tray.y + tray.h / 2.0)?
    {
        return Ok(Some(monitor));
    }
    Ok(app.primary_monitor()?)
}

/// The mini timer starts in the bottom-right corner of the primary work area (above the
/// taskbar on Windows, above the Dock on macOS). Its position is not remembered.
///
/// On macOS it is placed in logical points, as the panel is: tao converts a physical position
/// with the scale factor of the screen the new window happens to be on, not the primary
/// screen's, so with a Retina laptop next to a 1x monitor a physical position put the timer in
/// the wrong place or outside every screen. Points form one coordinate space across screens.
/// Windows (per-monitor DPI aware) has one physical space, so physical pixels stay there.
fn place_mini(app: &AppHandle, mini: &WebviewWindow) -> Result<(), ShellError> {
    let Some(monitor) = app.primary_monitor()? else {
        return Ok(());
    };
    let scale = monitor.scale_factor();
    let work = work_area(&monitor);
    #[cfg(target_os = "macos")]
    {
        let (x, y) = corner_origin(MINI_SIZE, in_points(work, scale), MINI_MARGIN, false);
        mini.set_position(LogicalPosition::new(x, y))?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let size = (MINI_SIZE.0 * scale, MINI_SIZE.1 * scale);
        let (x, y) = corner_origin(size, work, MINI_MARGIN * scale, false);
        mini.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32))?;
    }
    Ok(())
}

/// A monitor's work area in logical points: macOS reports each screen in physical pixels of its
/// own scale factor.
#[cfg(any(target_os = "macos", test))]
fn in_points(work: PxRect, scale: f64) -> PxRect {
    PxRect { x: work.x / scale, y: work.y / scale, w: work.w / scale, h: work.h / scale }
}

fn work_area(monitor: &Monitor) -> PxRect {
    let area = monitor.work_area();
    PxRect {
        x: f64::from(area.position.x),
        y: f64::from(area.position.y),
        w: f64::from(area.size.width),
        h: f64::from(area.size.height),
    }
}

/// Top-left corner for a window of `size` next to the tray icon `tray`: centred on the icon,
/// `gap` below it when `below` (macOS menu bar) or above it otherwise (Windows taskbar), on the
/// other side when the preferred side has no room, and kept inside `work`: `margin` from the
/// left and right edges and `gap` from the top and bottom edges. All values in physical pixels.
pub(crate) fn anchored_origin(
    tray: PxRect,
    size: (f64, f64),
    work: PxRect,
    gap: f64,
    margin: f64,
    below: bool,
) -> (f64, f64) {
    let (width, height) = size;
    let x = tray.x + tray.w / 2.0 - width / 2.0;
    let under = tray.y + tray.h + gap;
    let over = tray.y - gap - height;
    let fits_under = under + height <= work.y + work.h;
    let fits_over = over >= work.y;
    let y = if below {
        if fits_under || !fits_over { under } else { over }
    } else if fits_over || !fits_under {
        over
    } else {
        under
    };
    (
        clamp(x, work.x + margin, work.x + work.w - margin - width),
        clamp(y, work.y + gap, work.y + work.h - gap - height),
    )
}

/// Top-left corner for a window of `size` in the right-hand corner of `work`, at the top or the
/// bottom, `margin` from both edges.
pub(crate) fn corner_origin(size: (f64, f64), work: PxRect, margin: f64, top: bool) -> (f64, f64) {
    let (width, height) = size;
    let x = work.x + work.w - margin - width;
    let y = if top { work.y + margin } else { work.y + work.h - margin - height };
    (clamp(x, work.x, work.x + work.w - width), clamp(y, work.y, work.y + work.h - height))
}

/// Whether a window `frame` can be shown: no larger than one of the work `areas` (plus `slack`)
/// and overlapping at least one of them. All values in one coordinate space.
pub(crate) fn frame_fits(frame: PxRect, areas: &[PxRect], slack: f64) -> bool {
    let small_enough =
        areas.iter().any(|area| frame.w <= area.w + slack && frame.h <= area.h + slack);
    let on_screen = areas.iter().any(|area| {
        overlap(frame.x, frame.w, area.x, area.w) > 0.0
            && overlap(frame.y, frame.h, area.y, area.h) > 0.0
    });
    small_enough && on_screen
}

/// Length of the overlap of two segments given by start and length.
fn overlap(start: f64, length: f64, other_start: f64, other_length: f64) -> f64 {
    (start + length).min(other_start + other_length) - start.max(other_start)
}

/// Top-left corner for a window of `size` centred in `work`; a larger window sticks to the
/// top-left edge.
pub(crate) fn centred_origin(size: (f64, f64), work: PxRect) -> (f64, f64) {
    let (width, height) = size;
    (
        clamp((work.x + (work.w - width) / 2.0).round(), work.x, work.x + work.w - width),
        clamp((work.y + (work.h - height) / 2.0).round(), work.y, work.y + work.h - height),
    )
}

/// Like `f64::clamp`, but a window larger than the area sticks to the start edge instead of
/// panicking.
fn clamp(value: f64, low: f64, high: f64) -> f64 {
    if high < low { low } else { value.clamp(low, high) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1512×982 pt MacBook screen at 2x with a 37 pt menu bar.
    const MAC_WORK: PxRect = PxRect { x: 0.0, y: 74.0, w: 3024.0, h: 1890.0 };
    /// A 1920×1080 screen at 100 % with a 48 px taskbar at the bottom.
    const WIN_WORK: PxRect = PxRect { x: 0.0, y: 0.0, w: 1920.0, h: 1032.0 };

    #[test]
    fn panel_hangs_centred_under_a_menu_bar_icon() {
        let tray = PxRect { x: 2400.0, y: 0.0, w: 120.0, h: 74.0 };
        let (x, y) = anchored_origin(tray, (840.0, 1280.0), MAC_WORK, 12.0, 16.0, true);
        assert_eq!((x, y), (2460.0 - 420.0, 86.0));
    }

    #[test]
    fn panel_stays_inside_the_right_edge() {
        let tray = PxRect { x: 2950.0, y: 0.0, w: 60.0, h: 74.0 };
        let (x, _) = anchored_origin(tray, (840.0, 1280.0), MAC_WORK, 12.0, 16.0, true);
        assert_eq!(x, 3024.0 - 16.0 - 840.0);
    }

    #[test]
    fn panel_sits_above_the_taskbar_on_windows() {
        // The notification-area icon lies inside the taskbar, below the work area.
        let tray = PxRect { x: 1500.0, y: 1040.0, w: 24.0, h: 32.0 };
        let (x, y) = anchored_origin(tray, (420.0, 640.0), WIN_WORK, 12.0, 8.0, false);
        assert_eq!(y, 1032.0 - 12.0 - 640.0, "bottom edge is the gap above the taskbar");
        assert_eq!(x, 1512.0 - 210.0);
    }

    #[test]
    fn panel_flips_below_a_top_taskbar() {
        let work = PxRect { x: 0.0, y: 48.0, w: 1920.0, h: 1032.0 };
        let tray = PxRect { x: 1700.0, y: 8.0, w: 24.0, h: 32.0 };
        let (_, y) = anchored_origin(tray, (420.0, 640.0), work, 12.0, 8.0, false);
        assert_eq!(y, 48.0 + 12.0);
    }

    #[test]
    fn panel_moves_beside_a_vertical_taskbar() {
        // Taskbar on the right: the icon is right of the work area.
        let work = PxRect { x: 0.0, y: 0.0, w: 1872.0, h: 1080.0 };
        let tray = PxRect { x: 1880.0, y: 1000.0, w: 32.0, h: 24.0 };
        let (x, y) = anchored_origin(tray, (420.0, 640.0), work, 12.0, 8.0, false);
        assert_eq!(x, 1872.0 - 8.0 - 420.0);
        assert_eq!(y, 1000.0 - 12.0 - 640.0);
    }

    #[test]
    fn oversized_panel_sticks_to_the_top_left_of_the_work_area() {
        let work = PxRect { x: 0.0, y: 25.0, w: 400.0, h: 500.0 };
        let tray = PxRect { x: 300.0, y: 0.0, w: 20.0, h: 25.0 };
        let (x, y) = anchored_origin(tray, (420.0, 640.0), work, 6.0, 8.0, true);
        assert_eq!((x, y), (8.0, 31.0));
    }

    #[test]
    fn corner_origin_uses_the_margin_from_both_edges() {
        assert_eq!(corner_origin((260.0, 72.0), WIN_WORK, 16.0, false), (1644.0, 944.0));
        assert_eq!(corner_origin((840.0, 1280.0), MAC_WORK, 12.0, true), (2172.0, 86.0));
    }

    #[test]
    fn mini_timer_sits_in_the_primary_corner_in_points() {
        // The 2x MacBook as primary screen: its corner in points, whatever screen the new
        // window starts on.
        let work = in_points(MAC_WORK, 2.0);
        assert_eq!(work, PxRect { x: 0.0, y: 37.0, w: 1512.0, h: 945.0 });
        assert_eq!(corner_origin(MINI_SIZE, work, MINI_MARGIN, false), (1236.0, 894.0));
        // A primary screen left of the origin (negative coordinates) keeps its own corner.
        let left = in_points(PxRect { x: -3840.0, y: 50.0, w: 3840.0, h: 2110.0 }, 2.0);
        assert_eq!(corner_origin(MINI_SIZE, left, MINI_MARGIN, false), (-276.0, 992.0));
    }

    /// The screens that grew the main window, in points: a 2560×1440 monitor at 1x, a 1728×1117
    /// MacBook at 2x to its right and a 1920×1080 monitor at 1x to its left.
    fn three_screens() -> [PxRect; 3] {
        [
            in_points(PxRect { x: 0.0, y: 30.0, w: 2560.0, h: 1410.0 }, 1.0),
            in_points(PxRect { x: 5120.0, y: 364.0, w: 3456.0, h: 2160.0 }, 2.0),
            in_points(PxRect { x: -1920.0, y: 198.0, w: 1920.0, h: 1050.0 }, 1.0),
        ]
    }

    #[test]
    fn a_grown_main_window_fits_no_screen() {
        let grown = PxRect { x: 5120.0, y: 422.0, w: 81920.0, h: 45120.0 };
        assert!(!frame_fits(grown, &three_screens(), MAIN_FRAME_SLACK));
    }

    #[test]
    fn a_main_window_outside_every_screen_does_not_fit() {
        let lost = PxRect { x: 5120.0, y: 422.0, w: 1200.0, h: 820.0 };
        assert!(!frame_fits(lost, &three_screens(), MAIN_FRAME_SLACK));
    }

    #[test]
    fn a_main_window_on_any_screen_fits() {
        let screens = three_screens();
        for frame in [
            PxRect { x: 680.0, y: 300.0, w: 1200.0, h: 820.0 },
            PxRect { x: 2700.0, y: 200.0, w: 1200.0, h: 820.0 },
            PxRect { x: -1500.0, y: 250.0, w: 1200.0, h: 820.0 },
            // Filling the largest work area, and hanging partly off the right edge.
            PxRect { x: 0.0, y: 30.0, w: 2560.0, h: 1410.0 },
            PxRect { x: 3800.0, y: 200.0, w: 1200.0, h: 820.0 },
        ] {
            assert!(frame_fits(frame, &screens, MAIN_FRAME_SLACK), "{frame:?}");
        }
    }

    #[test]
    fn a_maximized_windows_window_fits_within_the_slack() {
        // Windows reports the content of a maximized window up to a few pixels past the work area.
        let maximized = PxRect { x: -8.0, y: -8.0, w: 1928.0, h: 1040.0 };
        assert!(frame_fits(maximized, &[WIN_WORK], MAIN_FRAME_SLACK));
        let doubled = PxRect { x: 0.0, y: 0.0, w: 2400.0, h: 1640.0 };
        assert!(!frame_fits(doubled, &[WIN_WORK], MAIN_FRAME_SLACK));
    }

    #[test]
    fn a_reset_main_window_is_centred_in_the_work_area() {
        let work = three_screens()[0];
        assert_eq!(centred_origin((1200.0, 820.0), work), (680.0, 325.0));
        // Larger than the work area: top-left corner.
        let small = PxRect { x: 0.0, y: 25.0, w: 1024.0, h: 743.0 };
        assert_eq!(centred_origin((1200.0, 820.0), small), (0.0, 25.0));
    }

    #[test]
    fn page_ids_are_short_slugs() {
        for page in ["settings", "day-review", "statistics/time", "timeEditor", "offline_drafts"] {
            assert!(validate_page(page).is_ok(), "{page}");
        }
        for page in ["", "Day review", "../settings?x=1", &"a".repeat(65)] {
            assert!(validate_page(page).is_err(), "{page}");
        }
    }
}
