//! X11 placement adapter for the palette window.
//!
//! The adapter prepares the palette's own GDK X11 surface while it is still
//! unmapped: it validates the primary monitor and work area, converts the
//! measured GTK logical size with the realized scale factor, and applies and
//! reads back override-redirect geometry on that same window. After GTK
//! presents it, the adapter checks viewability and exact geometry once without
//! moving it. One ordinary input-focus request is allowed only while the
//! captured focus is still current; restoration is guarded by ownership,
//! viewability, and the same root. Geometry stays in X11 root pixels; GTK
//! logical units enter only through the measured-size conversion.

use std::fmt;
use std::os::fd::{AsRawFd, RawFd};

use gtk::gdk;
use gtk::glib::prelude::Cast;
use gtk::prelude::{DisplayExt, SurfaceExt};
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::randr;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, EventMask,
    InputFocus, MapState, Window,
};
use x11rb::protocol::ErrorKind;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// Index of the active virtual desktop.
const CURRENT_DESKTOP: &str = "_NET_CURRENT_DESKTOP";
/// Usable area of every virtual desktop, as x, y, width, height.
const WORK_AREA: &str = "_NET_WORKAREA";
/// Top-left corner of every virtual desktop's viewport.
const DESKTOP_VIEWPORT: &str = "_NET_DESKTOP_VIEWPORT";
/// Upper bound for root property reads, in 32-bit units.
const PROPERTY_WORDS: u32 = 1024;
/// RandR major version requested before reading monitors.
const RANDR_MAJOR: u32 = 1;
/// RandR minor version that added `GetMonitors`.
const RANDR_MINOR: u32 = 5;

/// One opening's measured, undecorated GTK layout in logical units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalSize {
    /// Measured logical width.
    pub width: i32,
    /// Measured logical height.
    pub height: i32,
}

/// Final client geometry using the X11 protocol's window field sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// Exact root x coordinate.
    pub x: i16,
    /// Exact root y coordinate.
    pub y: i16,
    /// Client width in X11 pixels.
    pub width: u16,
    /// Client height in X11 pixels.
    pub height: u16,
}

/// A read-only measurement of the palette client in root coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedGeometry {
    /// Root-space x coordinate of the client origin.
    pub x: i32,
    /// Root-space y coordinate of the client origin.
    pub y: i32,
    /// Client width reported by the X server.
    pub width: u32,
    /// Client height reported by the X server.
    pub height: u32,
}

/// Why checked preparation, presentation, or focus handling failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementError {
    /// The presentation surface is not an X11 surface.
    NotX11,
    /// The GDK window has no surface.
    NoSurface,
    /// The GDK X11 window id does not fit the protocol's 32-bit field.
    InvalidWindow,
    /// The surface no longer names the window that was prepared.
    WindowChanged,
    /// The X server no longer knows the prepared window.
    WindowGone,
    /// An X11 request, reply, or flush failed.
    Transport,
    /// A required root window property is absent.
    MissingProperty(&'static str),
    /// A root window property has an unusable shape.
    MalformedProperty(&'static str),
    /// The server does not offer RandR 1.5 or newer.
    UnsupportedRandR,
    /// The active monitors do not identify one clear target.
    NoUsableMonitor,
    /// The monitor, work area, or window size cannot be centered.
    UnusableGeometry,
    /// The measured logical size cannot be represented as a client size.
    UnsupportedSizing,
    /// The palette window is already mapped.
    NotUnmapped,
    /// The palette window is not on the expected root.
    WrongRoot,
    /// The server did not keep the checked override-redirect setup.
    SetupRejected,
    /// The presented palette is not viewable.
    NotViewable,
    /// The presented client geometry differs from the prepared target.
    GeometryMismatch,
    /// Input focus moved before the palette could take it.
    FocusMovedElsewhere,
    /// The X server did not focus the palette.
    FocusDenied,
    /// The X server did not restore the saved input focus.
    RestoreDenied,
    /// The passive focus observer could not be set up.
    ObservationSetup,
    /// Reading the passive focus observer failed.
    ObservationFailed,
    /// The current input focus could not be verified.
    FocusCheckFailed,
}

impl fmt::Display for PlacementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotX11 => f.write_str("the palette surface is not X11"),
            Self::NoSurface => f.write_str("the palette has no GDK surface"),
            Self::InvalidWindow => f.write_str("the X11 window id is invalid"),
            Self::WindowChanged => {
                f.write_str("the palette X11 window changed during presentation")
            }
            Self::WindowGone => f.write_str("the palette X11 window no longer exists"),
            Self::Transport => f.write_str("an X11 request failed"),
            Self::MissingProperty(name) => write!(f, "the root property {name} is missing"),
            Self::MalformedProperty(name) => write!(f, "the root property {name} is malformed"),
            Self::UnsupportedRandR => f.write_str("RandR 1.5 or newer is unavailable"),
            Self::NoUsableMonitor => f.write_str("no single usable monitor is available"),
            Self::UnusableGeometry => f.write_str("the target area or window size is unusable"),
            Self::UnsupportedSizing => {
                f.write_str("the measured palette size cannot be represented")
            }
            Self::NotUnmapped => f.write_str("the palette X11 window is already mapped"),
            Self::WrongRoot => f.write_str("the palette X11 window is not on the expected root"),
            Self::SetupRejected => f.write_str("the X server did not keep the checked setup"),
            Self::NotViewable => f.write_str("the presented palette is not viewable"),
            Self::GeometryMismatch => {
                f.write_str("the presented palette geometry differs from the target")
            }
            Self::FocusMovedElsewhere => {
                f.write_str("input focus moved before the palette could take it")
            }
            Self::FocusDenied => f.write_str("the X server did not focus the palette"),
            Self::RestoreDenied => f.write_str("the X server did not restore the saved focus"),
            Self::ObservationSetup => f.write_str("the X11 focus observer could not be set up"),
            Self::ObservationFailed => f.write_str("the X11 focus observation failed"),
            Self::FocusCheckFailed => f.write_str("the current input focus could not be verified"),
        }
    }
}

