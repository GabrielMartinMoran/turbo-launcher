//! Standalone proof of Rofi-style X11 popup presentation.
//!
//! The probe asks the X server for the primary monitor and the current
//! desktop's work area, computes one validated rectangle in root coordinates,
//! and creates its own override-redirect window at that final position before
//! mapping it once. It then takes a temporary active keyboard grab on that
//! window so `Space` can update a visible indicator and `Esc` can close it.
//!
//! The probe does not import the launcher, move a mapped window, force input
//! focus, inject events, or register a persistent grab. It is a manual
//! experiment, not production integration.
//!
//! An explicit `XDG_SESSION_TYPE=x11` is required before connecting. Once the
//! popup is created, an independent watchdog thread shares the map deadline:
//! if ordinary cleanup cannot finish in time, it exits the process so the
//! dedicated connection closes and releases the temporary keyboard grab.

use std::fmt;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::errors::{ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::randr;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeGCAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask,
    Gcontext, GrabMode, GrabStatus, MapState, Rectangle, Time, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::COPY_DEPTH_FROM_PARENT;

mod geometry {
    /// An axis-aligned rectangle in X11 root coordinates.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Rect {
        pub(super) x: i32,
        pub(super) y: i32,
        pub(super) width: i32,
        pub(super) height: i32,
    }

    /// The popup's fixed X11-pixel size.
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
        fn is_usable(self) -> bool {
            self.width > 0 && self.height > 0
        }
    }

    impl Monitor {
        fn is_usable(self) -> bool {
            self.bounds.is_usable()
        }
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

    /// Reads one desktop's work area and translates its viewport offset.
    pub(super) fn work_area_for(
        work_areas: &[u32],
        viewports: &[u32],
        desktop: usize,
    ) -> Option<Rect> {
        if !work_areas.len().is_multiple_of(4) || !viewports.len().is_multiple_of(2) {
            return None;
        }

        let start = desktop.checked_mul(4)?;
        let values = work_areas.get(start..start + 4)?;
        let x = i32::try_from(values[0]).ok()?;
        let y = i32::try_from(values[1]).ok()?;
        let width = i32::try_from(values[2]).ok()?;
        let height = i32::try_from(values[3]).ok()?;
        if width <= 0 || height <= 0 {
            return None;
        }

        let viewport_start = desktop.checked_mul(2)?;
        let viewport = viewports.get(viewport_start..viewport_start + 2)?;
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
        work_areas: &[u32],
        viewports: &[u32],
        desktop: usize,
        size: Size,
    ) -> Option<Placement> {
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
}

mod keyboard {
    /// X11 keysyms used by the probe.
    const XK_SPACE: u32 = 0x0020;
    const XK_ESCAPE: u32 = 0xff1b;

    /// What one key press means to the probe.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum KeyAction {
        ToggleIndicator,
        Close,
        Ignore,
    }

    /// The server's keyboard mapping for the probe's decided keys.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct KeyboardMap {
        min_keycode: u8,
        keysyms_per_keycode: usize,
        keysyms: Vec<u32>,
    }

    impl KeyboardMap {
        /// Keeps a well-formed server table; malformed tables fail closed.
        pub(super) fn new(
            min_keycode: u8,
            keysyms_per_keycode: u8,
            keysyms: Vec<u32>,
        ) -> Option<Self> {
            let keysyms_per_keycode = usize::from(keysyms_per_keycode);
            if keysyms_per_keycode == 0 || !keysyms.len().is_multiple_of(keysyms_per_keycode) {
                return None;
            }

            Some(Self {
                min_keycode,
                keysyms_per_keycode,
                keysyms,
            })
        }

        /// Resolves one keycode through the server's group-one table.
        pub(super) fn keysym_for_keycode(&self, keycode: u8) -> Option<u32> {
            let offset = usize::from(keycode.checked_sub(self.min_keycode)?)
                .checked_mul(self.keysyms_per_keycode)?;

            self.keysyms.get(offset).copied()
        }

        /// Classifies a keycode without retaining the typed key.
        pub(super) fn action_for_keycode(&self, keycode: u8) -> KeyAction {
            self.keysym_for_keycode(keycode)
                .map(interpret_keysym)
                .unwrap_or(KeyAction::Ignore)
        }
    }

    /// Classifies one keysym.
    pub(super) fn interpret_keysym(keysym: u32) -> KeyAction {
        match keysym {
            XK_SPACE => KeyAction::ToggleIndicator,
            XK_ESCAPE => KeyAction::Close,
            _ => KeyAction::Ignore,
        }
    }
}

