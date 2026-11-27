//! Standalone proof of a GTK search field on a pre-positioned X11 popup.
//!
//! The probe realizes one hidden theme-native GTK window, validates its own
//! unmapped X11 display surface, configures override-redirect placement and
//! the fixed client size before GTK makes it visible, and then presents it
//! once. It snapshots the prior X input focus, makes at most one ordinary
//! focus request for its own window, and restores the saved focus only while
//! the probe still owns focus and the saved window is concrete, viewable, and
//! on the same root.
//!
//! The probe does not import the launcher, grab the keyboard, synthesize
//! events, move a mapped window, log typed text, or fall back to another
//! monitor or placement. A denied focus, a geometry mismatch, or an
//! unsupported display ends the attempt without a corrective move.
//!
//! An explicit `XDG_SESSION_TYPE=x11` is required before any display
//! connection. The GTK field is the experiment; passing it does not authorize
//! product integration.

use std::cell::Cell;
use std::fmt;
use std::process::ExitCode;
use std::rc::Rc;

use gdk4_x11::{X11Display, X11Surface};
use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::randr;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, InputFocus,
    MapState, Window as X11Window,
};
use x11rb::rust_connection::RustConnection;

/// Fixed logical client size. Its X11-pixel size is validated after realize.
const WINDOW_WIDTH: i32 = 640;
const WINDOW_HEIGHT: i32 = 220;

/// RandR version that provides active monitor objects.
const RANDR_MAJOR: u32 = 1;
const RANDR_MINOR: u32 = 5;
/// Upper bound for root property reads, in 32-bit units.
const PROPERTY_WORDS: u32 = 1024;

const CURRENT_DESKTOP: &str = "_NET_CURRENT_DESKTOP";
const WORK_AREA: &str = "_NET_WORKAREA";
const DESKTOP_VIEWPORT: &str = "_NET_DESKTOP_VIEWPORT";

mod geometry {
    use std::fmt;