impl std::error::Error for PlacementError {}

/// One checked, pre-mapped presentation of the palette's own X11 window.
pub struct Presentation {
    connection: RustConnection,
    root: Window,
    own: Window,
    saved_focus: u32,
    target: Placement,
}

impl Presentation {
    /// Client geometry applied and verified before presentation.
    pub fn target(&self) -> Placement {
        self.target
    }

    /// Performs the single post-map viewability and exact-geometry check.
    ///
    /// The window was configured before map; this function never moves it.
    pub fn verify_presented(
        &self,
        surface: &gdk::Surface,
    ) -> Result<ObservedGeometry, PlacementError> {
        surface.display().sync();
        if client_window_id(surface)? != self.own {
            return Err(PlacementError::WindowChanged);
        }
        ensure_root(&self.connection, self.own, self.root)?;
        if !is_viewable(window_attributes(&self.connection, self.own)?.map_state) {
            return Err(PlacementError::NotViewable);
        }

        let observed = read_own_geometry(&self.connection, self.own, self.root)?;
        if !geometry::matches(self.target, observed) {
            return Err(PlacementError::GeometryMismatch);
        }
        Ok(observed)
    }

    /// Requests ordinary input focus at most once, only while the captured
    /// focus is still current and focus is not already on the palette.
    pub fn request_focus_once(&self) -> Result<(), PlacementError> {
        let current = read_focus(&self.connection)?;
        match focus::attempt(self.own, self.saved_focus, current) {
            focus::Attempt::AlreadyFocused => Ok(()),
            focus::Attempt::MovedElsewhere => Err(PlacementError::FocusMovedElsewhere),
            focus::Attempt::TakeFocus => {
                set_input_focus(&self.connection, self.own)
                    .map_err(|_| PlacementError::FocusDenied)?;
                if read_focus(&self.connection)? != self.own {
                    return Err(PlacementError::FocusDenied);
                }
                Ok(())
            }
        }
    }

    /// Restores the captured target only while the palette still owns focus
    /// and the saved target is concrete, viewable, and on the same root.
    pub fn restore_guarded(&self) -> Result<(), PlacementError> {
        let current = read_focus(&self.connection)?;
        let saved = focus::concrete(self.saved_focus);
        let (viewable, same_root) = match saved {
            Some(target) if target != self.own => {
                saved_target_state(&self.connection, target, self.root)
            }
            _ => (false, false),
        };

        let decision = focus::restore_decision(self.own, saved, current, viewable, same_root);
        if let focus::RestoreDecision::Request(target) = decision {
            set_input_focus(&self.connection, target).map_err(|_| PlacementError::RestoreDenied)?;
            if read_focus(&self.connection)? != target {
                return Err(PlacementError::RestoreDenied);
            }
        }
        Ok(())
    }

    /// Reports whether the server's current input focus is the palette or one
    /// of its descendants, using a bounded parent walk.
    pub fn owns_input_focus(&self) -> Result<bool, PlacementError> {
        let focus = self
            .connection
            .get_input_focus()
            .map_err(|_| PlacementError::FocusCheckFailed)?
            .reply()
            .map_err(|_| PlacementError::FocusCheckFailed)?
            .focus;

        focus::contains(self.own, self.root, focus, |window| {
            let tree = self
                .connection
                .query_tree(window)
                .map_err(|_| PlacementError::FocusCheckFailed)?
                .reply()
                .map_err(|_| PlacementError::FocusCheckFailed)?;
            if tree.root != self.root || tree.parent == 0 || tree.parent == tree.root {
                Ok(None)
            } else {
                Ok(Some(tree.parent))
            }
        })
    }
}

/// A fresh passive X11 connection that watches only the palette's own
/// `FocusChange` events. It never issues requests after checked setup.
pub struct FocusObserver {
    connection: RustConnection,
    own: Window,
}

impl FocusObserver {
    /// Opens a new observer for `own` and checks the passive selection before
    /// the palette is mapped.
    pub fn observe(own: Window) -> Result<Self, PlacementError> {
        let (connection, screen_number) =
            x11rb::connect(None).map_err(|_| PlacementError::ObservationSetup)?;
        let root = connection
            .setup()
            .roots
            .get(screen_number)
            .map(|screen| screen.root)
            .ok_or(PlacementError::ObservationSetup)?;

        if window_attributes(&connection, own)?.map_state != MapState::UNMAPPED {
            return Err(PlacementError::NotUnmapped);
        }
        ensure_root(&connection, own, root)?;

        connection
            .change_window_attributes(own, &observer_attributes())
            .map_err(|_| PlacementError::ObservationSetup)?
            .check()
            .map_err(|_| PlacementError::ObservationSetup)?;
        connection
            .flush()
            .map_err(|_| PlacementError::ObservationSetup)?;

        let attributes = window_attributes(&connection, own)?;
        if !observer_setup_valid(attributes.map_state, attributes.your_event_mask) {
            return Err(PlacementError::ObservationSetup);
        }
        ensure_root(&connection, own, root)?;

        Ok(Self { connection, own })
    }

    /// Socket watched by the per-opening GLib source.
    pub fn raw_fd(&self) -> RawFd {
        self.connection.stream().as_raw_fd()
    }