/// Fixed popup dimensions in X11 pixels.
const POPUP_WIDTH: u16 = 640;
const POPUP_HEIGHT: u16 = 160;
/// Fixed indicator bounds inside the popup.
const INDICATOR_WIDTH: u16 = 160;
const INDICATOR_HEIGHT: u16 = 64;
const INDICATOR_X: i16 = ((POPUP_WIDTH - INDICATOR_WIDTH) / 2) as i16;
const INDICATOR_Y: i16 = ((POPUP_HEIGHT - INDICATOR_HEIGHT) / 2) as i16;

/// Safety hold measured from the map request.
const SAFETY_DEADLINE: Duration = Duration::from_secs(10);
/// Bounded event-wait slice; the absolute deadline stays monotonic.
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Hard-stop status used only when cleanup cannot finish by the deadline.
const WATCHDOG_EXIT_CODE: i32 = 1;

/// RandR version that provides active monitor objects.
const RANDR_MAJOR: u32 = 1;
const RANDR_MINOR: u32 = 5;
/// Upper bound for root property reads, in 32-bit units.
const PROPERTY_WORDS: u32 = 1024;

const CURRENT_DESKTOP: &str = "_NET_CURRENT_DESKTOP";
const WORK_AREA: &str = "_NET_WORKAREA";
const DESKTOP_VIEWPORT: &str = "_NET_DESKTOP_VIEWPORT";

/// Deliberately plain colors for a minimal proof surface.
const BASE_COLOR: (u16, u16, u16) = (0x1b1b, 0x1b1b, 0x1f1f);
const IDLE_COLOR: (u16, u16, u16) = (0x3e3e, 0x4c4c, 0x5959);
const ACTIVE_COLOR: (u16, u16, u16) = (0xf2f2, 0xb9b9, 0x5050);

/// How the probe ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Closed,
    TimedOut,
}