    /// An axis-aligned rectangle in X11 root coordinates.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Rect {
        pub(super) x: i32,
        pub(super) y: i32,
        pub(super) width: i32,
        pub(super) height: i32,
    }

    /// A client size in X11 pixels.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Size {
        pub(super) width: u32,
        pub(super) height: u32,
    }

    /// One active RandR monitor and whether the server marks it primary.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Monitor {
        pub(super) bounds: Rect,
        pub(super) primary: bool,
    }

    /// Final placement that fits the X11 protocol's window fields.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Placement {
        pub(super) x: i16,
        pub(super) y: i16,
        pub(super) width: u16,
        pub(super) height: u16,
    }

    impl Rect {
        pub(super) fn is_usable(self) -> bool {
            self.width > 0 && self.height > 0
        }
    }

    impl Monitor {
        fn is_usable(self) -> bool {
            self.bounds.is_usable()
        }
    }

    impl fmt::Display for Rect {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}x{}+{},{}", self.width, self.height, self.x, self.y)
        }
    }

    impl fmt::Display for Size {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}x{}", self.width, self.height)
        }
    }

    impl fmt::Display for Placement {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}x{}+{},{}", self.width, self.height, self.x, self.y)
        }
    }

    /// Resolves the expected client size in root pixels from GTK's logical
    /// size and integer scale factor; nonpositive or unrepresentable values
    /// fail closed.
    pub(super) fn expected_client_size(
        logical_width: i32,
        logical_height: i32,
        scale: i32,
    ) -> Option<Size> {
        if logical_width <= 0 || logical_height <= 0 || scale <= 0 {
            return None;
        }

        let width = i64::from(logical_width).checked_mul(i64::from(scale))?;
        let height = i64::from(logical_height).checked_mul(i64::from(scale))?;
        Some(Size {
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
        })
    }

    /// Selects the sole usable monitor or the unique primary among several.
    pub(super) fn select_monitor(monitors: &[Monitor]) -> Option<Monitor> {
        if monitors.is_empty() || !monitors.iter().copied().all(Monitor::is_usable) {
            return None;
        }
        if let [only] = monitors {
            return Some(*only);
        }

        let mut primaries = monitors.iter().filter(|monitor| monitor.primary);
        let primary = *primaries.next()?;
        primaries.next().is_none().then_some(primary)
    }

    /// Reads one desktop's work area and applies its viewport offset. Both
    /// properties must be complete and well formed.
    pub(super) fn work_area_for(
        work_areas: &[u32],
        viewports: &[u32],
        desktop: usize,
    ) -> Option<Rect> {
        if !work_areas.len().is_multiple_of(4) || !viewports.len().is_multiple_of(2) {
            return None;
        }

        let start = desktop.checked_mul(4)?;
        let end = start.checked_add(4)?;
        let values = work_areas.get(start..end)?;
        let x = i32::try_from(values[0]).ok()?;
        let y = i32::try_from(values[1]).ok()?;
        let width = i32::try_from(values[2]).ok()?;
        let height = i32::try_from(values[3]).ok()?;
        if width <= 0 || height <= 0 {
            return None;
        }

        let viewport_start = desktop.checked_mul(2)?;
        let viewport_end = viewport_start.checked_add(2)?;
        let viewport = viewports.get(viewport_start..viewport_end)?;
        let offset_x = i32::try_from(viewport[0]).ok()?;
        let offset_y = i32::try_from(viewport[1]).ok()?;

        Some(Rect {
            x: x.checked_add(offset_x)?,
            y: y.checked_add(offset_y)?,
            width,
            height,
        })
    }

    /// Reports whether every usable monitor stays inside the root window.
    pub(super) fn monitors_fit_root(monitors: &[Monitor], root: Rect) -> bool {
        if !root.is_usable() {
            return false;
        }

        monitors.iter().all(|monitor| {
            let Some(right) = right_edge(monitor.bounds) else {
                return false;
            };
            let Some(bottom) = bottom_edge(monitor.bounds) else {
                return false;
            };
            let Some(root_right) = right_edge(root) else {
                return false;
            };
            let Some(root_bottom) = bottom_edge(root) else {
                return false;
            };

            monitor.is_usable()
                && monitor.bounds.x >= root.x
                && monitor.bounds.y >= root.y
                && right <= root_right
                && bottom <= root_bottom
        })
    }

    /// Returns the nonempty monitor/work-area intersection.
    pub(super) fn target_area(monitor: Monitor, work_area: Rect) -> Option<Rect> {
        if !monitor.is_usable() || !work_area.is_usable() {
            return None;
        }

        let left = i64::from(monitor.bounds.x).max(i64::from(work_area.x));
        let top = i64::from(monitor.bounds.y).max(i64::from(work_area.y));
        let right = right_edge(monitor.bounds)?.min(right_edge(work_area)?);
        let bottom = bottom_edge(monitor.bounds)?.min(bottom_edge(work_area)?);
        if right <= left || bottom <= top {
            return None;
        }

        Some(Rect {
            x: i32::try_from(left).ok()?,
            y: i32::try_from(top).ok()?,
            width: i32::try_from(right - left).ok()?,
            height: i32::try_from(bottom - top).ok()?,
        })
    }

    fn right_edge(rect: Rect) -> Option<i64> {
        i64::from(rect.x).checked_add(i64::from(rect.width))
    }

    fn bottom_edge(rect: Rect) -> Option<i64> {
        i64::from(rect.y).checked_add(i64::from(rect.height))
    }

    /// Centers `size` in `area`, rounding odd remainders down.
    pub(super) fn centered_origin(area: Rect, size: Size) -> Option<(i32, i32)> {
        if !area.is_usable() {
            return None;
        }

        let width = i32::try_from(size.width).ok()?;
        let height = i32::try_from(size.height).ok()?;
        if width == 0 || height == 0 || width > area.width || height > area.height {
            return None;
        }

        Some((
            area.x.checked_add((area.width - width) / 2)?,
            area.y.checked_add((area.height - height) / 2)?,
        ))
    }

    /// Resolves the complete placement or fails closed.
    pub(super) fn placement(
        monitors: &[Monitor],
        root: Rect,
        work_areas: &[u32],
        viewports: &[u32],
        desktop: usize,
        size: Size,
    ) -> Option<Placement> {
        if !monitors_fit_root(monitors, root) {
            return None;
        }

        let monitor = select_monitor(monitors)?;
        let work_area = work_area_for(work_areas, viewports, desktop)?;
        let target = target_area(monitor, work_area)?;
        let (x, y) = centered_origin(target, size)?;

        Some(Placement {
            x: i16::try_from(x).ok()?,
            y: i16::try_from(y).ok()?,
            width: u16::try_from(size.width).ok()?,
            height: u16::try_from(size.height).ok()?,
        })
    }

    /// Reports whether an observed client rectangle matches the target.
    pub(super) fn matches(placement: Placement, observed: Rect) -> bool {
        observed.x == i32::from(placement.x)
            && observed.y == i32::from(placement.y)
            && client_size_matches(
                observed,
                Size {
                    width: u32::from(placement.width),
                    height: u32::from(placement.height),
                },
            )
    }

    /// Reports whether the server's client dimensions are the expected ones.
    pub(super) fn client_size_matches(observed: Rect, expected: Size) -> bool {
        u32::try_from(observed.width).ok() == Some(expected.width)
            && u32::try_from(observed.height).ok() == Some(expected.height)
    }
}