    /// Reports whether the next buffered event is an own focus-out cue.
    ///
    /// Returns `None` once the buffered queue is empty. No request is issued.
    pub fn next_cue(&self) -> Result<Option<bool>, PlacementError> {
        match self.connection.poll_for_event() {
            Ok(Some(event)) => Ok(Some(focus::is_focus_out_cue(&event, self.own))),
            Ok(None) => Ok(None),
            Err(_) => Err(PlacementError::ObservationFailed),
        }
    }
}

/// Selection used by the passive observer: only focus changes on its own XID.
fn observer_attributes() -> ChangeWindowAttributesAux {
    ChangeWindowAttributesAux::new().event_mask(EventMask::FOCUS_CHANGE)
}

/// Checked setup requires an unmapped window and the confirmed selection.
fn observer_setup_valid(map_state: MapState, mask: EventMask) -> bool {
    map_state == MapState::UNMAPPED && mask & EventMask::FOCUS_CHANGE == EventMask::FOCUS_CHANGE
}

/// Pure monitor selection and centering in X11 root coordinates.
mod geometry {
    use super::{LogicalSize, ObservedGeometry, Placement};

    /// An axis-aligned rectangle in X11 root coordinates.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Rect {
        pub(super) x: i32,
        pub(super) y: i32,
        pub(super) width: i32,
        pub(super) height: i32,
    }

    /// The palette's realized surface size in X11 pixels.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Size {
        pub(super) width: u32,
        pub(super) height: u32,
    }

    /// An active monitor and whether the server marks it as primary.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Monitor {
        pub(super) bounds: Rect,
        pub(super) primary: bool,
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

    /// Converts measured logical dimensions with the realized scale factor;
    /// nonpositive or unrepresentable values fail closed.
    pub(super) fn expected_client_size(logical: LogicalSize, scale: i32) -> Option<Size> {
        if logical.width <= 0 || logical.height <= 0 || scale <= 0 {
            return None;
        }

        let width = i64::from(logical.width).checked_mul(i64::from(scale))?;
        let height = i64::from(logical.height).checked_mul(i64::from(scale))?;
        let width = u32::try_from(width).ok()?;
        let height = u32::try_from(height).ok()?;
        if width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
            return None;
        }

        Some(Size { width, height })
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

    /// Uses the nonempty monitor/work-area intersection, else the monitor.
    pub(super) fn target_area(monitor: Monitor, work_area: Option<Rect>) -> Rect {
        work_area
            .and_then(|work_area| intersection(monitor.bounds, work_area))
            .unwrap_or(monitor.bounds)
    }

    fn intersection(rect: Rect, other: Rect) -> Option<Rect> {
        if !rect.is_usable() || !other.is_usable() {
            return None;
        }

        let left = i64::from(rect.x).max(i64::from(other.x));
        let top = i64::from(rect.y).max(i64::from(other.y));
        let right = right_edge(rect)?.min(right_edge(other)?);
        let bottom = bottom_edge(rect)?.min(bottom_edge(other)?);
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

    /// Returns the top-left that centers `size` in `area`, or `None`.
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

    /// Resolves the exact placement or fails closed on protocol overflow.
    pub(super) fn placement(area: Rect, size: Size) -> Option<Placement> {
        let (x, y) = centered_origin(area, size)?;
        Some(Placement {
            x: i16::try_from(x).ok()?,
            y: i16::try_from(y).ok()?,
            width: u16::try_from(size.width).ok()?,
            height: u16::try_from(size.height).ok()?,
        })
    }

    /// Reports whether a presented client matches the prepared target.
    pub(super) fn matches(target: Placement, observed: ObservedGeometry) -> bool {
        observed.x == i32::from(target.x)
            && observed.y == i32::from(target.y)
            && observed.width == u32::from(target.width)
            && observed.height == u32::from(target.height)
    }

    /// Picks the active desktop's work area and moves it into root coordinates.
    pub(super) fn work_area_for(
        work_areas: &[u32],
        viewports: &[u32],
        desktop: usize,
    ) -> Option<Rect> {
        let start = desktop.checked_mul(4)?;
        let x = i32::try_from(*work_areas.get(start)?).ok()?;
        let y = i32::try_from(*work_areas.get(start + 1)?).ok()?;
        let width = i32::try_from(*work_areas.get(start + 2)?).ok()?;
        let height = i32::try_from(*work_areas.get(start + 3)?).ok()?;

        let (offset_x, offset_y) = viewport_origin(viewports, desktop);
        Some(Rect {
            x: x.checked_add(offset_x)?,
            y: y.checked_add(offset_y)?,
            width,
            height,
        })
    }

    /// Reads one desktop's viewport offset; absent or unusable data means zero.
    fn viewport_origin(viewports: &[u32], desktop: usize) -> (i32, i32) {
        let pair = desktop
            .checked_mul(2)
            .and_then(|start| viewports.get(start..start + 2));

        match pair {
            Some(&[x, y]) => (i32::try_from(x).unwrap_or(0), i32::try_from(y).unwrap_or(0)),
            _ => (0, 0),
        }
    }
}

/// Pure focus decisions for the palette's own window.
mod focus {
    use super::{Event, PlacementError};