/// Why the proof could not present or close cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeError {
    NotX11Session,
    NoDisplay,
    Transport,
    UnsupportedRandR,
    MissingProperty(&'static str),
    MalformedProperty(&'static str),
    NoUsableMonitor,
    UnusableGeometry,
    NotViewable,
    GrabFailed(&'static str),
    MapTimeout,
    WindowGone,
    MalformedKeyboardMap,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotX11Session => {
                f.write_str("XDG_SESSION_TYPE is not x11; run this proof in an X11 session")
            }
            Self::NoDisplay => f.write_str("cannot connect to the X11 display"),
            Self::Transport => f.write_str("an X11 request failed"),
            Self::UnsupportedRandR => f.write_str("RandR 1.5 or newer is unavailable"),
            Self::MissingProperty(name) => write!(f, "the root property {name} is missing"),
            Self::MalformedProperty(name) => write!(f, "the root property {name} is malformed"),
            Self::NoUsableMonitor => {
                f.write_str("the active monitor topology is not one trustworthy primary")
            }
            Self::UnusableGeometry => {
                f.write_str("the primary work area cannot fit the fixed popup")
            }
            Self::NotViewable => f.write_str("the popup is not viewable"),
            Self::GrabFailed(reason) => write!(f, "keyboard grab failed: {reason}"),
            Self::MapTimeout => {
                f.write_str("the popup did not become viewable within the safety deadline")
            }
            Self::WindowGone => f.write_str("the popup window disappeared before it was ready"),
            Self::MalformedKeyboardMap => f.write_str("the server keyboard map is malformed"),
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

impl From<ReplyOrIdError> for ProbeError {
    fn from(_: ReplyOrIdError) -> Self {
        Self::Transport
    }
}

#[derive(Debug, Clone, Copy)]
struct Colors {
    base: u32,
    idle: u32,
    active: u32,
}

/// Owns the popup's X resources and releases them on every exit path.
struct Popup<'a> {
    connection: &'a RustConnection,
    window: Window,
    gc: Gcontext,
    colors: Colors,
    pressed: bool,
    grab_held: bool,
    window_alive: bool,
    gc_freed: bool,
}

impl<'a> Popup<'a> {
    fn new(
        connection: &'a RustConnection,
        root: Window,
        placement: geometry::Placement,
        colors: Colors,
    ) -> Result<Self, ProbeError> {
        let window = connection.generate_id()?;
        let aux = CreateWindowAux::new()
            .background_pixel(colors.base)
            .border_pixel(colors.base)
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::STRUCTURE_NOTIFY);
        connection.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            placement.x,
            placement.y,
            placement.width,
            placement.height,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &aux,
        )?;

        let gc = connection.generate_id()?;
        let gc_aux = CreateGCAux::new()
            .foreground(colors.idle)
            .background(colors.base)
            .graphics_exposures(0);
        if let Err(error) = connection.create_gc(gc, window, &gc_aux) {
            let _ = connection.destroy_window(window);
            return Err(error.into());
        }

        if let Err(error) = draw(connection, window, gc, &colors, false) {
            let _ = connection.destroy_window(window);
            let _ = connection.free_gc(gc);
            return Err(error);
        }

        Ok(Self {
            connection,
            window,
            gc,
            colors,
            pressed: false,
            grab_held: false,
            window_alive: true,
            gc_freed: false,
        })
    }

    /// Maps the already-positioned window exactly once.
    fn map_once(&self) -> Result<(), ProbeError> {
        self.connection.map_window(self.window)?;
        self.connection.flush()?;
        Ok(())
    }

    /// Takes a temporary active grab on this proof's own viewable window.
    fn grab(&mut self) -> Result<(), ProbeError> {
        let reply = self
            .connection
            .grab_keyboard(
                false,
                self.window,
                Time::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .reply()?;
        if reply.status != GrabStatus::SUCCESS {
            return Err(ProbeError::GrabFailed(grab_failure_reason(reply.status)));
        }
        self.grab_held = true;
        Ok(())
    }

    fn redraw(&self) -> Result<(), ProbeError> {
        draw(
            self.connection,
            self.window,
            self.gc,
            &self.colors,
            self.pressed,
        )
    }

    fn set_pressed(&mut self, pressed: bool) -> Result<(), ProbeError> {
        self.pressed = pressed;
        self.redraw()
    }

    /// A destroyed window has already released its keyboard grab.
    fn mark_destroyed(&mut self) {
        self.window_alive = false;
        self.grab_held = false;
    }

    /// Idempotent best-effort cleanup; errors never mask the primary result.
    fn close(&mut self) {
        if self.grab_held {
            let _ = self.connection.ungrab_keyboard(Time::CURRENT_TIME);
            self.grab_held = false;
        }
        if self.window_alive {
            let _ = self.connection.destroy_window(self.window);
            self.window_alive = false;
        }
        if !self.gc_freed {
            let _ = self.connection.free_gc(self.gc);
            self.gc_freed = true;
        }
        let _ = self.connection.flush();
    }
}

impl Drop for Popup<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

/// Whether ordinary cleanup finished before the safety deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanupState {
    Finished,
    Expired,
}

/// Waits for the main thread's cleanup signal, bounded by the map deadline.
fn await_cleanup(deadline: Instant, done: &mpsc::Receiver<()>) -> CleanupState {
    match done.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => CleanupState::Finished,
        Err(mpsc::RecvTimeoutError::Timeout) => CleanupState::Expired,
    }
}