mod focus {
    /// What one bounded focus attempt should do for the proof's own window.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Attempt {
        AlreadyFocused,
        TakeFocus,
        MovedElsewhere,
    }

    /// Whether cleanup may return focus to the pre-display target.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum RestoreDecision {
        Request(u32),
        Skip(SkipReason),
    }

    /// Why cleanup must leave the current focus alone.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum SkipReason {
        NoSavedFocus,
        OwnFocusLost,
        SavedWindowIsOwn,
        SavedWindowNotViewable,
        SavedWindowOnAnotherRoot,
    }

    /// Treats `None` and `PointerRoot` as non-concrete focus values.
    pub(super) fn concrete(focus: u32) -> Option<u32> {
        (focus > 1).then_some(focus)
    }

    /// Decides the single focus attempt without taking focus that moved away.
    pub(super) fn attempt(own: u32, snapshot: u32, current: u32) -> Attempt {
        if current == own {
            Attempt::AlreadyFocused
        } else if current == snapshot {
            Attempt::TakeFocus
        } else {
            Attempt::MovedElsewhere
        }
    }

    /// Decides a guarded restore; a lost own focus always wins.
    pub(super) fn restore_decision(
        own: u32,
        saved: Option<u32>,
        current: u32,
        saved_viewable: bool,
        saved_same_root: bool,
    ) -> RestoreDecision {
        if current != own {
            return RestoreDecision::Skip(SkipReason::OwnFocusLost);
        }

        let Some(saved) = saved else {
            return RestoreDecision::Skip(SkipReason::NoSavedFocus);
        };
        if saved == own {
            return RestoreDecision::Skip(SkipReason::SavedWindowIsOwn);
        }
        if !saved_viewable {
            return RestoreDecision::Skip(SkipReason::SavedWindowNotViewable);
        }
        if !saved_same_root {
            return RestoreDecision::Skip(SkipReason::SavedWindowOnAnotherRoot);
        }

        RestoreDecision::Request(saved)
    }
}

/// How the probe ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Closed,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("closed"),
        }
    }
}

/// Why the GTK loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CloseReason {
    #[default]
    Pending,
    Escape,
    CloseRequest,
}

/// Result of the one ordinary focus attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusStatus {
    Focused,
    MovedElsewhere,
}

/// Why the proof could not present or close cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeError {
    NotX11Session,
    NoDisplay,
    NotX11Backend,
    GtkInit,
    NoSurface,
    Transport,
    UnsupportedRandR,
    MissingProperty(&'static str),
    MalformedProperty(&'static str),
    UnusableGeometry,
    AlreadyMapped,
    SetupRejected,
    PreMapGeometryMismatch {
        target: geometry::Placement,
        observed: geometry::Rect,
    },
    NotViewable,
    FocusDenied,
    GeometryMismatch {
        target: geometry::Placement,
        observed: geometry::Rect,
    },
    RestoreDenied,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotX11Session => {
                f.write_str("XDG_SESSION_TYPE is not x11; run this proof in an X11 session")
            }
            Self::NoDisplay => f.write_str("cannot connect to the X11 display"),
            Self::NotX11Backend => f.write_str("the GTK display is not the X11 backend"),
            Self::GtkInit => f.write_str("GTK could not initialize"),
            Self::NoSurface => f.write_str("the realized GTK window has no X11 surface"),
            Self::Transport => f.write_str("an X11 request failed"),
            Self::UnsupportedRandR => f.write_str("RandR 1.5 or newer is unavailable"),
            Self::MissingProperty(name) => write!(f, "the root property {name} is missing"),
            Self::MalformedProperty(name) => write!(f, "the root property {name} is malformed"),
            Self::UnusableGeometry => {
                f.write_str("no unambiguous usable primary area fits the expected client")
            }
            Self::AlreadyMapped => {
                f.write_str("the GTK surface was already mapped before native setup")
            }
            Self::SetupRejected => {
                f.write_str("the server did not keep the unmapped override-redirect setup")
            }
            Self::PreMapGeometryMismatch { target, observed } => {
                write!(
                    f,
                    "unmapped client geometry {observed} differs from target {target}"
                )
            }
            Self::NotViewable => f.write_str("the presented GTK window is not viewable"),
            Self::FocusDenied => f.write_str("the X server did not focus the proof window"),
            Self::GeometryMismatch { target, observed } => {
                write!(
                    f,
                    "presented client geometry {observed} differs from target {target}; no corrective move attempted"
                )
            }
            Self::RestoreDenied => {
                f.write_str("the X server did not restore the saved input focus")
            }
        }
    }
}

impl std::error::Error for ProbeError {}

impl From<ConnectionError> for ProbeError {
    fn from(_: ConnectionError) -> Self {
        Self::Transport
    }
}