    /// One bounded focus attempt for the palette.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Attempt {
        AlreadyFocused,
        TakeFocus,
        MovedElsewhere,
    }

    /// Whether cleanup may return focus to the pre-presentation target.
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

    /// Upper bound for proving that a focus target descends from the palette.
    pub(super) const MAX_FOCUS_ANCESTRY_HOPS: usize = 16;

    /// Treats `None` and `PointerRoot` as non-concrete focus values.
    pub(super) fn concrete(focus: u32) -> Option<u32> {
        (focus > 1).then_some(focus)
    }

    /// Reports whether `focus` is `own` or one of its descendants, walking at
    /// most [`MAX_FOCUS_ANCESTRY_HOPS`] parents and failing closed on errors.
    pub(super) fn contains<F>(
        own: u32,
        root: u32,
        focus: u32,
        mut parent_of: F,
    ) -> Result<bool, PlacementError>
    where
        F: FnMut(u32) -> Result<Option<u32>, PlacementError>,
    {
        if focus == own {
            return Ok(true);
        }
        if focus <= 1 {
            return Ok(false);
        }

        let mut current = focus;
        for _ in 0..MAX_FOCUS_ANCESTRY_HOPS {
            let Some(parent) = parent_of(current)? else {
                return Ok(false);
            };
            if parent == own {
                return Ok(true);
            }
            if parent == root || parent == 0 {
                return Ok(false);
            }
            current = parent;
        }
        Ok(false)
    }

    /// Reports whether an event is a real, non-synthetic focus-out on `own`.
    ///
    /// Every server mode is a cue: grabs can hide a real departure.
    pub(super) fn is_focus_out_cue(event: &Event, own: u32) -> bool {
        event.server_generated()
            && matches!(event, Event::FocusOut(focus_out) if focus_out.event == own)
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

/// Returns the X11 window id for a GDK surface without issuing a request.
pub fn client_window_id(surface: &gdk::Surface) -> Result<u32, PlacementError> {
    let x11_surface = surface
        .downcast_ref::<gdk4_x11::X11Surface>()
        .ok_or(PlacementError::NotX11)?;
    u32::try_from(x11_surface.xid()).map_err(|_| PlacementError::InvalidWindow)
}

/// Prepares the palette's own unmapped X11 window for exact first-frame
/// placement on the primary monitor.
///
/// The measured logical size is converted with the realized surface scale,
/// validated against the fresh monitor/work-area target, applied to the same
/// unmapped window, and read back before presentation. The captured input
/// focus is stored for the single conditional focus attempt and guarded
/// restore. Any failure leaves presentation untouched.
pub fn prepare(
    surface: &gdk::Surface,
    logical: LogicalSize,
    scale: i32,
) -> Result<Presentation, PlacementError> {
    let own = client_window_id(surface)?;

    // Flush any pending GTK operation, including a previous hide, so the
    // unmapped check observes the server state the adapter is about to change.
    surface.display().sync();

    let (connection, screen_number) =
        x11rb::connect(None).map_err(|_| PlacementError::Transport)?;
    let (root, root_bounds) = {
        let screen = connection
            .setup()
            .roots
            .get(screen_number)
            .ok_or(PlacementError::Transport)?;
        (
            screen.root,
            geometry::Rect {
                x: 0,
                y: 0,
                width: i32::from(screen.width_in_pixels),
                height: i32::from(screen.height_in_pixels),
            },
        )
    };

    let expected =
        geometry::expected_client_size(logical, scale).ok_or(PlacementError::UnsupportedSizing)?;
    let monitors = active_monitors(&connection, root)?;
    if !geometry::monitors_fit_root(&monitors, root_bounds) {
        return Err(PlacementError::UnusableGeometry);
    }
    let monitor = geometry::select_monitor(&monitors).ok_or(PlacementError::NoUsableMonitor)?;
    let target_area = geometry::target_area(monitor, workspace_area(&connection, root));
    let target =
        geometry::placement(target_area, expected).ok_or(PlacementError::UnusableGeometry)?;

    configure_own_window(&connection, root, own, target)?;
    let saved_focus = read_focus(&connection)?;

    Ok(Presentation {
        connection,
        root,
        own,
        saved_focus,
        target,
    })
}

/// Checks and applies override-redirect and exact geometry to the unmapped
/// palette window, then reads back every part on the same XID.
fn configure_own_window(
    connection: &RustConnection,
    root: Window,
    window: Window,
    placement: Placement,
) -> Result<(), PlacementError> {
    if window_attributes(connection, window)?.map_state != MapState::UNMAPPED {
        return Err(PlacementError::NotUnmapped);
    }
    ensure_root(connection, window, root)?;

    connection
        .change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().override_redirect(1),
        )
        .map_err(|_| PlacementError::Transport)?
        .check()
        .map_err(|_| PlacementError::SetupRejected)?;
    connection
        .configure_window(
            window,
            &ConfigureWindowAux::new()
                .x(i32::from(placement.x))
                .y(i32::from(placement.y))
                .width(u32::from(placement.width))
                .height(u32::from(placement.height)),
        )
        .map_err(|_| PlacementError::Transport)?
        .check()
        .map_err(|_| PlacementError::SetupRejected)?;
    connection.flush().map_err(|_| PlacementError::Transport)?;

    let attributes = window_attributes(connection, window)?;
    if attributes.map_state != MapState::UNMAPPED || !attributes.override_redirect {
        return Err(PlacementError::SetupRejected);
    }
    ensure_root(connection, window, root)?;
    let observed = read_own_geometry(connection, window, root)?;
    if !geometry::matches(placement, observed) {
        return Err(PlacementError::SetupRejected);
    }
    Ok(())
}

/// Reads only the palette's own client geometry in root coordinates.
fn read_own_geometry(
    connection: &RustConnection,
    window: Window,
    root: Window,
) -> Result<ObservedGeometry, PlacementError> {
    let geometry = connection
        .get_geometry(window)
        .map_err(|_| PlacementError::Transport)?
        .reply()
        .map_err(reply_error)?;
    let translated = connection
        .translate_coordinates(window, root, 0, 0)
        .map_err(|_| PlacementError::Transport)?
        .reply()
        .map_err(reply_error)?;

    Ok(ObservedGeometry {
        x: i32::from(translated.dst_x),
        y: i32::from(translated.dst_y),
        width: u32::from(geometry.width),
        height: u32::from(geometry.height),
    })
}