/// Independent hard stop for cleanup that cannot finish by the map deadline.
///
/// Armed before mapping or any blocking X reply. If cleanup does not finish,
/// exiting the process closes the dedicated connection and releases its grab.
struct Watchdog {
    done: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    fn arm(deadline: Instant) -> Self {
        let (done, finished) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            if await_cleanup(deadline, &finished) == CleanupState::Expired {
                eprintln!("x11_popup_probe: cleanup did not finish before the safety deadline");
                std::process::exit(WATCHDOG_EXIT_CODE);
            }
        });

        Self {
            done: Some(done),
            thread: Some(thread),
        }
    }

    /// Disarms only after ordinary X resources and the connection are released.
    fn disarm(mut self) {
        if let Some(done) = self.done.take() {
            let _ = done.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(Outcome::Closed) => {
            println!("x11_popup_probe: closed");
            ExitCode::SUCCESS
        }
        Ok(Outcome::TimedOut) => {
            println!("x11_popup_probe: safety timeout reached; popup closed");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("x11_popup_probe: {error}");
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

    let (connection, screen_number) = x11rb::connect(None).map_err(|_| ProbeError::NoDisplay)?;
    let (root, root_width, root_height, colormap, min_keycode, max_keycode) = {
        let setup = connection.setup();
        let screen = setup
            .roots
            .get(screen_number)
            .ok_or(ProbeError::Transport)?;
        (
            screen.root,
            screen.width_in_pixels,
            screen.height_in_pixels,
            screen.default_colormap,
            setup.min_keycode,
            setup.max_keycode,
        )
    };

    let monitors = active_monitors(&connection, root)?;
    let root_bounds = geometry::Rect {
        x: 0,
        y: 0,
        width: i32::from(root_width),
        height: i32::from(root_height),
    };
    if !geometry::monitors_fit_root(&monitors, root_bounds)
        || geometry::select_monitor(&monitors).is_none()
    {
        return Err(ProbeError::NoUsableMonitor);
    }

    let desktop = read_desktop(&connection, root)?;
    let work_areas = root_cardinals(&connection, root, WORK_AREA)?;
    let viewports = root_cardinals(&connection, root, DESKTOP_VIEWPORT)?;
    let size = geometry::Size {
        width: u32::from(POPUP_WIDTH),
        height: u32::from(POPUP_HEIGHT),
    };
    let placement = geometry::placement(&monitors, &work_areas, &viewports, desktop, size)
        .ok_or(ProbeError::UnusableGeometry)?;

    let keyboard = read_keyboard_map(&connection, min_keycode, max_keycode)?;
    let colors = allocate_colors(&connection, colormap)?;
    let mut popup = Popup::new(&connection, root, placement, colors)?;

    let deadline = Instant::now() + SAFETY_DEADLINE;
    let watchdog = Watchdog::arm(deadline);
    let outcome = present(&mut popup, &keyboard, deadline);
    popup.close();
    drop(popup);
    drop(connection);
    watchdog.disarm();
    outcome
}

/// Maps, grabs, and runs the input loop within the one map deadline.
fn present(
    popup: &mut Popup<'_>,
    keyboard: &keyboard::KeyboardMap,
    deadline: Instant,
) -> Result<Outcome, ProbeError> {
    let connection = popup.connection;
    popup.map_once()?;
    wait_for_map(connection, popup.window, deadline)?;
    ensure_viewable(connection, popup.window)?;
    popup.grab()?;

    run_event_loop(popup, keyboard, deadline)
}

/// Waits for the popup's own map notification within the absolute deadline.
fn wait_for_map(
    connection: &RustConnection,
    window: Window,
    deadline: Instant,
) -> Result<(), ProbeError> {
    loop {
        let Some(event) = next_event_before(connection, deadline)? else {
            return Err(ProbeError::MapTimeout);
        };

        match event {
            Event::MapNotify(event) if event.window == window => return Ok(()),
            Event::DestroyNotify(event) if event.window == window => {
                return Err(ProbeError::WindowGone);
            }
            Event::Error(_) => return Err(ProbeError::Transport),
            _ => {}
        }
    }
}

/// Runs the temporary input loop on the popup's own window.
fn run_event_loop(
    popup: &mut Popup<'_>,
    mapping: &keyboard::KeyboardMap,
    deadline: Instant,
) -> Result<Outcome, ProbeError> {
    loop {
        let Some(event) = next_event_before(popup.connection, deadline)? else {
            popup.close();
            return Ok(Outcome::TimedOut);
        };

        match event {
            Event::Expose(event) if event.window == popup.window => {
                if event.count == 0 {
                    popup.redraw()?;
                }
            }
            Event::KeyPress(event) if event.event == popup.window => {
                match mapping.action_for_keycode(event.detail) {
                    keyboard::KeyAction::Close => {
                        popup.close();
                        return Ok(Outcome::Closed);
                    }
                    keyboard::KeyAction::ToggleIndicator => {
                        popup.set_pressed(!popup.pressed)?;
                    }
                    keyboard::KeyAction::Ignore => {}
                }
            }
            Event::DestroyNotify(event) if event.window == popup.window => {
                popup.mark_destroyed();
                return Ok(Outcome::Closed);
            }
            Event::Error(_) => return Err(ProbeError::Transport),
            _ => {}
        }
    }
}

/// Nonblocking read with a monotonic deadline; never blocks past it.
fn next_event_before(
    connection: &RustConnection,
    deadline: Instant,
) -> Result<Option<Event>, ProbeError> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        if let Some(event) = connection.poll_for_event()? {
            return Ok(Some(event));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(EVENT_POLL_INTERVAL));
    }
}