impl From<ReplyError> for ProbeError {
    fn from(_: ReplyError) -> Self {
        Self::Transport
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(outcome) => {
            println!("gtk_x11_popup_probe: {outcome}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("gtk_x11_popup_probe: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Reports whether the session declares X11 before any display connection.
fn session_is_x11(value: Option<&str>) -> bool {
    value == Some("x11")
}

fn run() -> Result<Outcome, ProbeError> {
    let session = std::env::var_os("XDG_SESSION_TYPE");
    if !session_is_x11(session.as_deref().and_then(|value| value.to_str())) {
        return Err(ProbeError::NotX11Session);
    }

    gtk::init().map_err(|_| ProbeError::GtkInit)?;
    let display = gdk::Display::default().ok_or(ProbeError::NoDisplay)?;
    if display.downcast_ref::<X11Display>().is_none() {
        return Err(ProbeError::NotX11Backend);
    }

    let (connection, screen_number) = x11rb::connect(None).map_err(|_| ProbeError::NoDisplay)?;
    let (root, root_width, root_height) = {
        let setup = connection.setup();
        let screen = setup
            .roots
            .get(screen_number)
            .ok_or(ProbeError::Transport)?;
        (screen.root, screen.width_in_pixels, screen.height_in_pixels)
    };

    let monitors = active_monitors(&connection, root)?;
    let desktop = read_desktop(&connection, root)?;
    let work_areas = root_cardinals(&connection, root, WORK_AREA)?;
    let viewports = root_cardinals(&connection, root, DESKTOP_VIEWPORT)?;
    let root_bounds = geometry::Rect {
        x: 0,
        y: 0,
        width: i32::from(root_width),
        height: i32::from(root_height),
    };

    let (window, entry) = build_window();
    gtk::prelude::WidgetExt::realize(&window);
    display.sync();

    let surface = window.surface().ok_or(ProbeError::NoSurface)?;
    let own = client_window_id(&surface)?;
    let scale = window.scale_factor();
    let expected = geometry::expected_client_size(WINDOW_WIDTH, WINDOW_HEIGHT, scale)
        .ok_or(ProbeError::UnusableGeometry)?;
    let target = geometry::placement(
        &monitors,
        root_bounds,
        &work_areas,
        &viewports,
        desktop,
        expected,
    )
    .ok_or(ProbeError::UnusableGeometry)?;

    ensure_window_unmapped(&connection, own)?;
    let initial = read_own_geometry(&connection, own, root)?;
    println!("gtk_x11_popup_probe: initial={initial}");

    configure_own_window(&connection, own, target)?;
    let configured = read_own_geometry(&connection, own, root)?;
    if !geometry::matches(target, configured) {
        println!("gtk_x11_popup_probe: target={target} configured={configured}");
        return Err(ProbeError::PreMapGeometryMismatch {
            target,
            observed: configured,
        });
    }
    println!("gtk_x11_popup_probe: target={target} configured={configured}");

    let saved_focus = read_focus(&connection)?;
    let _ = entry.grab_focus();

    let close_reason = Rc::new(Cell::new(CloseReason::Pending));
    let main_loop = Rc::new(glib::MainLoop::new(None, false));
    install_handlers(&window, &main_loop, &close_reason);

    window.present();
    display.sync();

    if !own_is_viewable(&connection, own)? {
        let _ = shutdown(&connection, root, own, saved_focus, &window);
        return Err(ProbeError::NotViewable);
    }

    match focus_own_once(&connection, own, saved_focus) {
        Ok(FocusStatus::Focused) => println!("gtk_x11_popup_probe: focus=own"),
        Ok(FocusStatus::MovedElsewhere) => {
            println!("gtk_x11_popup_probe: focus=not-taken (moved elsewhere)")
        }
        Err(error) => {
            let _ = shutdown(&connection, root, own, saved_focus, &window);
            return Err(error);
        }
    }

    let observed = read_own_geometry(&connection, own, root)?;
    if !geometry::matches(target, observed) {
        println!("gtk_x11_popup_probe: target={target} observed={observed}");
        let _ = shutdown(&connection, root, own, saved_focus, &window);
        return Err(ProbeError::GeometryMismatch { target, observed });
    }
    println!("gtk_x11_popup_probe: observed={observed}");

    main_loop.run();

    let close_reason = close_reason.get();
    shutdown(&connection, root, own, saved_focus, &window)?;
    match close_reason {
        CloseReason::Escape | CloseReason::CloseRequest => Ok(Outcome::Closed),
        CloseReason::Pending => Err(ProbeError::Transport),
    }
}

/// Builds the single theme-native entry and its Escape hint.
fn build_window() -> (gtk::Window, gtk::SearchEntry) {
    let window = gtk::Window::new();
    window.set_title(Some("GTK X11 input probe"));
    window.set_default_size(WINDOW_WIDTH, WINDOW_HEIGHT);
    window.set_decorated(false);
    window.set_resizable(false);

    let entry = gtk::SearchEntry::new();
    entry.set_placeholder_text(Some("Type to test the GTK field"));
    entry.set_hexpand(true);

    let hint = gtk::Label::new(Some("Escape closes and restores focus"));
    hint.add_css_class("dim-label");
    hint.set_halign(gtk::Align::Start);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    content.append(&entry);
    content.append(&hint);
    window.set_child(Some(&content));

    (window, entry)
}

/// Wires Escape and the window close request.
fn install_handlers(
    window: &gtk::Window,
    main_loop: &Rc<glib::MainLoop>,
    close_reason: &Rc<Cell<CloseReason>>,
) {
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);

    let reason = Rc::clone(close_reason);
    let loop_handle = Rc::clone(main_loop);
    controller.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            reason.set(CloseReason::Escape);
            loop_handle.quit();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(controller);

    let reason = Rc::clone(close_reason);
    let loop_handle = Rc::clone(main_loop);
    window.connect_close_request(move |_| {
        reason.set(CloseReason::CloseRequest);
        loop_handle.quit();
        glib::Propagation::Stop
    });
}

/// Returns the GDK surface's own X11 window id without issuing a request.
fn client_window_id(surface: &gdk::Surface) -> Result<u32, ProbeError> {
    let surface = surface
        .downcast_ref::<X11Surface>()
        .ok_or(ProbeError::NotX11Backend)?;
    u32::try_from(surface.xid()).map_err(|_| ProbeError::NoSurface)
}

fn ensure_window_unmapped(
    connection: &RustConnection,
    window: X11Window,
) -> Result<(), ProbeError> {
    let attributes = connection.get_window_attributes(window)?.reply()?;
    if attributes.map_state != MapState::UNMAPPED {
        return Err(ProbeError::AlreadyMapped);
    }
    Ok(())
}

/// Applies override-redirect and final geometry to the proof's own unmapped
/// window and verifies the server accepted every part before GTK maps it.
fn configure_own_window(
    connection: &RustConnection,
    window: X11Window,
    placement: geometry::Placement,
) -> Result<(), ProbeError> {
    ensure_window_unmapped(connection, window)?;

    connection
        .change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().override_redirect(1),
        )?
        .check()?;
    connection
        .configure_window(
            window,
            &ConfigureWindowAux::new()
                .x(i32::from(placement.x))
                .y(i32::from(placement.y))
                .width(u32::from(placement.width))
                .height(u32::from(placement.height)),
        )?
        .check()?;
    connection.flush()?;

    let attributes = connection.get_window_attributes(window)?.reply()?;
    if attributes.map_state != MapState::UNMAPPED || !attributes.override_redirect {
        return Err(ProbeError::SetupRejected);
    }
    Ok(())
}

/// Reads only the proof's own viewable geometry in root coordinates.
fn read_own_geometry(
    connection: &RustConnection,
    window: X11Window,
    root: X11Window,
) -> Result<geometry::Rect, ProbeError> {
    let geometry = connection.get_geometry(window)?.reply()?;
    let translated = connection
        .translate_coordinates(window, root, 0, 0)?
        .reply()?;

    Ok(geometry::Rect {
        x: i32::from(translated.dst_x),
        y: i32::from(translated.dst_y),
        width: i32::from(geometry.width),
        height: i32::from(geometry.height),
    })
}

fn own_is_viewable(connection: &RustConnection, window: X11Window) -> Result<bool, ProbeError> {
    Ok(connection.get_window_attributes(window)?.reply()?.map_state == MapState::VIEWABLE)
}

fn read_focus(connection: &RustConnection) -> Result<u32, ProbeError> {
    Ok(connection.get_input_focus()?.reply()?.focus)
}

/// Attempts ordinary X input focus for the proof's own window at most once.
///
/// If focus already moved away from the snapshot, the probe leaves it alone.
fn focus_own_once(
    connection: &RustConnection,
    window: X11Window,
    snapshot: u32,
) -> Result<FocusStatus, ProbeError> {
    match focus::attempt(window, snapshot, read_focus(connection)?) {
        focus::Attempt::AlreadyFocused => Ok(FocusStatus::Focused),
        focus::Attempt::MovedElsewhere => Ok(FocusStatus::MovedElsewhere),
        focus::Attempt::TakeFocus => {
            connection
                .set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?
                .check()?;
            connection.flush()?;
            if read_focus(connection)? != window {
                return Err(ProbeError::FocusDenied);
            }
            Ok(FocusStatus::Focused)
        }
    }
}

/// Restores focus only after the proof won it and the saved target is
/// concrete, viewable, and on the same root.
fn restore_focus(
    connection: &RustConnection,
    root: X11Window,
    own: X11Window,
    snapshot: u32,
) -> Result<focus::RestoreDecision, ProbeError> {
    let saved = focus::concrete(snapshot);
    let current = read_focus(connection)?;
    let (viewable, same_root) = match saved {
        Some(target) if target != own => saved_target_state(connection, target, root),
        _ => (false, false),
    };

    let decision = focus::restore_decision(own, saved, current, viewable, same_root);
    if let focus::RestoreDecision::Request(target) = decision {
        connection
            .set_input_focus(InputFocus::PARENT, target, x11rb::CURRENT_TIME)?
            .check()?;
        connection.flush()?;
        if read_focus(connection)? != target {
            return Err(ProbeError::RestoreDenied);
        }
    }
    Ok(decision)
}

fn saved_target_state(
    connection: &RustConnection,
    window: X11Window,
    root: X11Window,
) -> (bool, bool) {
    let viewable = connection
        .get_window_attributes(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|attributes| attributes.map_state == MapState::VIEWABLE);
    let same_root = connection
        .query_tree(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|tree| tree.root == root);
    (viewable, same_root)
}

/// Applies the guarded restore, then destroys the proof window.
fn shutdown(
    connection: &RustConnection,
    root: X11Window,
    own: X11Window,
    saved_focus: u32,
    window: &gtk::Window,
) -> Result<(), ProbeError> {
    let decision = restore_focus(connection, root, own, saved_focus);
    window.destroy();
    report_restore(decision?);
    Ok(())
}

fn report_restore(decision: focus::RestoreDecision) {
    match decision {
        focus::RestoreDecision::Request(target) => {
            println!("gtk_x11_popup_probe: restore=requested target={target}")
        }
        focus::RestoreDecision::Skip(reason) => {
            println!("gtk_x11_popup_probe: restore=skipped reason={reason:?}")
        }
    }
}

fn active_monitors(
    connection: &RustConnection,
    root: X11Window,
) -> Result<Vec<geometry::Monitor>, ProbeError> {
    let version = connection
        .randr_query_version(RANDR_MAJOR, RANDR_MINOR)
        .map_err(|_| ProbeError::UnsupportedRandR)?
        .reply()
        .map_err(|_| ProbeError::UnsupportedRandR)?;
    if !supports_monitors(version.major_version, version.minor_version) {
        return Err(ProbeError::UnsupportedRandR);
    }

    let reply = connection
        .randr_get_monitors(root, true)
        .map_err(|_| ProbeError::UnsupportedRandR)?
        .reply()
        .map_err(|_| ProbeError::UnsupportedRandR)?;
    reply
        .monitors
        .iter()
        .map(monitor_from_info)
        .collect::<Option<Vec<_>>>()
        .ok_or(ProbeError::UnusableGeometry)
}

fn supports_monitors(major: u32, minor: u32) -> bool {
    major > RANDR_MAJOR || (major == RANDR_MAJOR && minor >= RANDR_MINOR)
}

fn monitor_from_info(info: &randr::MonitorInfo) -> Option<geometry::Monitor> {
    let width = i32::from(info.width);
    let height = i32::from(info.height);
    if width == 0 || height == 0 {
        return None;
    }

    Some(geometry::Monitor {
        bounds: geometry::Rect {
            x: i32::from(info.x),
            y: i32::from(info.y),
            width,
            height,
        },
        primary: info.primary,
    })
}

fn read_desktop(connection: &RustConnection, root: X11Window) -> Result<usize, ProbeError> {
    let values = root_cardinals(connection, root, CURRENT_DESKTOP)?;
    let desktop = values
        .first()
        .copied()
        .ok_or(ProbeError::MalformedProperty(CURRENT_DESKTOP))?;

    usize::try_from(desktop).map_err(|_| ProbeError::MalformedProperty(CURRENT_DESKTOP))
}

/// Reads a CARDINAL root property and rejects wrong types or formats.
fn root_cardinals(
    connection: &RustConnection,
    root: X11Window,
    name: &'static str,
) -> Result<Vec<u32>, ProbeError> {
    let atom = intern_atom(connection, name)?;
    let reply = connection
        .get_property(false, root, atom, AtomEnum::CARDINAL, 0, PROPERTY_WORDS)?
        .reply()?;

    if reply.type_ == u32::from(AtomEnum::NONE) {
        return Err(ProbeError::MissingProperty(name));
    }
    if reply.type_ != u32::from(AtomEnum::CARDINAL) || reply.format != 32 {
        return Err(ProbeError::MalformedProperty(name));
    }

    reply
        .value32()
        .map(|values| values.collect())
        .ok_or(ProbeError::MalformedProperty(name))
}

fn intern_atom(connection: &RustConnection, name: &str) -> Result<Atom, ProbeError> {
    Ok(connection
        .intern_atom(false, name.as_bytes())?
        .reply()?
        .atom)
}

#[cfg(test)]
mod tests {
    use super::focus::{self, Attempt, RestoreDecision, SkipReason};
    use super::geometry::{self, Monitor, Placement, Rect, Size};

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn size(width: u32, height: u32) -> Size {
        Size { width, height }
    }

    fn monitor(x: i32, y: i32, width: i32, height: i32, primary: bool) -> Monitor {
        Monitor {
            bounds: rect(x, y, width, height),
            primary,
        }
    }

    fn d3_topology() -> [Monitor; 2] {
        [
            monitor(1366, 0, 1920, 1080, true),
            monitor(0, 171, 1366, 768, false),
        ]
    }

    fn d3_work_areas() -> [u32; 4] {
        [0, 32, 3286, 1048]
    }

    fn d3_viewports() -> [u32; 2] {
        [0, 0]
    }

    fn d3_root() -> Rect {
        rect(0, 0, 3286, 1080)
    }

    fn d3_placement() -> Placement {
        Placement {
            x: 2006,
            y: 446,
            width: 640,
            height: 220,
        }
    }

    #[test]
    fn expected_pixels_follow_logical_size_and_scale() {
        assert_eq!(
            geometry::expected_client_size(640, 220, 1),
            Some(size(640, 220))
        );
        assert_eq!(
            geometry::expected_client_size(640, 220, 2),
            Some(size(1280, 440))
        );
    }

    #[test]
    fn rejects_nonpositive_or_unrepresentable_logical_sizes() {
        assert_eq!(geometry::expected_client_size(0, 220, 1), None);
        assert_eq!(geometry::expected_client_size(640, 0, 1), None);
        assert_eq!(geometry::expected_client_size(640, 220, 0), None);
        assert_eq!(geometry::expected_client_size(-640, 220, 1), None);
        assert_eq!(
            geometry::expected_client_size(i32::MAX, 1, 4),
            None,
            "gross pixel counts must not wrap"
        );
    }

    #[test]
    fn chooses_the_sole_monitor_without_a_primary_flag() {
        let monitors = [monitor(0, 0, 1920, 1080, false)];
        assert_eq!(geometry::select_monitor(&monitors), Some(monitors[0]));
    }

    #[test]
    fn chooses_the_unique_primary_among_monitors() {
        assert_eq!(
            geometry::select_monitor(&d3_topology()),
            Some(d3_topology()[0])
        );
    }

    #[test]
    fn rejects_missing_ambiguous_or_unusable_monitor_topology() {
        assert_eq!(geometry::select_monitor(&[]), None);
        let two_primaries = [
            monitor(0, 0, 1920, 1080, true),
            monitor(1920, 0, 1920, 1080, true),
        ];
        assert_eq!(geometry::select_monitor(&two_primaries), None);
        let unusable_secondary = [
            monitor(1366, 0, 1920, 1080, true),
            monitor(0, 0, 0, 768, false),
        ];
        assert_eq!(geometry::select_monitor(&unusable_secondary), None);
    }

    #[test]
    fn work_area_applies_the_current_desktops_viewport() {
        let work_areas = [0, 32, 3286, 1048, 10, 20, 800, 600];
        let viewports = [100, 50, 0, 0];
        assert_eq!(
            geometry::work_area_for(&work_areas, &viewports, 0),
            Some(rect(100, 82, 3286, 1048))
        );
        assert_eq!(
            geometry::work_area_for(&work_areas, &viewports, 1),
            Some(rect(10, 20, 800, 600))
        );
    }

    #[test]
    fn rejects_malformed_or_missing_work_area_and_viewport_data() {
        assert_eq!(geometry::work_area_for(&[], &[], 0), None);
        assert_eq!(geometry::work_area_for(&[0, 0, 100], &[0, 0], 0), None);
        assert_eq!(geometry::work_area_for(&[0, 0, 0, 100], &[0, 0], 0), None);
        assert_eq!(geometry::work_area_for(&[0, 0, 100, 100], &[0], 0), None);
        assert_eq!(geometry::work_area_for(&[0, 0, 100, 100], &[0, 0], 1), None);
        assert_eq!(
            geometry::work_area_for(&[0, 0, 100, 100], &[0, 0], 0),
            Some(rect(0, 0, 100, 100))
        );
    }

    #[test]
    fn centers_the_client_on_the_primary_work_area() {
        assert_eq!(
            geometry::placement(
                &d3_topology(),
                d3_root(),
                &d3_work_areas(),
                &d3_viewports(),
                0,
                size(640, 220),
            ),
            Some(d3_placement())
        );
    }

    #[test]
    fn rounds_odd_remainders_down_to_whole_pixels() {
        let monitors = [monitor(0, 0, 100, 100, true)];
        assert_eq!(
            geometry::placement(
                &monitors,
                rect(0, 0, 100, 100),
                &[0, 0, 100, 100],
                &[0, 0],
                0,
                size(11, 11),
            ),
            Some(Placement {
                x: 44,
                y: 44,
                width: 11,
                height: 11,
            })
        );
    }

    #[test]
    fn rejects_clients_larger_than_the_primary_target() {
        assert_eq!(
            geometry::placement(
                &d3_topology(),
                d3_root(),
                &d3_work_areas(),
                &d3_viewports(),
                0,
                size(1921, 220),
            ),
            None
        );
    }

    #[test]
    fn rejects_monitors_outside_the_root_window() {
        let monitors = [monitor(900, 0, 200, 100, true)];
        assert_eq!(
            geometry::placement(
                &monitors,
                rect(0, 0, 1000, 1000),
                &[0, 0, 1000, 1000],
                &[0, 0],
                0,
                size(100, 100),
            ),
            None
        );
    }

    #[test]
    fn rejects_origins_outside_the_protocol_window_fields() {
        let monitors = [monitor(40000, 0, 1000, 1000, true)];
        assert_eq!(
            geometry::placement(
                &monitors,
                rect(0, 0, 50000, 1000),
                &[0, 0, 1000, 1000],
                &[0, 0],
                0,
                size(100, 100),
            ),
            None
        );
    }

    #[test]
    fn rejects_zero_sized_clients() {
        assert_eq!(
            geometry::placement(
                &d3_topology(),
                d3_root(),
                &d3_work_areas(),
                &d3_viewports(),
                0,
                size(0, 220),
            ),
            None
        );
    }

    #[test]
    fn placement_and_client_size_checks_cover_every_axis() {
        let observed = rect(2006, 446, 640, 220);
        assert!(geometry::matches(d3_placement(), observed));
        assert!(geometry::client_size_matches(observed, size(640, 220)));
        for moved in [
            rect(2007, 446, 640, 220),
            rect(2006, 447, 640, 220),
            rect(2006, 446, 641, 220),
            rect(2006, 446, 640, 221),
        ] {
            assert!(!geometry::matches(d3_placement(), moved));
        }
        assert!(!geometry::client_size_matches(
            rect(2006, 446, 641, 220),
            size(640, 220)
        ));
        assert!(!geometry::client_size_matches(
            rect(2006, 446, 640, 219),
            size(640, 220)
        ));
    }

    #[test]
    fn concrete_focus_ignores_none_and_pointer_root() {
        assert_eq!(focus::concrete(0), None);
        assert_eq!(focus::concrete(1), None);
        assert_eq!(focus::concrete(42), Some(42));
    }

    #[test]
    fn takes_focus_only_while_the_snapshot_still_holds() {
        assert_eq!(focus::attempt(7, 7, 7), Attempt::AlreadyFocused);
        assert_eq!(focus::attempt(7, 7, 9), Attempt::MovedElsewhere);
        assert_eq!(focus::attempt(7, 9, 9), Attempt::TakeFocus);
        assert_eq!(focus::attempt(7, 9, 7), Attempt::AlreadyFocused);
        assert_eq!(focus::attempt(7, 9, 11), Attempt::MovedElsewhere);
        assert_eq!(focus::attempt(7, 0, 0), Attempt::TakeFocus);
        assert_eq!(focus::attempt(7, 1, 1), Attempt::TakeFocus);
        assert_eq!(focus::attempt(7, 0, 9), Attempt::MovedElsewhere);
    }

    #[test]
    fn restores_only_after_winning_own_focus_and_a_valid_target() {
        assert_eq!(
            focus::restore_decision(7, Some(9), 7, true, true),
            RestoreDecision::Request(9)
        );
        assert_eq!(
            focus::restore_decision(7, Some(9), 11, true, true),
            RestoreDecision::Skip(SkipReason::OwnFocusLost)
        );
        assert_eq!(
            focus::restore_decision(7, None, 7, true, true),
            RestoreDecision::Skip(SkipReason::NoSavedFocus)
        );
        assert_eq!(
            focus::restore_decision(7, Some(7), 7, true, true),
            RestoreDecision::Skip(SkipReason::SavedWindowIsOwn)
        );
        assert_eq!(
            focus::restore_decision(7, Some(9), 7, false, true),
            RestoreDecision::Skip(SkipReason::SavedWindowNotViewable)
        );
        assert_eq!(
            focus::restore_decision(7, Some(9), 7, true, false),
            RestoreDecision::Skip(SkipReason::SavedWindowOnAnotherRoot)
        );
    }

    #[test]
    fn lost_own_focus_wins_over_invalid_saved_targets() {
        assert_eq!(
            focus::restore_decision(7, None, 11, false, false),
            RestoreDecision::Skip(SkipReason::OwnFocusLost)
        );
        assert_eq!(
            focus::restore_decision(7, Some(7), 7, false, false),
            RestoreDecision::Skip(SkipReason::SavedWindowIsOwn)
        );
        assert_eq!(
            focus::restore_decision(7, Some(9), 7, false, false),
            RestoreDecision::Skip(SkipReason::SavedWindowNotViewable)
        );
    }
}