/// Reports whether the X server currently shows the client.
fn is_viewable(state: MapState) -> bool {
    state == MapState::VIEWABLE
}

/// Reads the palette window's attributes or converts the reply failure.
fn window_attributes(
    connection: &RustConnection,
    window: Window,
) -> Result<x11rb::protocol::xproto::GetWindowAttributesReply, PlacementError> {
    connection
        .get_window_attributes(window)
        .map_err(|_| PlacementError::Transport)?
        .reply()
        .map_err(reply_error)
}

/// Verifies that the checked window is still on the expected root.
fn ensure_root(
    connection: &RustConnection,
    window: Window,
    root: Window,
) -> Result<(), PlacementError> {
    let tree = connection
        .query_tree(window)
        .map_err(|_| PlacementError::Transport)?
        .reply()
        .map_err(reply_error)?;
    if tree.root != root {
        return Err(PlacementError::WrongRoot);
    }
    Ok(())
}

/// Reads the current input focus owner.
fn read_focus(connection: &RustConnection) -> Result<u32, PlacementError> {
    Ok(connection
        .get_input_focus()
        .map_err(|_| PlacementError::Transport)?
        .reply()
        .map_err(reply_error)?
        .focus)
}

/// Sets ordinary input focus and flushes the request.
fn set_input_focus(connection: &RustConnection, window: Window) -> Result<(), PlacementError> {
    connection
        .set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
        .map_err(|_| PlacementError::Transport)?
        .check()
        .map_err(|_| PlacementError::Transport)?;
    connection.flush().map_err(|_| PlacementError::Transport)
}

/// Reports a vanished client honestly; other reply failures stay transport.
fn reply_error(error: ReplyError) -> PlacementError {
    match error {
        ReplyError::X11Error(error) if error.error_kind == ErrorKind::Window => {
            PlacementError::WindowGone
        }
        _ => PlacementError::Transport,
    }
}

/// Reads viewability and root membership of the saved focus target, failing
/// closed when either cannot be established.
fn saved_target_state(connection: &RustConnection, window: Window, root: Window) -> (bool, bool) {
    let viewable = window_attributes(connection, window)
        .is_ok_and(|attributes| is_viewable(attributes.map_state));
    let same_root = connection
        .query_tree(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|tree| tree.root == root);
    (viewable, same_root)
}

/// Enumerates active monitors through RandR 1.5+ on `connection`.
fn active_monitors(
    connection: &RustConnection,
    root: Window,
) -> Result<Vec<geometry::Monitor>, PlacementError> {
    let version = connection
        .randr_query_version(RANDR_MAJOR, RANDR_MINOR)
        .map_err(|_| PlacementError::UnsupportedRandR)?
        .reply()
        .map_err(|_| PlacementError::UnsupportedRandR)?;
    if !supports_monitors(version.major_version, version.minor_version) {
        return Err(PlacementError::UnsupportedRandR);
    }

    let reply = connection
        .randr_get_monitors(root, true)
        .map_err(|_| PlacementError::UnsupportedRandR)?
        .reply()
        .map_err(|_| PlacementError::UnsupportedRandR)?;

    reply
        .monitors
        .iter()
        .map(monitor_from_info)
        .collect::<Option<Vec<_>>>()
        .ok_or(PlacementError::UnusableGeometry)
}

/// Reports whether a RandR version provides `GetMonitors` (1.5+).
fn supports_monitors(major: u32, minor: u32) -> bool {
    major > RANDR_MAJOR || (major == RANDR_MAJOR && minor >= RANDR_MINOR)
}

/// Converts one RandR monitor description, rejecting zero-sized bounds.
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

/// Reads this desktop's work area, if the server publishes usable values.
fn workspace_area(connection: &RustConnection, root: Window) -> Option<geometry::Rect> {
    let desktop = root_cardinals(connection, root, CURRENT_DESKTOP)
        .ok()
        .and_then(|values| values.first().copied())
        .map(|value| value as usize)
        .unwrap_or(0);
    let work_areas = root_cardinals(connection, root, WORK_AREA).ok()?;
    let viewports = root_cardinals(connection, root, DESKTOP_VIEWPORT).unwrap_or_default();

    geometry::work_area_for(&work_areas, &viewports, desktop)
}

/// Reads a CARDINAL root window property as 32-bit values.
fn root_cardinals(
    connection: &RustConnection,
    root: Window,
    name: &'static str,
) -> Result<Vec<u32>, PlacementError> {
    let atom = intern_atom(connection, name)?;
    let reply = connection
        .get_property(false, root, atom, AtomEnum::CARDINAL, 0, PROPERTY_WORDS)
        .map_err(|_| PlacementError::Transport)?
        .reply()
        .map_err(|_| PlacementError::Transport)?;

    if reply.type_ == u32::from(AtomEnum::NONE) {
        return Err(PlacementError::MissingProperty(name));
    }
    if reply.format != 32 {
        return Err(PlacementError::MalformedProperty(name));
    }

    reply
        .value32()
        .map(|values| values.collect())
        .ok_or(PlacementError::MalformedProperty(name))
}

/// Resolves an atom name for this connection.
fn intern_atom(connection: &RustConnection, name: &str) -> Result<Atom, PlacementError> {
    connection
        .intern_atom(false, name.as_bytes())
        .map_err(|_| PlacementError::Transport)?
        .reply()
        .map_err(|_| PlacementError::Transport)
        .map(|reply| reply.atom)
}

#[cfg(test)]
mod tests {
    use super::geometry::{centered_origin, select_monitor, target_area, work_area_for};
    use super::geometry::{Monitor, Rect, Size};
    use super::{is_viewable, supports_monitors};

    use x11rb::protocol::xproto::MapState;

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