fn ensure_viewable(connection: &RustConnection, window: Window) -> Result<(), ProbeError> {
    let attributes = connection.get_window_attributes(window)?.reply()?;
    if attributes.map_state != MapState::VIEWABLE {
        return Err(ProbeError::NotViewable);
    }
    Ok(())
}

fn active_monitors(
    connection: &RustConnection,
    root: Window,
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

fn read_desktop(connection: &RustConnection, root: Window) -> Result<usize, ProbeError> {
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
    root: Window,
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

fn read_keyboard_map(
    connection: &RustConnection,
    min_keycode: u8,
    max_keycode: u8,
) -> Result<keyboard::KeyboardMap, ProbeError> {
    let count = max_keycode
        .checked_sub(min_keycode)
        .and_then(|span| span.checked_add(1))
        .ok_or(ProbeError::MalformedKeyboardMap)?;
    let reply = connection
        .get_keyboard_mapping(min_keycode, count)?
        .reply()?;
    let expected = usize::from(count)
        .checked_mul(usize::from(reply.keysyms_per_keycode))
        .ok_or(ProbeError::MalformedKeyboardMap)?;
    if reply.keysyms.len() != expected {
        return Err(ProbeError::MalformedKeyboardMap);
    }

    keyboard::KeyboardMap::new(min_keycode, reply.keysyms_per_keycode, reply.keysyms)
        .ok_or(ProbeError::MalformedKeyboardMap)
}

fn allocate_colors(connection: &RustConnection, colormap: u32) -> Result<Colors, ProbeError> {
    Ok(Colors {
        base: allocate_color(connection, colormap, BASE_COLOR)?,
        idle: allocate_color(connection, colormap, IDLE_COLOR)?,
        active: allocate_color(connection, colormap, ACTIVE_COLOR)?,
    })
}

fn allocate_color(
    connection: &RustConnection,
    colormap: u32,
    (red, green, blue): (u16, u16, u16),
) -> Result<u32, ProbeError> {
    Ok(connection
        .alloc_color(colormap, red, green, blue)?
        .reply()?
        .pixel)
}

fn draw(
    connection: &RustConnection,
    window: Window,
    gc: Gcontext,
    colors: &Colors,
    pressed: bool,
) -> Result<(), ProbeError> {
    let background = Rectangle {
        x: 0,
        y: 0,
        width: POPUP_WIDTH,
        height: POPUP_HEIGHT,
    };
    connection.change_gc(gc, &ChangeGCAux::new().foreground(colors.base))?;
    connection.poly_fill_rectangle(window, gc, &[background])?;

    let indicator = Rectangle {
        x: INDICATOR_X,
        y: INDICATOR_Y,
        width: INDICATOR_WIDTH,
        height: INDICATOR_HEIGHT,
    };
    let color = if pressed { colors.active } else { colors.idle };
    connection.change_gc(gc, &ChangeGCAux::new().foreground(color))?;
    connection.poly_fill_rectangle(window, gc, &[indicator])?;
    connection.flush()?;
    Ok(())
}

fn grab_failure_reason(status: GrabStatus) -> &'static str {
    if status == GrabStatus::ALREADY_GRABBED {
        "another client already holds the keyboard"
    } else if status == GrabStatus::INVALID_TIME {
        "the server rejected the grab time"
    } else if status == GrabStatus::NOT_VIEWABLE {
        "the popup is not viewable"
    } else if status == GrabStatus::FROZEN {
        "the keyboard is frozen"
    } else {
        "the server refused the keyboard grab"
    }
}

#[cfg(test)]
mod tests {
    use super::geometry::{
        centered_origin, monitors_fit_root, placement, select_monitor, target_area, work_area_for,
        Monitor, Placement, Rect, Size,
    };
    use super::keyboard::{interpret_keysym, KeyAction, KeyboardMap};
    use super::{
        await_cleanup, session_is_x11, supports_monitors, CleanupState, Watchdog, SAFETY_DEADLINE,
    };
    use std::time::Instant;

    const POPUP: Size = Size {
        width: 640,
        height: 160,
    };

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn monitor(x: i32, y: i32, width: i32, height: i32, primary: bool) -> Monitor {
        Monitor {
            bounds: rect(x, y, width, height),
            primary,
        }
    }

    fn two_offset_monitors() -> [Monitor; 2] {
        [
            monitor(0, 171, 1366, 768, false),
            monitor(1366, 0, 1920, 1080, true),
        ]
    }

    fn expected() -> Placement {
        Placement {
            x: 2006,
            y: 476,
            width: 640,
            height: 160,
        }
    }

    #[test]
    fn centers_the_popup_on_the_primary_work_area() {
        assert_eq!(
            placement(
                &two_offset_monitors(),
                &[0, 32, 3286, 1048],
                &[0, 0],
                0,
                POPUP
            ),
            Some(expected()),
        );
    }

    #[test]
    fn reversing_monitor_order_keeps_the_primary_placement() {
        let monitors = two_offset_monitors();
        let mut reversed = monitors;
        reversed.reverse();

        assert_eq!(
            placement(&reversed, &[0, 32, 3286, 1048], &[0, 0], 0, POPUP),
            Some(expected()),
        );
    }

    #[test]
    fn uses_a_single_monitor_without_a_primary_flag() {
        let only = monitor(0, 0, 1920, 1080, false);

        assert_eq!(
            placement(&[only], &[0, 32, 1920, 1048], &[0, 0], 0, POPUP),
            Some(Placement {
                x: 640,
                y: 476,
                width: 640,
                height: 160,
            }),
        );
    }

    #[test]
    fn applies_the_viewport_offset() {
        let only = monitor(0, 0, 1920, 1080, false);

        assert_eq!(
            placement(&[only], &[0, 0, 1000, 800], &[120, 40], 0, POPUP),
            Some(Placement {
                x: 300,
                y: 360,
                width: 640,
                height: 160,
            }),
        );
    }

    #[test]
    fn rounds_odd_remainders_down_to_whole_pixels() {
        assert_eq!(
            centered_origin(
                rect(10, 20, 101, 51),
                Size {
                    width: 40,
                    height: 20,
                },
            ),
            Some((40, 35)),
        );
    }

    #[test]
    fn rejects_an_ambiguous_or_invalid_topology() {
        assert_eq!(select_monitor(&[]), None);
        assert_eq!(
            select_monitor(&[
                monitor(0, 0, 1366, 768, false),
                monitor(1366, 0, 1920, 1080, false),
            ]),
            None,
        );
        assert_eq!(
            select_monitor(&[
                monitor(0, 0, 1366, 768, true),
                monitor(1366, 0, 1920, 1080, true),
            ]),
            None,
        );
        assert_eq!(select_monitor(&[monitor(0, 0, 0, 1080, true)]), None);
        assert_eq!(select_monitor(&[monitor(0, 0, 1920, 0, true)]), None);
    }

    #[test]
    fn rejects_monitors_outside_the_root_window() {
        let root = rect(0, 0, 1920, 1080);
        let fit = monitor(0, 0, 1920, 1080, false);
        let too_wide = monitor(0, 0, 1921, 1080, false);
        let dual_with_small_root = [
            monitor(0, 171, 1366, 768, false),
            monitor(1366, 0, 1920, 1080, true),
        ];

        assert!(monitors_fit_root(&[fit], root));
        assert!(!monitors_fit_root(&[too_wide], root));
        assert!(!monitors_fit_root(&dual_with_small_root, root));
    }

    #[test]
    fn requires_randr_one_five_or_newer() {
        assert!(!supports_monitors(1, 4));
        assert!(supports_monitors(1, 5));
        assert!(supports_monitors(1, 6));
        assert!(supports_monitors(2, 0));
    }

    #[test]
    fn rejects_a_work_area_without_a_primary_intersection() {
        let primary = monitor(1366, 0, 1920, 1080, true);

        assert_eq!(target_area(primary, rect(0, 0, 1366, 1080)), None);
        assert_eq!(target_area(primary, rect(0, 0, 0, 1080)), None);
    }

    #[test]
    fn rejects_a_primary_area_too_small_for_the_popup() {
        let only = monitor(0, 0, 100, 100, false);

        assert_eq!(
            placement(&[only], &[0, 0, 100, 100], &[0, 0], 0, POPUP),
            None,
        );
    }

    #[test]
    fn rejects_zero_sized_popups() {
        let area = rect(0, 0, 1920, 1080);

        assert_eq!(
            centered_origin(
                area,
                Size {
                    width: 0,
                    height: 160,
                },
            ),
            None,
        );
        assert_eq!(
            centered_origin(
                area,
                Size {
                    width: 640,
                    height: 0,
                },
            ),
            None,
        );
    }

    #[test]
    fn rejects_missing_or_short_viewport_data() {
        assert_eq!(work_area_for(&[0, 0, 1000, 800], &[], 0), None);
        assert_eq!(work_area_for(&[0, 0, 1000, 800], &[120], 0), None);
    }

    #[test]
    fn rejects_malformed_work_area_and_viewport_shapes() {
        assert_eq!(work_area_for(&[0, 0, 1000], &[0, 0], 0), None);
        assert_eq!(work_area_for(&[0, 0, 1000, 800, 1], &[0, 0], 0), None);
        assert_eq!(work_area_for(&[0, 0, 1000, 800], &[0, 0, 1], 0), None);
        assert_eq!(work_area_for(&[0, 0, 1000, 800], &[0, 0], 1), None);
    }

    #[test]
    fn rejects_out_of_range_properties() {
        assert_eq!(work_area_for(&[u32::MAX, 0, 10, 10], &[0, 0], 0), None);
        assert_eq!(work_area_for(&[0, 0, 10, 10], &[u32::MAX, 0], 0), None);
        assert_eq!(work_area_for(&[0, 0, 10, 10], &[0, 0], usize::MAX), None);
    }

    #[test]
    fn rejects_placement_that_cannot_fit_the_window_fields() {
        let wide = monitor(0, 0, 40_000, 1080, false);

        assert_eq!(
            placement(&[wide], &[32_700, 0, 1000, 800], &[0, 0], 0, POPUP),
            None,
        );
        assert_eq!(
            placement(
                &[monitor(0, 0, 100_000, 1080, false)],
                &[0, 0, 100_000, 800],
                &[0, 0],
                0,
                Size {
                    width: 70_000,
                    height: 160,
                },
            ),
            None,
        );
    }

    fn keyboard_map() -> KeyboardMap {
        KeyboardMap::new(8, 2, vec![0x0061, 0x0041, 0xff1b, 0xff1b, 0x0020, 0x0020])
            .expect("well-formed keyboard map")
    }

    #[test]
    fn reads_escape_and_space_from_the_server_keyboard_map() {
        let mapping = keyboard_map();

        assert_eq!(mapping.action_for_keycode(9), KeyAction::Close);
        assert_eq!(mapping.action_for_keycode(10), KeyAction::ToggleIndicator);
        assert_eq!(mapping.action_for_keycode(8), KeyAction::Ignore);
        assert_eq!(mapping.action_for_keycode(7), KeyAction::Ignore);
        assert_eq!(mapping.action_for_keycode(11), KeyAction::Ignore);
    }

    #[test]
    fn interprets_only_escape_and_space() {
        assert_eq!(interpret_keysym(0x0020), KeyAction::ToggleIndicator);
        assert_eq!(interpret_keysym(0xff1b), KeyAction::Close);
        assert_eq!(interpret_keysym(0x0061), KeyAction::Ignore);
        assert_eq!(interpret_keysym(0), KeyAction::Ignore);
        assert_eq!(interpret_keysym(0xff0d), KeyAction::Ignore);
    }

    #[test]
    fn rejects_malformed_keyboard_maps() {
        assert_eq!(KeyboardMap::new(8, 0, Vec::new()), None);
        assert_eq!(KeyboardMap::new(8, 2, vec![0x0020]), None);
        assert_eq!(
            KeyboardMap::new(8, 2, vec![0, 0]).map(|map| map.action_for_keycode(8)),
            Some(KeyAction::Ignore),
        );
    }

    #[test]
    fn requires_an_explicit_x11_session_before_connecting() {
        assert!(session_is_x11(Some("x11")));
        assert!(!session_is_x11(None));
        assert!(!session_is_x11(Some("")));
        assert!(!session_is_x11(Some("wayland")));
        assert!(!session_is_x11(Some("tty")));
        assert!(!session_is_x11(Some("X11")));
    }

    #[test]
    fn watchdog_reports_expiry_when_cleanup_misses_the_deadline() {
        let (_done, finished) = std::sync::mpsc::channel();

        assert_eq!(
            await_cleanup(Instant::now(), &finished),
            CleanupState::Expired
        );
    }

    #[test]
    fn watchdog_reports_finished_when_cleanup_disarms_it() {
        let (done, finished) = std::sync::mpsc::channel();
        done.send(()).expect("send the cleanup signal");

        assert_eq!(
            await_cleanup(Instant::now() + SAFETY_DEADLINE, &finished),
            CleanupState::Finished,
        );
    }

    #[test]
    fn watchdog_reports_finished_when_the_probe_drops_the_signal() {
        let (done, finished) = std::sync::mpsc::channel();
        drop(done);

        assert_eq!(
            await_cleanup(Instant::now() + SAFETY_DEADLINE, &finished),
            CleanupState::Finished,
        );
    }

    #[test]
    fn armed_watchdog_can_be_disarmed_without_forcing_exit() {
        let watchdog = Watchdog::arm(Instant::now() + SAFETY_DEADLINE);

        watchdog.disarm();
    }
}