    fn size(width: u32, height: u32) -> Size {
        Size { width, height }
    }

    #[test]
    fn places_the_d3_palette_on_the_primary_monitor() {
        let primary = monitor(1366, 0, 1920, 1080, true);
        let monitors = [monitor(0, 171, 1366, 768, false), primary];

        let selected = select_monitor(&monitors).expect("one unique primary");
        let target = target_area(selected, Some(rect(0, 32, 3286, 1048)));

        assert_eq!(selected, primary);
        assert_eq!(target, rect(1366, 32, 1920, 1048));
        assert_eq!(centered_origin(target, size(640, 88)), Some((2006, 512)));
        assert_ne!(
            centered_origin(rect(0, 32, 3286, 1048), size(640, 88)),
            Some((2006, 512)),
        );
    }

    #[test]
    fn reversing_the_monitor_order_keeps_the_primary_placement() {
        let monitors = [
            monitor(0, 171, 1366, 768, false),
            monitor(1366, 0, 1920, 1080, true),
        ];
        let mut reversed = monitors;
        reversed.reverse();

        let placement = |list: &[Monitor]| {
            let selected = select_monitor(list)?;
            let target = target_area(selected, Some(rect(0, 32, 3286, 1048)));
            centered_origin(target, size(640, 88))
        };

        assert_eq!(placement(&monitors), Some((2006, 512)));
        assert_eq!(placement(&reversed), placement(&monitors));
    }

    #[test]
    fn uses_a_single_monitor_without_a_primary_flag() {
        let only = monitor(0, 0, 1920, 1080, false);

        assert_eq!(select_monitor(&[only]), Some(only));
        assert_eq!(
            centered_origin(target_area(only, None), size(640, 88)),
            Some((640, 496)),
        );
    }

    #[test]
    fn rejects_a_single_zero_sized_monitor() {
        assert_eq!(select_monitor(&[monitor(0, 0, 0, 1080, true)]), None);
        assert_eq!(select_monitor(&[monitor(0, 0, 1920, 0, true)]), None);
    }

    #[test]
    fn rejects_multiple_monitors_without_a_primary() {
        let monitors = [
            monitor(0, 0, 1366, 768, false),
            monitor(1366, 0, 1920, 1080, false),
        ];

        assert_eq!(select_monitor(&monitors), None);
    }

    #[test]
    fn rejects_multiple_primary_monitors() {
        let monitors = [
            monitor(0, 0, 1366, 768, true),
            monitor(1366, 0, 1920, 1080, true),
        ];

        assert_eq!(select_monitor(&monitors), None);
    }

    #[test]
    fn rejects_a_multi_monitor_topology_with_an_unusable_monitor() {
        let monitors = [
            monitor(0, 0, 1366, 768, false),
            monitor(1366, 0, 1920, 1080, true),
            monitor(0, 0, 0, 0, false),
        ];

        assert_eq!(select_monitor(&monitors), None);
    }

    #[test]
    fn intersects_the_work_area_with_the_selected_monitor() {
        let primary = monitor(1366, 0, 1920, 1080, true);

        assert_eq!(
            target_area(primary, Some(rect(0, 32, 3286, 1048))),
            rect(1366, 32, 1920, 1048),
        );
        assert_eq!(
            target_area(primary, Some(rect(3000, 0, 1000, 1080))),
            rect(3000, 0, 286, 1080),
        );
    }

    #[test]
    fn falls_back_to_the_monitor_bounds_without_a_work_area() {
        let primary = monitor(1366, 0, 1920, 1080, true);

        assert_eq!(target_area(primary, None), rect(1366, 0, 1920, 1080));
    }

    #[test]
    fn falls_back_when_the_work_area_cannot_describe_the_monitor() {
        let primary = monitor(1366, 0, 1920, 1080, true);

        assert_eq!(
            target_area(primary, Some(rect(0, 0, 1366, 1080))),
            rect(1366, 0, 1920, 1080),
        );
        assert_eq!(
            target_area(primary, Some(rect(0, 0, 0, 1080))),
            rect(1366, 0, 1920, 1080),
        );
    }

    #[test]
    fn skips_a_palette_larger_than_the_primary_target() {
        let primary = monitor(1366, 0, 1920, 1080, true);
        let target = target_area(primary, Some(rect(0, 32, 3286, 1048)));

        assert_eq!(target, rect(1366, 32, 1920, 1048));
        assert_eq!(centered_origin(target, size(1921, 88)), None);
        assert_eq!(centered_origin(target, size(640, 1049)), None);
        assert_eq!(centered_origin(target, size(1920, 1048)), Some((1366, 32)));
    }

    #[test]
    fn requires_randr_one_five_or_newer() {
        assert!(!supports_monitors(1, 4));
        assert!(supports_monitors(1, 5));
        assert!(supports_monitors(1, 6));
        assert!(supports_monitors(2, 0));
    }

    #[test]
    fn centers_the_window_in_the_work_area() {
        let origin = centered_origin(rect(0, 32, 1920, 1168), size(640, 88));

        assert_eq!(origin, Some((640, 572)));
    }

    #[test]
    fn rounds_odd_remainders_down_to_whole_pixels() {
        let origin = centered_origin(rect(10, 20, 101, 51), size(40, 20));

        assert_eq!(origin, Some((40, 35)));
    }

    #[test]
    fn rejects_unusable_geometry() {
        assert_eq!(centered_origin(rect(0, 0, 0, 100), size(10, 10)), None);
        assert_eq!(centered_origin(rect(0, 0, 100, 100), size(0, 10)), None);
        assert_eq!(centered_origin(rect(0, 0, 100, 100), size(10, 0)), None);
    }

    #[test]
    fn selects_the_active_desktops_work_area() {
        let work_areas = [0, 32, 1920, 1168, 0, 32, 1920, 1080];

        assert_eq!(
            work_area_for(&work_areas, &[0, 0, 0, 0], 1),
            Some(rect(0, 32, 1920, 1080)),
        );
    }

    #[test]
    fn applies_the_workspace_viewport_offset() {
        assert_eq!(
            work_area_for(&[0, 0, 1000, 800], &[120, 40], 0),
            Some(rect(120, 40, 1000, 800)),
        );
    }

    #[test]
    fn defaults_missing_viewport_data_to_the_root_origin() {
        assert_eq!(
            work_area_for(&[0, 32, 1920, 1168], &[], 0),
            Some(rect(0, 32, 1920, 1168)),
        );
    }

    #[test]
    fn rejects_missing_or_unrepresentable_work_areas() {
        assert_eq!(work_area_for(&[0, 32, 1920], &[], 0), None);
        assert_eq!(work_area_for(&[u32::MAX, 0, 10, 10], &[], 0), None);
        assert_eq!(work_area_for(&[0, 32, 1920, 1168], &[], 1), None);
    }

    #[test]
    fn samples_only_viewable_clients() {
        assert!(is_viewable(MapState::VIEWABLE));
        assert!(!is_viewable(MapState::UNMAPPED));
        assert!(!is_viewable(MapState::UNVIEWABLE));
    }
}

#[cfg(test)]
mod opening_policy_tests {
    use super::focus::{self, Attempt, RestoreDecision, SkipReason};
    use super::geometry::{expected_client_size, monitors_fit_root, placement};
    use super::geometry::{Monitor, Rect, Size};
    use super::{LogicalSize, Placement};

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

    fn size(width: u32, height: u32) -> Size {
        Size { width, height }
    }

    #[test]
    fn rejects_monitors_that_do_not_fit_the_root() {
        let root = rect(0, 0, 3286, 1080);
        let monitors = [
            monitor(0, 0, 1366, 768, false),
            monitor(1366, 0, 1920, 1080, true),
        ];

        assert!(monitors_fit_root(&monitors, root));
        assert!(!monitors_fit_root(&monitors, rect(0, 0, 3200, 1080)));
        assert!(!monitors_fit_root(&[monitor(-1, 0, 100, 100, true)], root));
        assert!(!monitors_fit_root(
            &[monitor(0, 0, 100, 100, true)],
            rect(0, 0, 0, 1080)
        ));
    }

    #[test]
    fn converts_logical_dimensions_with_the_realized_scale() {
        assert_eq!(
            expected_client_size(
                LogicalSize {
                    width: 640,
                    height: 307,
                },
                1,
            ),
            Some(size(640, 307)),
        );
        assert_eq!(
            expected_client_size(
                LogicalSize {
                    width: 640,
                    height: 307,
                },
                2,
            ),
            Some(size(1280, 614)),
        );
        assert_eq!(
            expected_client_size(
                LogicalSize {
                    width: 0,
                    height: 307,
                },
                1,
            ),
            None,
        );
        assert_eq!(
            expected_client_size(
                LogicalSize {
                    width: 640,
                    height: 307,
                },
                0,
            ),
            None,
        );
        assert_eq!(
            expected_client_size(
                LogicalSize {
                    width: -1,
                    height: 307,
                },
                1,
            ),
            None,
        );
        assert_eq!(
            expected_client_size(
                LogicalSize {
                    width: i32::MAX,
                    height: 1,
                },
                2,
            ),
            None,
        );
    }

    #[test]
    fn strict_placement_rejects_oversized_or_unrepresentable_geometry() {
        assert_eq!(
            placement(rect(0, 0, 1920, 1080), size(640, 307)),
            Some(Placement {
                x: 640,
                y: 386,
                width: 640,
                height: 307,
            }),
        );
        assert_eq!(placement(rect(0, 0, 100, 100), size(101, 10)), None);
        assert_eq!(
            placement(rect(0, 0, 100_000, 100_000), size(65_536, 1)),
            None
        );
        assert_eq!(placement(rect(30_000, 0, 10_000, 100), size(1, 1)), None);
    }

    #[test]
    fn focus_attempt_takes_only_the_captured_focus() {
        assert_eq!(focus::attempt(7, 7, 7), Attempt::AlreadyFocused);
        assert_eq!(focus::attempt(7, 5, 5), Attempt::TakeFocus);
        assert_eq!(focus::attempt(7, 5, 9), Attempt::MovedElsewhere);
    }

    #[test]
    fn focus_concreteness_rejects_none_and_pointer_root() {
        assert_eq!(focus::concrete(0), None);
        assert_eq!(focus::concrete(1), None);
        assert_eq!(focus::concrete(2), Some(2));
    }

    #[test]
    fn restore_requires_own_focus_and_a_valid_saved_target() {
        assert_eq!(
            focus::restore_decision(7, Some(5), 9, true, true),
            RestoreDecision::Skip(SkipReason::OwnFocusLost),
        );
        assert_eq!(
            focus::restore_decision(7, None, 7, true, true),
            RestoreDecision::Skip(SkipReason::NoSavedFocus),
        );
        assert_eq!(
            focus::restore_decision(7, Some(7), 7, true, true),
            RestoreDecision::Skip(SkipReason::SavedWindowIsOwn),
        );
        assert_eq!(
            focus::restore_decision(7, Some(5), 7, false, true),
            RestoreDecision::Skip(SkipReason::SavedWindowNotViewable),
        );
        assert_eq!(
            focus::restore_decision(7, Some(5), 7, true, false),
            RestoreDecision::Skip(SkipReason::SavedWindowOnAnotherRoot),
        );
        assert_eq!(
            focus::restore_decision(7, Some(5), 7, true, true),
            RestoreDecision::Request(5),
        );
    }
}

#[cfg(test)]
mod focus_observation_tests {
    use std::collections::HashMap;

    use x11rb::protocol::xproto::{
        EventMask, FocusInEvent, MapState, NotifyDetail, NotifyMode, FOCUS_IN_EVENT,
        FOCUS_OUT_EVENT,
    };
    use x11rb::protocol::Event;

    use super::focus::{self, MAX_FOCUS_ANCESTRY_HOPS};
    use super::{observer_attributes, observer_setup_valid, PlacementError};

    fn ancestry(
        pairs: &[(u32, Option<u32>)],
    ) -> impl FnMut(u32) -> Result<Option<u32>, PlacementError> {
        let parents: HashMap<u32, Option<u32>> = pairs.iter().copied().collect();
        move |window| Ok(parents.get(&window).copied().flatten())
    }

    fn chain(start: u32, hops: usize) -> Vec<(u32, Option<u32>)> {
        (0..hops)
            .map(|step| {
                let window = start + step as u32;
                (window, Some(window + 1))
            })
            .collect()
    }

    fn focus_out(window: u32, mode: NotifyMode, sent: bool) -> Event {
        Event::FocusOut(FocusInEvent {
            response_type: if sent {
                FOCUS_OUT_EVENT | 0x80
            } else {
                FOCUS_OUT_EVENT
            },
            detail: NotifyDetail::ANCESTOR,
            sequence: 0,
            event: window,
            mode,
        })
    }

    #[test]
    fn accepts_the_own_window_and_bounded_descendants() {
        let own = 7;
        let root = 1;

        assert!(focus::contains(own, root, own, ancestry(&[])).unwrap());

        let direct = [(9, Some(own))];
        assert!(focus::contains(own, root, 9, ancestry(&direct)).unwrap());

        let deep = [(11, Some(9)), (9, Some(own))];
        assert!(focus::contains(own, root, 11, ancestry(&deep)).unwrap());
    }

    #[test]
    fn rejects_external_and_special_focus_targets() {
        let own = 7;
        let root = 1;
        let external = [(5, None)];

        assert!(!focus::contains(own, root, 5, ancestry(&external)).unwrap());
        assert!(!focus::contains(own, root, 0, ancestry(&[])).unwrap());
        assert!(!focus::contains(own, root, 1, ancestry(&[])).unwrap());
    }

    #[test]
    fn stops_at_the_ancestry_depth_bound() {
        let root = 1;
        let start = 1000;

        let at_bound_own = start + MAX_FOCUS_ANCESTRY_HOPS as u32;
        let at_bound = chain(start, MAX_FOCUS_ANCESTRY_HOPS);
        assert!(focus::contains(at_bound_own, root, start, ancestry(&at_bound)).unwrap());

        let beyond_own = start + MAX_FOCUS_ANCESTRY_HOPS as u32 + 1;
        let beyond = chain(start, MAX_FOCUS_ANCESTRY_HOPS + 1);
        assert!(!focus::contains(beyond_own, root, start, ancestry(&beyond)).unwrap());
    }

    #[test]
    fn terminates_on_cycles_and_propagates_ancestry_failure() {
        let cycle = [(20, Some(21)), (21, Some(20))];
        assert!(!focus::contains(7, 1, 20, ancestry(&cycle)).unwrap());

        let mut failing = |_| Err(PlacementError::FocusCheckFailed);
        assert_eq!(
            focus::contains(7, 1, 9, &mut failing),
            Err(PlacementError::FocusCheckFailed),
        );
    }

    #[test]
    fn accepts_every_server_generated_own_focus_out_mode() {
        for mode in [
            NotifyMode::NORMAL,
            NotifyMode::GRAB,
            NotifyMode::UNGRAB,
            NotifyMode::WHILE_GRABBED,
        ] {
            assert!(
                focus::is_focus_out_cue(&focus_out(7, mode, false), 7),
                "mode: {mode:?}",
            );
        }
    }

    #[test]
    fn rejects_sent_events_other_windows_and_other_events() {
        assert!(!focus::is_focus_out_cue(
            &focus_out(7, NotifyMode::NORMAL, true),
            7,
        ));
        assert!(!focus::is_focus_out_cue(
            &focus_out(8, NotifyMode::NORMAL, false),
            7,
        ));

        let focus_in = Event::FocusIn(FocusInEvent {
            response_type: FOCUS_IN_EVENT,
            detail: NotifyDetail::ANCESTOR,
            sequence: 0,
            event: 7,
            mode: NotifyMode::NORMAL,
        });
        assert!(!focus::is_focus_out_cue(&focus_in, 7));
    }

    #[test]
    fn observer_setup_requires_an_unmapped_window_with_focus_change_selected() {
        assert!(observer_setup_valid(
            MapState::UNMAPPED,
            EventMask::FOCUS_CHANGE,
        ));
        assert!(!observer_setup_valid(
            MapState::VIEWABLE,
            EventMask::FOCUS_CHANGE,
        ));
        assert!(!observer_setup_valid(
            MapState::UNMAPPED,
            EventMask::NO_EVENT,
        ));
        assert!(!observer_setup_valid(
            MapState::UNMAPPED,
            EventMask::STRUCTURE_NOTIFY,
        ));
    }

    #[test]
    fn observer_attributes_select_only_focus_change() {
        let attributes = observer_attributes();

        assert_eq!(attributes.event_mask, Some(EventMask::FOCUS_CHANGE));
        assert!(attributes.override_redirect.is_none());
        assert!(attributes.do_not_propogate_mask.is_none());
        assert!(attributes.background_pixmap.is_none());
        assert!(attributes.background_pixel.is_none());
    }
}
