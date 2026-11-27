//! Retained launcher palette.
//!
//! The palette owns the only window of the resident process. Opening,
//! checked placement, dismissal, application discovery, and the opt-in timing
//! probe live here; command semantics stay in `main` and `cli`, and ranking
//! stays in `results`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use crate::app_catalog::AppSnapshot;
use crate::browser_bridge::{
    BridgeCloseReason, BridgeRequest, BrowserBridge, BrowserDispatchOutcome, BrowserMutationRelay,
    IconTarget, LiveFaviconJob, LiveTabActionError, LiveTabs, LiveTabsStatus, MutationKind,
    SavedUrlCommands, SavedUrlCompletion, SavedUrlOpenError, TabActionReportResult,
};
use crate::browser_protocol::{ErrorCode, ResponseEnvelope, TabActionKind, TabActionOutcome};
use crate::catalog::{display_domain, Catalog, CatalogError, LaunchOrder};
use crate::catalog_forms::{
    accepted_launch_command, delete_action, enter_action, filter_manage_items, manage_items,
    saved_link_launch_command, settings_action, settings_items, space_action, AppForm,
    CatalogCommand, LinkEditForm, LinkForm, ManageAction, ManageItem, ManageKind, SettingsAction,
    SettingsItem, SettingsKind,
};
use crate::catalog_store::{icon_path, CatalogEvent, CatalogWorker, DiscoveryJob};
use crate::icon_http::{
    FaviconDiagnostics, FaviconTrace, IconDiscoveryEvent, IconFetchError, IconFetchEvent,
    IconHttpWorker, LiveFaviconRequest, LiveFaviconResult, LiveFaviconWorker,
};
use crate::icons::{LiveFavicon, MAX_LIVE_FAVICON_DIMENSION};
use crate::native_windows::{ActivationOutcome, WindowAdapter, WindowError, WindowModel};
use crate::results::{
    chooser_items, compose_entries, group_browser_rows, parse_query, plan_saved_url_enter,
    saved_url_choices, tab_entries, window_count_label, Entry, EntryAction, Navigator,
    NewTabIntent, QueryScope, SavedUrlConnection, SavedUrlEnter, SearchResults, SelectionKey,
    TabEntryInput, TabTarget, VisibleItem, WindowTarget, NO_RESULTS,
};
use crate::x11_placement::{
    self, LogicalSize, ObservedGeometry, Placement, PlacementError, Presentation,
};

const SEARCH_PLACEHOLDER: &str = "Search…";
const ESC_HINT: &str = "Esc to close";
const SAVED_CHOOSER_HINT: &str = "Enter to switch, Esc to go back";
const FORM_ESC_HINT: &str = "Esc cancels";
const MANAGE_ESC_HINT: &str = "Enter edit, Space pin, Delete remove, Esc close";
const SETTINGS_ESC_HINT: &str = "Enter choose, Esc close";
const RESET_CONFIRM_NOTICE: &str = "Press Enter again to reset launch counts";
const RESET_DONE_NOTICE: &str = "Launch counts reset";
const WINDOW_WIDTH: i32 = 640;
const CONTENT_SPACING: i32 = 8;
const CONTENT_MARGIN: i32 = 18;
const RESULTS_MAX_HEIGHT: i32 = 320;
const RESULT_ICON_SIZE: i32 = 18;
const PLACEMENT_DEBUG_ENV: &str = "TURBO_LAUNCHER_PLACEMENT_DEBUG";
const CATALOG_POLL_INTERVAL: Duration = Duration::from_millis(40);
/// The bridge poll stays active while the resident owns the private socket.
const BROWSER_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Upper bound on network jobs the palette is waiting to observe.
const NETWORK_PENDING_LIMIT: usize = 8;
const LOADING_SAVED_LINKS: &str = "Saved links are loading...";
const SAVING_NOTICE: &str = "Saving...";
const SAVED_NOTICE: &str = "Saved";
const REMOVING_NOTICE: &str = "Removing saved link...";
const REMOVED_NOTICE: &str = "Removed saved link";
const FETCHING_ICON_NOTICE: &str = "Fetching icon...";
const BRAVE_SAVED_NOTICE: &str = "Saved from Brave";
const BRAVE_UPDATED_NOTICE: &str = "Updated from Brave";
const BRAVE_REMOVED_NOTICE: &str = "Removed from Brave";
const LIVE_TABS_OFF: &str =
    "Live tabs are off. Turn on tab access in the Brave companion settings.";
const LIVE_TABS_LOADING: &str = "Live tabs are loading...";
const LIVE_TABS_REVOKED: &str =
    "Live tab access was revoked. Turn it on again in the Brave companion settings.";
const LIVE_TABS_DISCONNECTED: &str =
    "Live tabs disconnected. Reopen the Brave companion to reconnect.";
const LIVE_TABS_SWITCHING: &str = "Switching to tab...";
const LIVE_TABS_OPENING: &str = "Opening a new tab...";
const LIVE_TABS_STALE: &str = "That tab is no longer available";
const LIVE_TABS_UNAVAILABLE: &str = "Live tabs are unavailable";
const LIVE_TABS_BUSY: &str = "A live tab action is already pending";
const LIVE_TABS_FAILED: &str = "The live tab action failed";
const LIVE_TABS_SWITCHED: &str = "Switched to tab";
const LIVE_TABS_OPENED: &str = "Opened a new tab";
const SAVED_URL_OPENING: &str = "Opening in a new Brave tab...";
const SAVED_URL_OPENED: &str = "Opened in a new Brave tab";
const SAVED_URL_FAILED: &str = "Brave couldn't open the saved link";
const SAVED_URL_UNCERTAIN: &str = "The Brave connection closed before the new tab was confirmed";
const SAVED_URL_BUSY: &str = "A saved link is already opening in Brave";
const SAVED_URL_INCOMPATIBLE: &str =
    "The Brave companion is incompatible. Reload the extension and restart the launcher.";

/// Opt-in timing of one show cycle, from command receipt to a ready input.
///
/// Only durations are reported; typed text and window metadata never are.
#[derive(Default)]
pub struct Probe {
    requested_at: Cell<Option<Instant>>,
    mapped_reported: Cell<bool>,
    ready_reported: Cell<bool>,
}

impl Probe {
    /// Starts a new measurement cycle.
    pub fn note_request(&self) {
        self.requested_at.set(Some(Instant::now()));
        self.mapped_reported.set(false);
        self.ready_reported.set(false);
    }

    fn note_mapped(&self) {
        let Some(start) = self.requested_at.get() else {
            return;
        };
        if self.mapped_reported.get() {
            return;
        }
        self.mapped_reported.set(true);
        eprintln!("turbo-launcher timing: mapped={:.1}ms", millis_since(start));
    }

    fn note_ready(&self) {
        let Some(start) = self.requested_at.get() else {
            return;
        };
        if self.ready_reported.get() {
            return;
        }
        self.ready_reported.set(true);
        eprintln!("turbo-launcher timing: ready={:.1}ms", millis_since(start));
    }
}

fn millis_since(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1_000.0
}

/// Result of draining one readiness batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchDecision {
    KeepOpen,
    Dismiss,
}

/// Drains every currently buffered event, reporting whether any was a cue.
fn drain_available<F>(mut next: F) -> Result<bool, PlacementError>
where
    F: FnMut() -> Result<Option<bool>, PlacementError>,
{
    let mut cue = false;
    while let Some(is_cue) = next()? {
        cue |= is_cue;
    }
    Ok(cue)
}

/// Drains one batch and checks live focus at most once.
fn evaluate_batch<D, V>(mut next: D, mut owns_focus: V) -> Result<BatchDecision, PlacementError>
where
    D: FnMut() -> Result<Option<bool>, PlacementError>,
    V: FnMut() -> Result<bool, PlacementError>,
{
    if !drain_available(&mut next)? {
        return Ok(BatchDecision::KeepOpen);
    }
    if owns_focus()? {
        Ok(BatchDecision::KeepOpen)
    } else {
        Ok(BatchDecision::Dismiss)
    }
}

/// State shared by one opening's GLib readiness source.
struct ReadinessState {
    opening: u64,
    source: Option<glib::SourceId>,
    armed: bool,
}

impl Drop for ReadinessState {
    fn drop(&mut self) {
        self.armed = false;
        if let Some(source) = self.source.take() {
            source.remove();
        }
    }
}

/// A per-opening GLib fd watch.
///
/// A callback that returns `Break` clears the source id before GLib destroys
/// the source, so teardown never removes it a second time.
#[derive(Clone)]
struct ReadinessWatch {
    state: Rc<RefCell<ReadinessState>>,
}

impl ReadinessWatch {
    fn new(opening: u64) -> Self {
        Self {
            state: Rc::new(RefCell::new(ReadinessState {
                opening,
                source: None,
                armed: false,
            })),
        }
    }

    fn arm<F>(&self, fd: RawFd, mut action: F) -> Result<(), PlacementError>
    where
        F: FnMut() -> glib::ControlFlow + 'static,
    {
        if self.state.borrow().source.is_some() {
            return Err(PlacementError::ObservationFailed);
        }

        let weak = Rc::downgrade(&self.state);
        let opening = self.state.borrow().opening;
        let source = glib::unix_fd_add_local(fd, glib::IOCondition::IN, move |_, _| {
            let Some(state) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };

            {
                let mut state = state.borrow_mut();
                if !state.armed || state.opening != opening {
                    state.armed = false;
                    state.source = None;
                    return glib::ControlFlow::Break;
                }
            }

            let flow = action();
            if flow == glib::ControlFlow::Break {
                let mut state = state.borrow_mut();
                state.armed = false;
                state.source = None;
            }
            flow
        });

        let mut state = self.state.borrow_mut();
        state.source = Some(source);
        state.armed = true;
        Ok(())
    }

    fn stop(&self) {
        let mut state = self.state.borrow_mut();
        state.armed = false;
        if let Some(source) = state.source.take() {
            source.remove();
        }
    }

    #[cfg(test)]
    fn is_armed(&self) -> bool {
        self.state.borrow().armed
    }

    #[cfg(test)]
    fn has_source(&self) -> bool {
        self.state.borrow().source.is_some()
    }
}

/// Narrow event source consumed by one opening's watch.
///
/// Native observation and the local headless fixture use this same boundary,
/// so both run the same arm, drain, dispatch, and teardown path.
trait FocusEventSource {
    fn raw_fd(&self) -> RawFd;
    fn next_cue(&self) -> Result<Option<bool>, PlacementError>;
    fn owns_focus(&self) -> Result<bool, PlacementError>;
}

/// Production event source: passive observer plus the presentation check.
struct NativeFocusSource {
    observer: x11_placement::FocusObserver,
    presentation: Rc<RefCell<Option<Presentation>>>,
}

impl FocusEventSource for NativeFocusSource {
    fn raw_fd(&self) -> RawFd {
        self.observer.raw_fd()
    }

    fn next_cue(&self) -> Result<Option<bool>, PlacementError> {
        self.observer.next_cue()
    }

    fn owns_focus(&self) -> Result<bool, PlacementError> {
        verify_live_focus(&self.presentation)
    }
}

/// One opening's event source, readiness source, and hide/report outcomes.
struct FocusWatch<S: FocusEventSource> {
    opening: u64,
    readiness: ReadinessWatch,
    source: Rc<RefCell<Option<S>>>,
    hide: Rc<dyn Fn()>,
    report: Rc<dyn Fn(&PlacementError)>,
}

enum ArmOutcome {
    Armed,
    Lost,
}

impl<S: FocusEventSource + 'static> FocusWatch<S> {
    fn new(
        opening: u64,
        source: S,
        hide: Rc<dyn Fn()>,
        report: Rc<dyn Fn(&PlacementError)>,
    ) -> Self {
        Self {
            opening,
            readiness: ReadinessWatch::new(opening),
            source: Rc::new(RefCell::new(Some(source))),
            hide,
            report,
        }
    }

    /// Arms the readiness source, then drains buffered events. `Lost` means
    /// the palette was already hidden; errors leave cleanup to the caller.
    fn arm(shared: &Rc<RefCell<Option<Self>>>) -> Result<ArmOutcome, PlacementError> {
        let weak = Rc::downgrade(shared);
        let (opening, fd, source, hide, readiness) = {
            let borrowed = shared.borrow();
            let Some(watch) = borrowed.as_ref() else {
                return Err(PlacementError::ObservationFailed);
            };
            let source = watch.source.borrow();
            let Some(source) = source.as_ref() else {
                return Err(PlacementError::ObservationFailed);
            };
            (
                watch.opening,
                source.raw_fd(),
                watch.source.clone(),
                watch.hide.clone(),
                watch.readiness.clone(),
            )
        };

        readiness.arm(fd, move || {
            let Some(shared) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let (source, hide, report) = {
                let borrowed = shared.borrow();
                let Some(watch) = borrowed.as_ref() else {
                    return glib::ControlFlow::Break;
                };
                if watch.opening != opening {
                    return glib::ControlFlow::Break;
                }
                (
                    watch.source.clone(),
                    watch.hide.clone(),
                    watch.report.clone(),
                )
            };

            match evaluate_batch(
                || {
                    let source = source.borrow();
                    let Some(source) = source.as_ref() else {
                        return Err(PlacementError::ObservationFailed);
                    };
                    source.next_cue()
                },
                || {
                    let source = source.borrow();
                    let Some(source) = source.as_ref() else {
                        return Err(PlacementError::FocusCheckFailed);
                    };
                    source.owns_focus()
                },
            ) {
                Ok(BatchDecision::KeepOpen) => glib::ControlFlow::Continue,
                Ok(BatchDecision::Dismiss) => {
                    source.borrow_mut().take();
                    hide();
                    glib::ControlFlow::Break
                }
                Err(error) => {
                    source.borrow_mut().take();
                    hide();
                    report(&error);
                    glib::ControlFlow::Break
                }
            }
        })?;

        let decision = evaluate_batch(
            || {
                let source = source.borrow();
                let Some(source) = source.as_ref() else {
                    return Err(PlacementError::ObservationFailed);
                };
                source.next_cue()
            },
            || {
                let source = source.borrow();
                let Some(source) = source.as_ref() else {
                    return Err(PlacementError::FocusCheckFailed);
                };
                source.owns_focus()
            },
        )?;

        if decision == BatchDecision::Dismiss {
            stop_shared_focus_watch(shared);
            hide();
            return Ok(ArmOutcome::Lost);
        }

        Ok(ArmOutcome::Armed)
    }
}

/// Checks the live focus on the presentation connection.
fn verify_live_focus(
    presentation: &Rc<RefCell<Option<Presentation>>>,
) -> Result<bool, PlacementError> {
    let presentation = presentation.borrow();
    let Some(presentation) = presentation.as_ref() else {
        return Err(PlacementError::FocusCheckFailed);
    };
    presentation.owns_input_focus()
}

/// Reports one English focus reason without input or window metadata.
fn report_focus_failure(error: &PlacementError) {
    eprintln!("turbo-launcher focus: {error}");
}

/// Stops and releases one opening's event source exactly once.
fn stop_shared_focus_watch<S: FocusEventSource>(shared: &Rc<RefCell<Option<FocusWatch<S>>>>) {
    let watch = shared.borrow_mut().take();
    if let Some(watch) = watch {
        watch.readiness.stop();
        watch.source.borrow_mut().take();
    }
}

/// Opt-in placement diagnostics resolved once for this resident palette.
///
/// The environment is read when the palette is constructed; changing the flag
/// requires restarting the resident. Only stage names and geometry are logged.
#[derive(Default)]
struct PlacementDiagnostics;

impl PlacementDiagnostics {
    /// Enables diagnostics only for the exact opt-in value.
    fn from_environment() -> Option<Self> {
        let value = std::env::var(PLACEMENT_DEBUG_ENV).ok();
        placement_debug_enabled(value.as_deref()).then(Self::default)
    }

    /// Reports the checked pre-map target.
    fn prepared(&self, geometry: Placement) {
        eprintln!("{}", format_stage("prepared", geometry.into()));
    }

    /// Reports the single accepted post-map readback.
    fn presented(&self, geometry: ObservedGeometry) {
        eprintln!("{}", format_stage("presented", geometry.into()));
    }
}

/// Only the exact value `1` opts in; unset or other values stay silent.
fn placement_debug_enabled(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Geometry fields shared by the two debug stages.
struct StageGeometry {
    width: u32,
    height: u32,
    x: i32,
    y: i32,
}

impl From<Placement> for StageGeometry {
    fn from(placement: Placement) -> Self {
        Self {
            width: u32::from(placement.width),
            height: u32::from(placement.height),
            x: i32::from(placement.x),
            y: i32::from(placement.y),
        }
    }
}

impl From<ObservedGeometry> for StageGeometry {
    fn from(geometry: ObservedGeometry) -> Self {
        Self {
            width: geometry.width,
            height: geometry.height,
            x: geometry.x,
            y: geometry.y,
        }
    }
}

/// Stage-only diagnostic line; never includes typed text or window titles.
fn format_stage(stage: &'static str, geometry: StageGeometry) -> String {
    format!(
        "turbo-launcher placement: stage={stage} size={}x{} position={},{}",
        geometry.width, geometry.height, geometry.x, geometry.y,
    )
}

/// Reports exactly one failure reason to resident stderr.
fn report_failure(error: &PlacementError) {
    eprintln!("turbo-launcher placement: {error}");
}

/// Measured layout facts used to choose one opening's default size.
#[derive(Clone, Copy)]
struct LayoutMeasurement {
    minimum_width: i32,
    minimum_height: i32,
    natural_height: i32,
}

/// Keeps the established width unless GTK requires a larger minimum and uses
/// the natural height of that layout.
fn opening_logical_size(measurement: LayoutMeasurement) -> Option<LogicalSize> {
    if measurement.minimum_width < 0
        || measurement.minimum_height < 0
        || measurement.natural_height <= 0
    {
        return None;
    }

    let width = WINDOW_WIDTH.max(measurement.minimum_width);
    let height = measurement.natural_height.max(measurement.minimum_height);
    if width <= 0 || height <= 0 {
        return None;
    }

    Some(LogicalSize { width, height })
}

/// Measures the realized, undecorated GTK layout at the established width.
fn measure_opening(window: &gtk::Window) -> Option<LogicalSize> {
    let (minimum_width, _, _, _) = window.measure(gtk::Orientation::Horizontal, -1);
    let width = WINDOW_WIDTH.max(minimum_width);
    let (minimum_height, natural_height, _, _) = window.measure(gtk::Orientation::Vertical, width);
    opening_logical_size(LayoutMeasurement {
        minimum_width,
        minimum_height,
        natural_height,
    })
}

/// Retained EWMH connection plus the latest in-memory window snapshot.
struct WindowSource {
    adapter: Option<WindowAdapter>,
    model: WindowModel,
}

impl Default for WindowSource {
    fn default() -> Self {
        Self {
            adapter: None,
            model: WindowModel::unavailable(),
        }
    }
}

impl WindowSource {
    /// Refreshes only on a hidden opening, never during filtering.
    fn refresh(
        &mut self,
        own: Option<u32>,
        apps: &[crate::results::AppIdentity],
    ) -> Option<String> {
        if self.adapter.is_none() {
            match WindowAdapter::connect() {
                Ok(adapter) => self.adapter = Some(adapter),
                Err(error) => {
                    self.model = WindowModel::unavailable();
                    return Some(error.to_string());
                }
            }
        }

        let Some(adapter) = self.adapter.as_mut() else {
            self.model = WindowModel::unavailable();
            return Some(WindowError::Unavailable.to_string());
        };
        match adapter.snapshot(own, apps) {
            Ok(model) => {
                self.model = model;
                None
            }
            Err(error) => {
                if matches!(error, WindowError::Unavailable) {
                    self.adapter = None;
                }
                self.model = WindowModel::unavailable();
                Some(error.to_string())
            }
        }
    }

    fn entries(&self) -> &[Entry] {
        self.model.entries()
    }

    fn counts(&self) -> &std::collections::HashMap<String, usize> {
        self.model.counts()
    }

    fn is_available(&self) -> bool {
        self.model.is_available()
    }

    fn activate(&mut self, target: &WindowTarget, timestamp: Option<u32>) -> ActivationOutcome {
        match self.adapter.as_mut() {
            Some(adapter) => adapter.activate(target, timestamp),
            None => ActivationOutcome::Failed,
        }
    }
}

/// The single retained palette window.
pub struct Palette {
    window: gtk::Window,
    search_entry: gtk::SearchEntry,
    view: PaletteView,
    presentation: Rc<RefCell<Option<Presentation>>>,
    diagnostics: Option<PlacementDiagnostics>,
}

impl Palette {
    /// Builds the retained, initially hidden palette.
    pub fn new(application: &gtk::Application, probe: Option<Rc<Probe>>) -> Self {
        let window = build_window(application);
        let search_entry = build_search_entry();
        let results_list = build_results_list();
        let results_scroller = build_results_scroller(&results_list);
        let manage_list = build_results_list();
        let manage_scroller = build_results_scroller(&manage_list);
        let launch_error = build_launch_error();
        let window_status = build_window_status();
        let catalog_status = build_catalog_status();
        let live_status = build_window_status();
        let hint = build_hint(ESC_HINT);
        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::None);
        stack.add_named(&results_scroller, Some("results"));
        let (form_page, form) = build_form_page();
        stack.add_named(&form_page, Some("form"));
        stack.add_named(&manage_scroller, Some("manage"));
        stack.set_visible_child_name("results");
        window.set_child(Some(&build_content(
            &search_entry,
            &stack,
            &window_status,
            &catalog_status,
            &live_status,
            &launch_error,
            &hint,
        )));

        let presentation = Rc::new(RefCell::new(None));
        let focus_watch = Rc::new(RefCell::new(None));
        install_close_handler(&window, presentation.clone(), focus_watch.clone());
        let diagnostics = PlacementDiagnostics::from_environment();
        let favicon_diagnostics = crate::icon_http::favicon_diagnostics().clone();

        if let Some(probe) = probe {
            install_map_probe(&window, &probe);
            install_readiness_probe(&window, &search_entry, probe);
        }

        let snapshot = Rc::new(AppSnapshot::discover());
        let catalog_root = glib::user_data_dir().join("turbo-launcher");
        let view = PaletteView {
            window: window.clone(),
            search_entry: search_entry.clone(),
            results_list,
            results_scroller,
            launch_error,
            window_status,
            catalog_status,
            live_status,
            hint,
            stack,
            form,
            manage_list,
            manage_scroller,
            manage_syncing: Rc::new(Cell::new(false)),
            snapshot,
            windows: Rc::new(RefCell::new(WindowSource::default())),
            state: Rc::new(RefCell::new(ViewState::default())),
            syncing_selection: Rc::new(Cell::new(false)),
            updating_query: Rc::new(Cell::new(false)),
            presentation: presentation.clone(),
            focus_watch,
            next_opening: Rc::new(Cell::new(0)),
            favicon_diagnostics: favicon_diagnostics.clone(),
            catalog_worker: Rc::new(CatalogWorker::spawn(catalog_root.clone())),
            icon_worker: Rc::new(IconHttpWorker::spawn()),
            catalog_root,
            catalog: Rc::new(RefCell::new(CatalogState::default())),
            catalog_poll: Rc::new(RefCell::new(None)),
            catalog_outstanding: Rc::new(Cell::new(1)),
            network_outstanding: Rc::new(Cell::new(0)),
            icon_textures: Rc::new(RefCell::new(HashMap::new())),
            browser_bridge: Rc::new(BrowserBridge::start_default()),
            browser_poll: Rc::new(RefCell::new(None)),
            browser_mutations: Rc::new(RefCell::new(BrowserMutationRelay::default())),
            browser_icon_pending: Rc::new(RefCell::new(HashMap::new())),
            browser_icon_ticket: Rc::new(Cell::new(1 << 62)),
            live_tabs: Rc::new(RefCell::new(LiveTabs::default())),
            live_favicon_worker: Rc::new(LiveFaviconWorker::spawn()),
            live_icon_cache: Rc::new(RefCell::new(LiveFaviconCache::default())),
            live_icon_textures: Rc::new(RefCell::new(HashMap::new())),
            saved_urls: Rc::new(RefCell::new(SavedUrlCommands::default())),
        };
        install_search_handler(&view);
        install_keyboard_handler(&view);
        install_selection_sync(&view);
        install_manage_sync(&view);
        install_form_handlers(&view);
        install_escape_handler(&window, &view);
        view.begin_catalog();
        view.refresh();

        Self {
            window,
            search_entry,
            view,
            presentation,
            diagnostics,
        }
    }

    /// Presents the retained window with an empty, focused search field.
    ///
    /// Every hidden opening takes one fresh window snapshot, then prepares
    /// and checks the palette before GTK presents it. A repeated invocation
    /// while the palette is visible is ignored.
    pub fn present(&self) {
        if self.window.is_visible() {
            return;
        }

        self.view.stop_focus_watch();
        self.presentation.borrow_mut().take();

        gtk::prelude::WidgetExt::realize(&self.window);
        let Some(surface) = self.window.surface() else {
            report_failure(&PlacementError::NoSurface);
            return;
        };
        let own = x11_placement::client_window_id(&surface).ok();
        self.view.start_opening(own);

        let Some(logical) = measure_opening(&self.window) else {
            report_failure(&PlacementError::UnsupportedSizing);
            return;
        };
        self.window.set_default_size(logical.width, logical.height);
        let scale = self.window.scale_factor();

        let presentation = match x11_placement::prepare(&surface, logical, scale) {
            Ok(presentation) => presentation,
            Err(error) => {
                report_failure(&error);
                return;
            }
        };
        if let Some(diagnostics) = self.diagnostics.as_ref() {
            diagnostics.prepared(presentation.target());
        }

        let Some(own) = own else {
            report_failure(&PlacementError::InvalidWindow);
            return;
        };
        let observer = match x11_placement::FocusObserver::observe(own) {
            Ok(observer) => observer,
            Err(error) => {
                report_focus_failure(&error);
                return;
            }
        };

        self.search_entry.grab_focus();
        self.window.present();

        let observed = match presentation.verify_presented(&surface) {
            Ok(observed) => observed,
            Err(error) => {
                self.view.stop_focus_watch();
                let _ = presentation.restore_guarded();
                self.window.set_visible(false);
                report_failure(&error);
                return;
            }
        };
        if let Some(diagnostics) = self.diagnostics.as_ref() {
            diagnostics.presented(observed);
        }

        if let Err(error) = presentation.request_focus_once() {
            self.view.stop_focus_watch();
            let _ = presentation.restore_guarded();
            self.window.set_visible(false);
            report_failure(&error);
            return;
        }

        *self.presentation.borrow_mut() = Some(presentation);

        let opening = self.view.next_opening.get().wrapping_add(1);
        self.view.next_opening.set(opening);
        let window_for_hide = self.window.clone();
        let presentation_for_hide = self.presentation.clone();
        let hide: Rc<dyn Fn()> = Rc::new(move || {
            presentation_for_hide.borrow_mut().take();
            window_for_hide.set_visible(false);
        });
        let source = NativeFocusSource {
            observer,
            presentation: self.presentation.clone(),
        };
        let report: Rc<dyn Fn(&PlacementError)> = Rc::new(report_focus_failure);
        let watch = FocusWatch::new(opening, source, hide, report);
        *self.view.focus_watch.borrow_mut() = Some(watch);

        match FocusWatch::arm(&self.view.focus_watch) {
            Ok(ArmOutcome::Armed) | Ok(ArmOutcome::Lost) => {}
            Err(error) => {
                self.view.stop_focus_watch();
                self.presentation.borrow_mut().take();
                self.window.set_visible(false);
                report_focus_failure(&error);
            }
        }
    }
}

impl Drop for Palette {
    fn drop(&mut self) {
        self.view.stop_focus_watch();
        self.view.stop_catalog_poll();
    }
}

#[derive(Default)]
struct ViewState {
    results: SearchResults,
    items: Vec<VisibleItem>,
    navigator: Navigator,
    saved_chooser: Option<SavedChooserState>,
}

/// Saved-link chooser state kept while the user chooses among matching tabs.
struct SavedChooserState {
    saved_url: String,
    prior_query: String,
    prior_selection: Option<SelectionKey>,
}

/// Which surface the retained palette currently shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ViewMode {
    #[default]
    Results,
    AddLink,
    EditLink,
    AppIcon,
    Manage,
    Settings,
    SavedUrlChooser,
}

impl ViewMode {
    fn is_form(self) -> bool {
        matches!(self, Self::AddLink | Self::EditLink | Self::AppIcon)
    }

    /// The visible removal control belongs to an existing saved link only.
    fn shows_link_removal(self) -> bool {
        self == Self::EditLink
    }
}

/// What one committed catalog event may do to the current surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionDecision {
    KeepSurface,
    CloseSurface { focus_search: bool },
}

fn completion_matches(pending_request: Option<u64>, request: u64) -> bool {
    pending_request == Some(request)
}

/// A completion only closes the form it submitted; it focuses the search
/// field only while the window is visible, never while hidden or when a newer
/// form is present.
fn completion_decision(pending_request_matches: bool, window_visible: bool) -> CompletionDecision {
    if pending_request_matches {
        CompletionDecision::CloseSurface {
            focus_search: window_visible,
        }
    } else {
        CompletionDecision::KeepSurface
    }
}

/// In-memory published catalog plus form and management state.
#[derive(Default)]
struct CatalogState {
    catalog: Option<Catalog>,
    load_error: Option<String>,
    notice: Option<String>,
    mode: ViewMode,
    edit_original_url: Option<String>,
    app_desktop_id: Option<String>,
    pending_form_request: Option<u64>,
    pending_link_save: bool,
    form_ticket: u64,
    pending_icon_ticket: Option<u64>,
    pending_remote: Option<PendingRemoteForm>,
    automatic_requests: HashSet<u64>,
    remove_confirming: bool,
    pending_removal_request: Option<u64>,
    manage_selected: usize,
    delete_pending: Option<String>,
    settings_selected: usize,
    settings_reset_confirming: bool,
    count_requests: HashSet<u64>,
    pending_settings_request: Option<u64>,
    pending_settings_notice: Option<String>,
}

/// Effects the headless catalog handler leaves for the GTK layer.
enum CatalogEventOutcome {
    /// The event needs no snapshot or status change.
    Idle,
    /// The published snapshot should be refreshed.
    Continue {
        close_form: bool,
        discovery: Option<DiscoveryJob>,
        removed: bool,
    },
    /// A manual form save failed and needs its existing error surface.
    Failed {
        form_failed: bool,
        message: String,
        manage: bool,
    },
}

/// Applies one writer event to the shared state without touching GTK.
///
/// The palette and the local integration test use this same correlation and
/// trace decision; only the GTK effects differ.
fn handle_catalog_event(
    state: &mut CatalogState,
    event: CatalogEvent,
    diagnostics: &FaviconDiagnostics,
) -> CatalogEventOutcome {
    let discovery = scheduled_discovery(&event);
    match event {
        CatalogEvent::Loaded(Ok(catalog)) => {
            state.catalog = Some(catalog);
            state.load_error = None;
            CatalogEventOutcome::Continue {
                close_form: false,
                discovery: None,
                removed: false,
            }
        }
        CatalogEvent::Loaded(Err(error)) => {
            state.load_error = Some(error.to_string());
            state.catalog = None;
            CatalogEventOutcome::Continue {
                close_form: false,
                discovery: None,
                removed: false,
            }
        }
        CatalogEvent::Committed {
            request, catalog, ..
        } => {
            let automatic = take_automatic_request(&mut state.automatic_requests, request);
            if automatic {
                diagnostics.record(FaviconTrace::AttachCommitted);
            }
            state.catalog = Some(catalog);
            state.load_error = None;
            if state.count_requests.remove(&request) {
                return CatalogEventOutcome::Continue {
                    close_form: false,
                    discovery: None,
                    removed: false,
                };
            }
            let mut removed = false;
            if state.pending_removal_request == Some(request) {
                state.pending_removal_request = None;
                state.remove_confirming = false;
                removed = true;
            }
            let mut settings_notice = None;
            if state.pending_settings_request == Some(request) {
                state.pending_settings_request = None;
                settings_notice = state.pending_settings_notice.take();
            }
            if !automatic {
                state.notice = Some(if let Some(message) = settings_notice {
                    message
                } else if removed {
                    REMOVED_NOTICE.to_string()
                } else {
                    SAVED_NOTICE.to_string()
                });
            }
            let mut close_form = false;
            let mut link_save_committed = false;
            if completion_matches(state.pending_form_request, request) {
                state.pending_form_request = None;
                close_form = true;
                if state.pending_link_save {
                    state.pending_link_save = false;
                    link_save_committed = true;
                    diagnostics.record(FaviconTrace::SaveResultCommitted);
                }
            }
            if let Some(trace) = commit_discovery_trace(link_save_committed, discovery.as_ref()) {
                diagnostics.record(trace);
            }
            CatalogEventOutcome::Continue {
                close_form,
                discovery,
                removed,
            }
        }
        CatalogEvent::DiscoveryIgnored { request } => {
            state.automatic_requests.remove(&request);
            diagnostics.record(FaviconTrace::AttachIgnored);
            CatalogEventOutcome::Idle
        }
        CatalogEvent::Failed { request, error } => {
            if state.count_requests.remove(&request) {
                return CatalogEventOutcome::Idle;
            }
            if take_automatic_request(&mut state.automatic_requests, request) {
                diagnostics.record(FaviconTrace::AttachFailed);
                return CatalogEventOutcome::Idle;
            }
            if state.pending_settings_request == Some(request) {
                state.pending_settings_request = None;
                state.pending_settings_notice = None;
            }
            let mut form_failed = false;
            if state.pending_removal_request == Some(request) {
                state.pending_removal_request = None;
                state.remove_confirming = false;
                form_failed = true;
            }
            if completion_matches(state.pending_form_request, request) {
                state.pending_form_request = None;
                form_failed = true;
                if state.pending_link_save {
                    state.pending_link_save = false;
                    diagnostics.record(FaviconTrace::SaveResultFailed);
                }
            }
            if state.pending_form_request.is_none() {
                state.notice = None;
            }
            CatalogEventOutcome::Failed {
                form_failed,
                message: error.to_string(),
                manage: state.mode == ViewMode::Manage,
            }
        }
    }
}

/// Opens the inline removal confirmation only for the current edit session.
fn begin_removal(state: &mut CatalogState) -> bool {
    if state.mode != ViewMode::EditLink
        || state.edit_original_url.is_none()
        || state.pending_form_request.is_some()
        || state.pending_removal_request.is_some()
    {
        return false;
    }
    state.remove_confirming = true;
    true
}

/// Closes the inline confirmation without submitting any command.
fn cancel_removal(state: &mut CatalogState) -> bool {
    if !state.remove_confirming {
        return false;
    }
    state.remove_confirming = false;
    true
}

/// Consumes the inline confirmation and targets the stored edit identity.
fn take_removal_command(state: &mut CatalogState, draft: &LinkForm) -> Option<CatalogCommand> {
    if state.mode != ViewMode::EditLink
        || !state.remove_confirming
        || state.pending_removal_request.is_some()
    {
        return None;
    }
    let original_url = state.edit_original_url.clone()?;
    state.remove_confirming = false;
    Some(
        LinkEditForm {
            original_url,
            fields: draft.clone(),
        }
        .remove_command(),
    )
}

/// Captured form fields for one direct image URL import.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingRemoteForm {
    Add {
        name: String,
        url: String,
        icon_url: String,
        aliases: Vec<String>,
    },
    Update {
        original_url: String,
        name: String,
        url: String,
        icon_url: String,
        aliases: Vec<String>,
    },
    App {
        desktop_id: String,
        icon_url: String,
        aliases: Vec<String>,
    },
}

impl PendingRemoteForm {
    fn icon_url(&self) -> &str {
        match self {
            Self::Add { icon_url, .. }
            | Self::Update { icon_url, .. }
            | Self::App { icon_url, .. } => icon_url,
        }
    }

    fn into_command(self, icon_png: Vec<u8>) -> CatalogCommand {
        match self {
            Self::Add {
                name, url, aliases, ..
            } => CatalogCommand::AddLinkIcon {
                name,
                url,
                icon_png,
                aliases,
            },
            Self::Update {
                original_url,
                name,
                url,
                aliases,
                ..
            } => CatalogCommand::UpdateLinkIcon {
                original_url,
                name,
                url,
                icon_png,
                aliases: Some(aliases),
            },
            Self::App {
                desktop_id,
                aliases,
                ..
            } => CatalogCommand::SetAppIconBytes {
                desktop_id,
                icon_png,
                aliases,
            },
        }
    }
}

fn remote_ticket_matches(pending: Option<u64>, ticket: u64) -> bool {
    pending == Some(ticket)
}

/// Bounded accounting for direct fetches and automatic discoveries.
fn pending_begin(pending: &Cell<usize>) -> bool {
    let count = pending.get();
    if count >= NETWORK_PENDING_LIMIT {
        return false;
    }
    pending.set(count + 1);
    true
}

fn pending_finish(pending: &Cell<usize>) {
    pending.set(pending.get().saturating_sub(1));
}

fn pending_reset(pending: &Cell<usize>) {
    pending.set(0);
}

fn pending_is_idle(pending: &Cell<usize>) -> bool {
    pending.get() == 0
}

/// A discovery attempt is scheduled only by a successfully committed save.
fn scheduled_discovery(event: &CatalogEvent) -> Option<DiscoveryJob> {
    match event {
        CatalogEvent::Committed { discovery, .. } => discovery.clone(),
        CatalogEvent::Loaded(_) | CatalogEvent::DiscoveryIgnored { .. } => None,
        CatalogEvent::Failed { .. } => None,
    }
}

/// Only add and edit link forms submit a favicon-eligible save.
fn link_save_submit_trace(mode: ViewMode) -> Option<FaviconTrace> {
    match mode {
        ViewMode::AddLink => Some(FaviconTrace::SaveSubmitAdd),
        ViewMode::EditLink => Some(FaviconTrace::SaveSubmitEdit),
        ViewMode::Results
        | ViewMode::AppIcon
        | ViewMode::Manage
        | ViewMode::Settings
        | ViewMode::SavedUrlChooser => None,
    }
}

/// Binds one accepted link save to the open form and reports the queue result.
fn note_link_save(state: &mut CatalogState, request: u64, diagnostics: &FaviconDiagnostics) {
    state.pending_form_request = Some(request);
    state.pending_link_save = true;
    diagnostics.record(FaviconTrace::SaveResultQueued);
}

/// Enqueues one bounded discovery without changing normal capacity accounting.
fn enqueue_discovery(
    worker: &IconHttpWorker,
    pending: &Cell<usize>,
    job: DiscoveryJob,
    diagnostics: &FaviconDiagnostics,
) -> bool {
    if !pending_begin(pending) {
        diagnostics.record(FaviconTrace::DiscoveryRefused);
        return false;
    }
    match worker.submit_discovery(job.ticket, job.url) {
        Ok(()) => {
            diagnostics.record(FaviconTrace::DiscoveryEnqueued);
            true
        }
        Err(_) => {
            pending_finish(pending);
            diagnostics.record(FaviconTrace::DiscoveryRefused);
            false
        }
    }
}

/// Enqueues one automatic attachment and returns its writer request.
fn enqueue_automatic_attach(
    worker: &CatalogWorker,
    state: &mut CatalogState,
    command: CatalogCommand,
    diagnostics: &FaviconDiagnostics,
) -> Option<u64> {
    match worker.submit(command) {
        Ok(request) => {
            state.automatic_requests.insert(request);
            diagnostics.record(FaviconTrace::AttachQueued);
            Some(request)
        }
        Err(_) => {
            diagnostics.record(FaviconTrace::AttachRefused);
            None
        }
    }
}

/// A rejected link form is reported without the field error itself.
fn link_save_invalid_trace(submit_trace: Option<FaviconTrace>) -> Option<FaviconTrace> {
    submit_trace.map(|_| FaviconTrace::SaveResultInvalid)
}

/// A committed link save always reports scheduling, without guessing why not.
fn commit_discovery_trace(
    link_save: bool,
    discovery: Option<&DiscoveryJob>,
) -> Option<FaviconTrace> {
    link_save.then_some(if discovery.is_some() {
        FaviconTrace::DiscoveryScheduled
    } else {
        FaviconTrace::DiscoveryNotScheduled
    })
}

/// Successful discovery bytes become the guarded writer attachment; failures
/// keep the existing link and icon and are never retried automatically.
fn discovery_attach(event: IconDiscoveryEvent) -> Option<CatalogCommand> {
    match event {
        IconDiscoveryEvent::Completed {
            ticket,
            url,
            result,
        } => result
            .ok()
            .map(|icon| CatalogCommand::AttachDiscoveredIcon {
                ticket,
                url,
                icon_png: icon.bytes,
            }),
    }
}

/// Automatic commits never replace the user-facing save notice or error.
fn take_automatic_request(automatic: &mut HashSet<u64>, request: u64) -> bool {
    automatic.remove(&request)
}

#[derive(Clone)]
struct FormWidgets {
    title: gtk::Label,
    name_label: gtk::Label,
    name_entry: gtk::Entry,
    url_label: gtk::Label,
    url_entry: gtk::Entry,
    alias_view: gtk::TextView,
    icon_entry: gtk::Entry,
    icon_url_entry: gtk::Entry,
    save_button: gtk::Button,
    remove_button: gtk::Button,
    restore_button: gtk::Button,
    cancel_button: gtk::Button,
    remove_confirm_box: gtk::Box,
    remove_confirm_label: gtk::Label,
    remove_confirm_button: gtk::Button,
    remove_keep_button: gtk::Button,
    hint: gtk::Label,
}

impl FormWidgets {
    fn set_pending(&self, pending: bool) {
        self.save_button.set_sensitive(!pending);
        self.remove_button
            .set_sensitive(!pending && !self.remove_confirm_box.is_visible());
        self.restore_button.set_sensitive(!pending);
        self.remove_confirm_button.set_sensitive(!pending);
        self.remove_keep_button.set_sensitive(!pending);
        self.name_entry.set_sensitive(!pending);
        self.url_entry.set_sensitive(!pending);
        self.alias_view.set_sensitive(!pending);
        self.icon_entry.set_sensitive(!pending);
        self.icon_url_entry.set_sensitive(!pending);
    }

    fn show_link_fields(&self, visible: bool) {
        for widget in [
            self.name_label.upcast_ref::<gtk::Widget>(),
            self.name_entry.upcast_ref::<gtk::Widget>(),
            self.url_label.upcast_ref::<gtk::Widget>(),
            self.url_entry.upcast_ref::<gtk::Widget>(),
        ] {
            widget.set_visible(visible);
        }
    }

    /// Hidden search aliases stay editable in both saved-link and app forms.
    fn alias_text(&self) -> String {
        let buffer = self.alias_view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string()
    }

    fn set_alias_text(&self, text: &str) {
        self.alias_view.buffer().set_text(text);
    }

    /// The removal action never appears in add or app forms.
    fn show_remove_action(&self, visible: bool) {
        self.remove_button.set_visible(visible);
        if !visible {
            self.show_remove_confirmation(false);
        }
    }

    fn show_remove_confirmation(&self, visible: bool) {
        self.remove_confirm_box.set_visible(visible);
        self.remove_button
            .set_sensitive(!visible && self.save_button.is_sensitive());
    }
}

type PaletteFocusWatch = FocusWatch<NativeFocusSource>;

#[derive(Clone)]
struct PaletteView {
    window: gtk::Window,
    search_entry: gtk::SearchEntry,
    results_list: gtk::ListBox,
    results_scroller: gtk::ScrolledWindow,
    launch_error: gtk::Label,
    window_status: gtk::Label,
    catalog_status: gtk::Label,
    live_status: gtk::Label,
    hint: gtk::Label,
    stack: gtk::Stack,
    form: FormWidgets,
    manage_list: gtk::ListBox,
    manage_scroller: gtk::ScrolledWindow,
    manage_syncing: Rc<Cell<bool>>,
    snapshot: Rc<AppSnapshot>,
    windows: Rc<RefCell<WindowSource>>,
    state: Rc<RefCell<ViewState>>,
    syncing_selection: Rc<Cell<bool>>,
    updating_query: Rc<Cell<bool>>,
    presentation: Rc<RefCell<Option<Presentation>>>,
    focus_watch: Rc<RefCell<Option<PaletteFocusWatch>>>,
    next_opening: Rc<Cell<u64>>,
    catalog_root: PathBuf,
    catalog_worker: Rc<CatalogWorker>,
    icon_worker: Rc<IconHttpWorker>,
    favicon_diagnostics: FaviconDiagnostics,
    catalog: Rc<RefCell<CatalogState>>,
    catalog_poll: Rc<RefCell<Option<glib::SourceId>>>,
    catalog_outstanding: Rc<Cell<usize>>,
    network_outstanding: Rc<Cell<usize>>,
    icon_textures: Rc<RefCell<HashMap<String, Option<gdk::Texture>>>>,
    browser_bridge: Rc<BrowserBridge>,
    browser_poll: Rc<RefCell<Option<glib::SourceId>>>,
    browser_mutations: Rc<RefCell<BrowserMutationRelay>>,
    browser_icon_pending: Rc<RefCell<HashMap<u64, PendingBrowserIcon>>>,
    browser_icon_ticket: Rc<Cell<u64>>,
    live_tabs: Rc<RefCell<LiveTabs>>,
    live_favicon_worker: Rc<LiveFaviconWorker>,
    live_icon_cache: Rc<RefCell<LiveFaviconCache>>,
    live_icon_textures: Rc<RefCell<HashMap<LiveFaviconKey, gdk::Texture>>>,
    saved_urls: Rc<RefCell<SavedUrlCommands>>,
}

/// One explicit icon URL fetch waiting to become a catalog command.
struct PendingBrowserIcon {
    request_id: u64,
    target: IconTarget,
    reply: SyncSender<ResponseEnvelope>,
}

impl PaletteView {
    /// Loads one fresh snapshot, clears the query and any form, and selects
    /// the first actionable row from the top for this opening.
    fn start_opening(&self, own: Option<u32>) {
        self.load_windows(own);
        self.reset_catalog_surface();
        {
            let mut state = self.state.borrow_mut();
            state.navigator.reset();
            state.saved_chooser = None;
        }
        self.updating_query.set(true);
        self.search_entry.set_text("");
        self.updating_query.set(false);
        self.refresh();
        reset_scroll(&self.results_scroller);
        reset_scroll(&self.manage_scroller);
    }

    /// Takes the one fresh snapshot used by filtering until the next opening.
    fn refresh_windows(&self, own: Option<u32>) {
        self.load_windows(own);
        self.refresh();
    }

    fn load_windows(&self, own: Option<u32>) {
        let identities = self.snapshot.identities();
        let status = self.windows.borrow_mut().refresh(own, &identities);
        let available = self.windows.borrow().is_available();
        let status = status.or_else(|| (!available).then(|| WindowError::Unavailable.to_string()));
        self.set_window_status(status);
    }

    fn set_window_status(&self, message: Option<String>) {
        match message {
            Some(message) => {
                self.window_status.set_text(&message);
                self.window_status.set_visible(true);
            }
            None => self.window_status.set_visible(false),
        }
    }

    fn reset_catalog_surface(&self) {
        {
            let mut catalog = self.catalog.borrow_mut();
            catalog.mode = ViewMode::Results;
            catalog.notice = None;
            catalog.edit_original_url = None;
            catalog.app_desktop_id = None;
            catalog.pending_form_request = None;
            catalog.pending_link_save = false;
            catalog.form_ticket = catalog.form_ticket.wrapping_add(1);
            catalog.pending_icon_ticket = None;
            catalog.pending_remote = None;
            catalog.remove_confirming = false;
            catalog.pending_removal_request = None;
            catalog.manage_selected = 0;
            catalog.delete_pending = None;
            catalog.settings_selected = 0;
            catalog.settings_reset_confirming = false;
            catalog.pending_settings_request = None;
            catalog.pending_settings_notice = None;
        }
        self.stack.set_visible_child_name("results");
        self.search_entry.set_visible(true);
        self.form.set_pending(false);
        self.form
            .show_remove_action(ViewMode::Results.shows_link_removal());
        self.set_hint(ESC_HINT);
    }

    fn refresh(&self) {
        let input = self.search_entry.text().to_string();
        let parsed = parse_query(&input);
        let mode = self.catalog.borrow().mode;
        if mode.is_form() {
            return;
        }
        if mode == ViewMode::SavedUrlChooser {
            self.render_saved_url_chooser(true);
            self.render_catalog_status();
            return;
        }

        match parsed.scope {
            QueryScope::Add => {
                self.enter_add_form(&parsed.text);
                return;
            }
            QueryScope::Manage => {
                self.show_manage(&parsed.text);
                return;
            }
            QueryScope::Settings => {
                self.show_settings();
                return;
            }
            QueryScope::All | QueryScope::Windows | QueryScope::Tabs => {}
        }

        if matches!(mode, ViewMode::Manage | ViewMode::Settings) {
            self.catalog.borrow_mut().mode = ViewMode::Results;
            self.stack.set_visible_child_name("results");
            self.set_hint(ESC_HINT);
        }
        self.render_results(parsed.scope, &parsed.text);
        self.render_catalog_status();
        self.render_live_status(parsed.scope);
    }

    fn render_results(&self, scope: QueryScope, text: &str) {
        let live_status = self.live_tabs.borrow().status();
        if scope == QueryScope::Tabs && live_status != LiveTabsStatus::Active {
            let mut state = self.state.borrow_mut();
            state.results = SearchResults::default();
            state.items = Vec::new();
            self.render(&mut state);
            return;
        }

        let entries = {
            let windows = self.windows.borrow();
            let counts = windows.counts().clone();
            let mut window_entries = windows.entries().to_vec();
            drop(windows);
            if let Some(catalog) = self.catalog.borrow().catalog.as_ref() {
                catalog.decorate_app_entries(&mut window_entries);
            }
            match scope {
                QueryScope::Windows => window_entries,
                QueryScope::Tabs => self.live_tab_entries(),
                QueryScope::All | QueryScope::Add | QueryScope::Manage | QueryScope::Settings => {
                    let mut app_entries = self.snapshot.entries_with_open_counts(&counts);
                    if let Some(catalog) = self.catalog.borrow().catalog.as_ref() {
                        catalog.decorate_app_entries(&mut app_entries);
                        app_entries.extend(catalog.link_entries());
                    }
                    let entries = compose_entries(&window_entries, &app_entries, text);
                    group_browser_rows(entries, &self.live_tab_entries(), text)
                }
            }
        };

        let mut state = self.state.borrow_mut();
        let order = self
            .catalog
            .borrow()
            .catalog
            .as_ref()
            .map(|catalog| catalog.launch_order)
            .unwrap_or_default();
        state.results = match order {
            LaunchOrder::MostOpened => SearchResults::search(&entries, text),
            LaunchOrder::CurrentOrder => SearchResults::search_in_current_order(&entries, text),
        };
        state.items = state.results.visible_items();
        self.render(&mut state);
    }

    fn live_tab_inputs(&self) -> Vec<TabEntryInput> {
        let live = self.live_tabs.borrow();
        let catalog = self.catalog.borrow();
        let links = catalog
            .catalog
            .as_ref()
            .map(|catalog| catalog.links.as_slice())
            .unwrap_or(&[]);
        let generation = live.generation();
        live.active_tabs()
            .iter()
            .map(|tab| {
                let saved = links.iter().find(|link| link.url == tab.url);
                TabEntryInput {
                    generation,
                    tab_id: tab.tab_id,
                    window_id: tab.window_id,
                    title: tab.title.clone(),
                    url: tab.url.clone(),
                    domain: display_domain(&tab.url),
                    saved_name: saved.map(|link| link.name.clone()),
                    saved_aliases: saved.map(|link| link.aliases.clone()).unwrap_or_default(),
                }
            })
            .collect()
    }

    fn live_tab_entries(&self) -> Vec<Entry> {
        tab_entries(&self.live_tab_inputs())
    }

    fn render_live_status(&self, scope: QueryScope) {
        let live = self.live_tabs.borrow();
        let message = live_tabs_message(live.status(), scope, live.active_tabs().len());
        drop(live);
        match message {
            Some(message) => {
                self.live_status.set_text(&message);
                self.live_status.set_visible(true);
            }
            None => self.live_status.set_visible(false),
        }
    }

    fn render(&self, state: &mut ViewState) {
        self.render_with(state, false);
    }

    /// Renders current items. A chooser refresh keeps only the existing
    /// selection and never replaces a vanished row implicitly.
    fn render_with(&self, state: &mut ViewState, keep_selection_only: bool) {
        self.syncing_selection.set(true);
        while let Some(child) = self.results_list.first_child() {
            self.results_list.remove(&child);
        }
        for item in &state.items {
            self.results_list.append(&self.build_row(item));
        }
        self.syncing_selection.set(false);

        let actionable = if keep_selection_only {
            state.navigator.reconcile_existing(&state.items)
        } else {
            state.navigator.reconcile(&state.items)
        };
        let visible_index = actionable
            .and_then(|actionable_index| visible_index_of(&state.items, actionable_index));
        let row = visible_index.and_then(|index| self.results_list.row_at_index(index as i32));
        self.apply_selection(row.as_ref());
        if let Some(row) = row {
            reveal_results_row(&self.results_scroller, &self.results_list, &row);
        }
        self.clear_launch_error();
    }

    fn move_selection(&self, delta: isize) {
        let row = {
            let mut state = self.state.borrow_mut();
            let ViewState {
                navigator, items, ..
            } = &mut *state;
            navigator
                .move_by(items, delta)
                .and_then(|actionable_index| visible_index_of(items, actionable_index))
                .and_then(|index| self.results_list.row_at_index(index as i32))
        };

        self.apply_selection(row.as_ref());
        if let Some(row) = row {
            reveal_results_row(&self.results_scroller, &self.results_list, &row);
        }
    }

    fn activate_selected(&self, timestamp: Option<u32>, new_tab: bool) {
        let selected = self.state.borrow().navigator.selected().cloned();
        let Some(SelectionKey::Entry(id)) = selected else {
            return;
        };
        let Some(entry) = self.entry_for(&id) else {
            return;
        };
        if new_tab {
            match entry.new_tab_intent() {
                Some(NewTabIntent::LiveTab(target)) => {
                    self.activate_live_tab(target.clone(), TabActionKind::NewTab);
                    return;
                }
                Some(NewTabIntent::SavedUrl(url)) => {
                    self.open_saved_url_in_new_tab(url);
                    return;
                }
                None => {}
            }
        }
        match entry.action.clone() {
            EntryAction::ActivateTab(target) => {
                self.activate_live_tab(target, TabActionKind::Switch);
            }
            _ if new_tab => self.show_open_another_unavailable(),
            EntryAction::LaunchApp => self.launch(&entry),
            EntryAction::ActivateWindow(target) => {
                self.activate_window(&target, timestamp);
            }
            EntryAction::OpenUrl(url) => self.enter_saved_url(&url),
        }
    }

    fn activate_live_tab(&self, target: TabTarget, kind: TabActionKind) {
        match self.live_tabs.borrow_mut().queue_action(kind, target) {
            Ok(_) => self.set_catalog_notice(match kind {
                TabActionKind::Switch => LIVE_TABS_SWITCHING,
                TabActionKind::NewTab => LIVE_TABS_OPENING,
            }),
            Err(LiveTabActionError::Unavailable) => self.show_launch_error(LIVE_TABS_UNAVAILABLE),
            Err(LiveTabActionError::Stale) => {
                self.refresh();
                self.show_launch_error(LIVE_TABS_STALE);
            }
            Err(LiveTabActionError::Busy) => self.show_launch_error(LIVE_TABS_BUSY),
        }
    }

    fn launch(&self, entry: &Entry) {
        match self.snapshot.launch(&entry.id) {
            Ok(()) => {
                if let Some(command) = accepted_launch_command(entry, true) {
                    self.submit_count(command);
                }
                self.hide_without_restore();
            }
            Err(message) => self.show_launch_error(&format!("{message}: {}", entry.label)),
        }
    }

    /// Opens a stored URL through the system browser; never claims a new tab.
    fn open_url(&self, url: &str) {
        match gio::AppInfo::launch_default_for_uri(url, None::<&gio::AppLaunchContext>) {
            Ok(()) => {
                self.count_saved_link_launch(url);
                self.hide_without_restore();
            }
            Err(error) => self.show_launch_error(&format!("Couldn't open the link: {error}")),
        }
    }

    /// Explicit Ctrl+Enter from a saved link: one command-only new tab when a
    /// compatible worker is connected, otherwise the ordinary system opening.
    /// This never reads tab metadata.
    fn open_saved_url_in_new_tab(&self, url: &str) {
        let saved = {
            let catalog = self.catalog.borrow();
            catalog
                .catalog
                .as_ref()
                .is_some_and(|catalog| saved_link_launch_command(catalog, url).is_some())
        };
        if !saved {
            // The row's action must come from the committed saved catalog.
            self.open_url(url);
            return;
        }
        match self.saved_urls.borrow_mut().queue(url.to_string()) {
            Ok(_) => self.set_catalog_notice(SAVED_URL_OPENING),
            Err(SavedUrlOpenError::Disconnected) => self.open_url(url),
            Err(SavedUrlOpenError::Busy) => self.show_launch_error(SAVED_URL_BUSY),
            Err(SavedUrlOpenError::Incompatible) => {
                self.show_launch_error(SAVED_URL_INCOMPATIBLE);
            }
        }
    }

    /// Enter on a saved link: reuse a live tab when the opted-in inventory can
    /// be checked, otherwise explain the gate. Only a disconnected bridge may
    /// fall back to the ordinary system opening.
    fn enter_saved_url(&self, url: &str) {
        let saved = {
            let catalog = self.catalog.borrow();
            catalog
                .catalog
                .as_ref()
                .is_some_and(|catalog| saved_link_launch_command(catalog, url).is_some())
        };
        if !saved {
            self.open_url(url);
            return;
        }

        let connection = {
            let saved_urls = self.saved_urls.borrow();
            if saved_urls.is_connected() {
                SavedUrlConnection::Connected
            } else if saved_urls.is_incompatible() {
                SavedUrlConnection::Incompatible
            } else {
                SavedUrlConnection::Disconnected
            }
        };
        let inventory = self.live_tabs.borrow().status();
        let ready = inventory == LiveTabsStatus::Active;
        let inputs = if ready {
            self.live_tab_inputs()
        } else {
            Vec::new()
        };

        match plan_saved_url_enter(url, connection, ready, &inputs) {
            SavedUrlEnter::OpenNormally => self.open_url(url),
            SavedUrlEnter::Incompatible => self.show_launch_error(SAVED_URL_INCOMPATIBLE),
            SavedUrlEnter::InventoryUnavailable => {
                self.show_launch_error(saved_url_inventory_message(inventory));
            }
            SavedUrlEnter::OpenSavedUrl => self.open_saved_url_in_new_tab(url),
            SavedUrlEnter::Switch(target) => {
                self.activate_live_tab(target, TabActionKind::Switch);
            }
            SavedUrlEnter::Choose => self.enter_saved_url_chooser(url),
        }
    }

    fn enter_saved_url_chooser(&self, url: &str) {
        let prior_query = self.search_entry.text().to_string();
        let prior_selection = self.state.borrow().navigator.selected().cloned();
        {
            let mut state = self.state.borrow_mut();
            state.saved_chooser = Some(SavedChooserState {
                saved_url: url.to_string(),
                prior_query,
                prior_selection,
            });
            state.navigator.reset();
        }
        self.catalog.borrow_mut().mode = ViewMode::SavedUrlChooser;
        self.updating_query.set(true);
        self.search_entry.set_text("");
        self.updating_query.set(false);
        self.set_hint(SAVED_CHOOSER_HINT);
        self.render_saved_url_chooser(false);
    }

    /// Rebuilds the chooser from the current opted-in snapshot. A refresh keeps
    /// the exact selected identity only while it still exists.
    fn render_saved_url_chooser(&self, keep_selection_only: bool) {
        let saved_url = self
            .state
            .borrow()
            .saved_chooser
            .as_ref()
            .map(|chooser| chooser.saved_url.clone());
        let Some(saved_url) = saved_url else {
            return;
        };
        let inputs = self.live_tab_inputs();
        let items = chooser_items(saved_url_choices(&saved_url, &inputs));
        let mut state = self.state.borrow_mut();
        state.results = SearchResults::default();
        state.items = items;
        self.render_with(&mut state, keep_selection_only);
    }

    /// Escape from the chooser restores the exact query and prior selection.
    fn leave_saved_url_chooser(&self) {
        let chooser = self.state.borrow_mut().saved_chooser.take();
        let Some(chooser) = chooser else {
            self.catalog.borrow_mut().mode = ViewMode::Results;
            self.refresh();
            return;
        };
        self.catalog.borrow_mut().mode = ViewMode::Results;
        self.set_hint(ESC_HINT);
        {
            let mut state = self.state.borrow_mut();
            state.navigator.reset();
            if let Some(selection) = chooser.prior_selection {
                state.navigator.select(selection);
            }
        }
        self.updating_query.set(true);
        self.search_entry.set_text(&chooser.prior_query);
        self.updating_query.set(false);
        self.refresh();
    }

    /// Activates only the selected chooser row. A missing or stale selection is
    /// never replaced by another row and never opens the saved URL.
    fn activate_chooser_selected(&self, new_tab: bool) {
        let selected = self.state.borrow().navigator.selected().cloned();
        let Some(SelectionKey::Entry(id)) = selected else {
            return;
        };
        let Some(entry) = self.entry_for(&id) else {
            return;
        };
        let EntryAction::ActivateTab(target) = entry.action.clone() else {
            return;
        };
        let kind = if new_tab {
            TabActionKind::NewTab
        } else {
            TabActionKind::Switch
        };
        self.activate_live_tab(target, kind);
    }

    /// Applies one command-only saved-URL completion exactly once.
    fn apply_saved_url_completion(&self, completion: SavedUrlCompletion) {
        match completion {
            SavedUrlCompletion::Opened { url } => {
                self.clear_catalog_notice();
                self.set_catalog_notice(SAVED_URL_OPENED);
                self.hide_without_restore();
                self.count_saved_link_launch(&url);
            }
            SavedUrlCompletion::Failed { .. } => {
                self.show_launch_error(SAVED_URL_FAILED);
            }
            SavedUrlCompletion::Disconnected { url } => {
                // No command was delivered, so the ordinary opening is safe.
                self.open_url(&url);
            }
            SavedUrlCompletion::Uncertain { .. } => {
                // Brave may already have opened the tab; never fall back.
                self.show_launch_error(SAVED_URL_UNCERTAIN);
            }
        }
    }

    fn activate_window(&self, target: &WindowTarget, timestamp: Option<u32>) {
        let outcome = self.windows.borrow_mut().activate(target, timestamp);
        match outcome {
            ActivationOutcome::Requested => {
                // The WM owns the final focus; never restore over the target.
                self.hide_without_restore();
            }
            ActivationOutcome::Refused(refusal) => {
                self.refresh_windows(self.own_window());
                self.show_launch_error(&refusal.to_string());
            }
            ActivationOutcome::Failed => {
                self.show_launch_error("Couldn't request a window switch");
            }
        }
    }

    fn own_window(&self) -> Option<u32> {
        let surface = self.window.surface()?;
        x11_placement::client_window_id(&surface).ok()
    }

    fn show_open_another_unavailable(&self) {
        self.show_launch_error("Open another is not available");
    }

    /// Stops the current opening's observation before any deliberate hide.
    fn stop_focus_watch(&self) {
        stop_shared_focus_watch(&self.focus_watch);
    }

    /// Drops presentation state without restoring focus.
    fn hide_without_restore(&self) {
        self.stop_focus_watch();
        self.presentation.borrow_mut().take();
        self.window.set_visible(false);
    }

    fn entry_for(&self, id: &str) -> Option<Entry> {
        self.state
            .borrow()
            .items
            .iter()
            .find_map(|item| match item {
                VisibleItem::Entry { entry, .. } if entry.id == id => Some(entry.as_ref().clone()),
                _ => None,
            })
    }

    fn apply_selection(&self, row: Option<&gtk::ListBoxRow>) {
        self.syncing_selection.set(true);
        match row {
            Some(row) => self.results_list.select_row(Some(row)),
            None => self.results_list.unselect_all(),
        }
        self.syncing_selection.set(false);
    }

    fn show_launch_error(&self, message: &str) {
        self.launch_error.set_text(message);
        self.launch_error.set_visible(true);
    }

    fn clear_launch_error(&self) {
        self.launch_error.set_visible(false);
    }

    fn set_hint(&self, text: &str) {
        self.hint.set_text(text);
    }

    fn build_row(&self, item: &VisibleItem) -> gtk::ListBoxRow {
        match item {
            VisibleItem::Header(kind) => build_header_row(*kind),
            VisibleItem::NoResults => build_no_results_row(),
            VisibleItem::Entry { entry, .. } => self.build_entry_row(entry),
        }
    }

    fn build_entry_row(&self, entry: &Entry) -> gtk::ListBoxRow {
        let row = gtk::ListBoxRow::new();
        row.set_can_focus(false);
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        content.set_margin_top(4);
        content.set_margin_bottom(4);
        content.set_margin_start(6);
        content.set_margin_end(6);
        content.append(&self.entry_icon(entry));

        let label = gtk::Label::new(Some(&entry.label));
        label.set_halign(gtk::Align::Start);
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        content.append(&label);

        if let Some(detail) = entry.detail.as_deref() {
            let detail = gtk::Label::new(Some(detail));
            detail.set_halign(gtk::Align::End);
            detail.set_xalign(1.0);
            detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
            detail.add_css_class("dim-label");
            content.append(&detail);
        }
        if entry.pinned {
            let pinned = gtk::Label::new(Some("Pinned"));
            pinned.set_halign(gtk::Align::End);
            pinned.add_css_class("dim-label");
            content.append(&pinned);
        }
        if let Some(count) = entry.open_count {
            let count_label = gtk::Label::new(Some(&window_count_label(count)));
            count_label.set_halign(gtk::Align::End);
            count_label.set_xalign(1.0);
            count_label.add_css_class("dim-label");
            content.append(&count_label);
        }
        row.set_child(Some(&content));
        row
    }

    fn entry_icon(&self, entry: &Entry) -> gtk::Image {
        let choice = match &entry.action {
            EntryAction::OpenUrl(_) | EntryAction::ActivateTab(_) => {
                let catalog = self.catalog.borrow();
                match catalog.catalog.as_ref() {
                    Some(catalog) => {
                        let cache = self.live_icon_cache.borrow();
                        row_icon_choice(catalog, &cache, entry)
                    }
                    None => RowIconChoice::Generic,
                }
            }
            _ => {
                let catalog = self.catalog.borrow();
                let Some(catalog) = catalog.catalog.as_ref() else {
                    return self.fallback_icon(entry);
                };
                let owner = entry.owner.as_deref().unwrap_or(entry.id.as_str());
                catalog
                    .icon_for_app(owner)
                    .map(|name| RowIconChoice::Saved(name.to_string()))
                    .unwrap_or(RowIconChoice::Generic)
            }
        };

        let texture = match choice {
            RowIconChoice::Saved(name) => self
                .icon_textures
                .borrow()
                .get(&name)
                .and_then(|texture| texture.clone()),
            RowIconChoice::Live(key) => self.live_favicon_texture(&key),
            RowIconChoice::Generic => None,
        };
        if let Some(texture) = texture {
            let image = gtk::Image::from_paintable(Some(&texture));
            image.set_pixel_size(RESULT_ICON_SIZE);
            return image;
        }
        self.fallback_icon(entry)
    }

    fn fallback_icon(&self, entry: &Entry) -> gtk::Image {
        let image = match &entry.action {
            EntryAction::OpenUrl(_) | EntryAction::ActivateTab(_) => {
                gtk::Image::from_icon_name("text-html-symbolic")
            }
            _ => {
                let icon_id = entry.owner.as_deref().unwrap_or(&entry.id);
                match self.snapshot.icon_for(icon_id) {
                    Some(icon) => gtk::Image::from_gicon(icon),
                    None => gtk::Image::from_icon_name("application-x-executable-symbolic"),
                }
            }
        };
        image.set_pixel_size(RESULT_ICON_SIZE);
        image
    }

    fn begin_catalog(&self) {
        self.render_catalog_status();
        self.arm_browser_poll();
        self.arm_catalog_poll();
    }

    /// Polls the private browser socket even while the palette is hidden.
    fn arm_browser_poll(&self) {
        if self.browser_poll.borrow().is_some() || !self.browser_bridge.is_enabled() {
            return;
        }
        let view = self.clone();
        let source = glib::timeout_add_local(BROWSER_POLL_INTERVAL, move || {
            view.poll_browser_requests();
            glib::ControlFlow::Continue
        });
        *self.browser_poll.borrow_mut() = Some(source);
    }

    fn poll_browser_requests(&self) {
        let mut icons_ready = false;
        loop {
            match self.live_favicon_worker.poll() {
                Ok(Some(result)) => {
                    if self.apply_live_favicon(result) {
                        icons_ready = true;
                    }
                }
                Ok(None) => break,
                Err(()) => break,
            }
        }
        if icons_ready {
            self.repaint_results();
        }
        while let Ok(Some(disconnect)) = self.browser_bridge.try_recv_disconnect() {
            let incompatible = disconnect.reason == BridgeCloseReason::Incompatible;
            let live_changed = self
                .live_tabs
                .borrow_mut()
                .disconnected(disconnect.connection);
            let saved = self
                .saved_urls
                .borrow_mut()
                .disconnected(disconnect.connection, incompatible);
            if let Some(completion) = saved {
                self.apply_saved_url_completion(completion);
            }
            let revision = self.live_tabs.borrow().revision();
            if self.live_icon_cache.borrow_mut().begin_revision(revision) {
                self.live_icon_textures.borrow_mut().clear();
            }
            if live_changed {
                self.refresh();
            }
        }
        loop {
            let request = match self.browser_bridge.try_recv() {
                Ok(Some(request)) => request,
                Ok(None) => break,
                Err(()) => break,
            };
            self.dispatch_browser_request(request);
        }
    }

    /// Translates one validated request and routes mutations to the one writer.
    fn dispatch_browser_request(&self, incoming: BridgeRequest) {
        let catalog = self.catalog.borrow().catalog.clone();
        let worker = Rc::clone(&self.catalog_worker);
        let outcome = {
            let mut live = self.live_tabs.borrow_mut();
            let mut saved = self.saved_urls.borrow_mut();
            self.browser_mutations.borrow_mut().dispatch(
                catalog.as_ref(),
                Some(&mut live),
                Some(&mut saved),
                incoming,
                move |command| worker.submit(command),
            )
        };
        let live_revision = self.live_tabs.borrow().revision();
        if self
            .live_icon_cache
            .borrow_mut()
            .begin_revision(live_revision)
        {
            self.live_icon_textures.borrow_mut().clear();
        }
        match outcome {
            BrowserDispatchOutcome::Replied | BrowserDispatchOutcome::Rejected => {}
            BrowserDispatchOutcome::LiveTabReplied => {
                self.refresh();
                self.render_live_status(parse_query(&self.search_entry.text()).scope);
            }
            BrowserDispatchOutcome::FaviconsAccepted {
                generation,
                revision,
                jobs,
            } => {
                debug_assert_eq!(generation, self.live_tabs.borrow().generation());
                debug_assert_eq!(revision, self.live_tabs.borrow().revision());
                self.submit_live_favicons(jobs);
            }
            BrowserDispatchOutcome::SavedUrlReplied => {}
            BrowserDispatchOutcome::SavedUrlCompleted { completion } => {
                self.apply_saved_url_completion(completion);
            }
            BrowserDispatchOutcome::TabActionCompleted {
                kind,
                outcome,
                target,
            } => {
                let stale_key = LiveFaviconKey::for_target(&target);
                let counted_url = TabActionReportResult {
                    kind,
                    outcome,
                    target,
                }
                .opened_new_tab_url()
                .map(str::to_string);
                match outcome {
                    TabActionOutcome::Switched | TabActionOutcome::Opened => {
                        self.clear_catalog_notice();
                        self.set_catalog_notice(match kind {
                            TabActionKind::Switch => LIVE_TABS_SWITCHED,
                            TabActionKind::NewTab => LIVE_TABS_OPENED,
                        });
                        self.hide_without_restore();
                    }
                    TabActionOutcome::Stale => {
                        self.live_icon_cache.borrow_mut().remove(&stale_key);
                        self.live_icon_textures.borrow_mut().remove(&stale_key);
                        self.refresh();
                        self.render_live_status(parse_query(&self.search_entry.text()).scope);
                        self.show_launch_error(LIVE_TABS_STALE);
                    }
                    TabActionOutcome::Failed => {
                        self.show_launch_error(LIVE_TABS_FAILED);
                    }
                }
                if let Some(url) = counted_url {
                    self.count_saved_link_launch(&url);
                }
            }
            BrowserDispatchOutcome::Submitted { request } => {
                debug_assert!(request > 0);
                self.catalog_outstanding
                    .set(self.catalog_outstanding.get().saturating_add(1));
                self.arm_catalog_poll();
            }
            BrowserDispatchOutcome::IconFetch {
                request_id,
                url,
                target,
                reply,
            } => {
                let ticket = self.browser_icon_ticket.get();
                self.browser_icon_ticket.set(ticket.saturating_add(1));
                match self.submit_icon_fetch(ticket, url) {
                    Ok(()) => {
                        self.browser_icon_pending.borrow_mut().insert(
                            ticket,
                            PendingBrowserIcon {
                                request_id,
                                target,
                                reply,
                            },
                        );
                    }
                    Err(error) => {
                        let _ = reply.send(ResponseEnvelope::failure(
                            request_id,
                            ErrorCode::IconFetchFailed,
                            error.to_string(),
                        ));
                    }
                }
            }
        }
    }

    fn submit_live_favicons(&self, jobs: Vec<LiveFaviconJob>) {
        for job in jobs {
            let _ = self.live_favicon_worker.submit(LiveFaviconRequest {
                generation: job.generation,
                revision: job.revision,
                tab_id: job.tab_id,
                window_id: job.window_id,
                url: job.url,
                bytes: job.bytes,
            });
        }
    }

    /// Publishes one decoded icon only for the exact current snapshot identity.
    fn apply_live_favicon(&self, result: LiveFaviconResult) -> bool {
        let accepted = {
            let live = self.live_tabs.borrow();
            let mut cache = self.live_icon_cache.borrow_mut();
            accept_decoded_favicon(
                &live,
                &mut cache,
                DecodedLiveFavicon {
                    generation: result.generation,
                    revision: result.revision,
                    tab_id: result.tab_id,
                    window_id: result.window_id,
                    url: result.url,
                    icon: result.icon,
                },
            )
        };
        if accepted {
            let cache = self.live_icon_cache.borrow();
            self.live_icon_textures
                .borrow_mut()
                .retain(|key, _| cache.get(key).is_some());
        }
        accepted
    }

    /// Rebuilds visible rows without changing the query, selection, or focus.
    fn repaint_results(&self) {
        if self.catalog.borrow().mode == ViewMode::SavedUrlChooser {
            self.render_saved_url_chooser(true);
            return;
        }
        let mut state = self.state.borrow_mut();
        self.render(&mut state);
    }

    /// Creates the one RGBA texture for a cached transient frame on the main context.
    fn live_favicon_texture(&self, key: &LiveFaviconKey) -> Option<gdk::Texture> {
        if let Some(texture) = self.live_icon_textures.borrow().get(key).cloned() {
            return Some(texture);
        }
        let (width, height, rgba) = {
            let cache = self.live_icon_cache.borrow();
            let icon = cache.get(key)?;
            if icon.width == 0
                || icon.height == 0
                || icon.width > MAX_LIVE_FAVICON_DIMENSION
                || icon.height > MAX_LIVE_FAVICON_DIMENSION
                || icon.rgba.len() != (icon.width * icon.height * 4) as usize
            {
                return None;
            }
            (icon.width, icon.height, icon.rgba.clone())
        };
        let bytes = glib::Bytes::from(&rgba);
        let memory = gdk::MemoryTexture::new(
            width as i32,
            height as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            (width * 4) as usize,
        );
        let texture: gdk::Texture = memory.upcast();
        self.live_icon_textures
            .borrow_mut()
            .insert(key.clone(), texture.clone());
        Some(texture)
    }

    fn fail_browser_requests(&self, message: &str) {
        self.browser_mutations.borrow_mut().fail_all(message);
        self.fail_browser_icon_requests(message);
    }

    fn fail_browser_icon_requests(&self, message: &str) {
        let icons: Vec<PendingBrowserIcon> = self
            .browser_icon_pending
            .borrow_mut()
            .drain()
            .map(|(_, p)| p)
            .collect();
        for pending in icons {
            let _ = pending.reply.send(ResponseEnvelope::failure(
                pending.request_id,
                ErrorCode::Unavailable,
                message,
            ));
        }
    }

    fn arm_catalog_poll(&self) {
        if self.catalog_poll.borrow().is_some() {
            return;
        }
        let view = self.clone();
        let source = glib::timeout_add_local(CATALOG_POLL_INTERVAL, move || {
            let mut received = false;
            loop {
                match view.catalog_worker.poll_result() {
                    Ok(Some(event)) => {
                        received = true;
                        view.catalog_outstanding
                            .set(view.catalog_outstanding.get().saturating_sub(1));
                        view.apply_catalog_event(event);
                    }
                    Ok(None) => break,
                    Err(()) => {
                        view.catalog_outstanding.set(0);
                        view.catalog.borrow_mut().automatic_requests.clear();
                        view.show_launch_error("The saved links worker stopped");
                        view.fail_browser_requests("The saved links worker stopped");
                        *view.catalog_poll.borrow_mut() = None;
                        return glib::ControlFlow::Break;
                    }
                }
            }
            loop {
                match view.icon_worker.poll() {
                    Ok(Some(event)) => {
                        received = true;
                        pending_finish(&view.network_outstanding);
                        view.apply_icon_event(event);
                    }
                    Ok(None) => break,
                    Err(()) => {
                        pending_reset(&view.network_outstanding);
                        view.recover_from_icon_worker_stop();
                        view.fail_browser_icon_requests("The image downloader stopped");
                        break;
                    }
                }
            }
            loop {
                match view.icon_worker.poll_discovery() {
                    Ok(Some(event)) => {
                        received = true;
                        pending_finish(&view.network_outstanding);
                        view.apply_discovery_event(event);
                    }
                    Ok(None) => break,
                    Err(()) => {
                        // Automatic lookups fail silently; the direct stream
                        // owns any user-visible worker recovery.
                        pending_reset(&view.network_outstanding);
                        break;
                    }
                }
            }
            if view.catalog_outstanding.get() == 0
                && pending_is_idle(&view.network_outstanding)
                && !received
            {
                *view.catalog_poll.borrow_mut() = None;
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        *self.catalog_poll.borrow_mut() = Some(source);
    }

    fn stop_catalog_poll(&self) {
        let source = self.catalog_poll.borrow_mut().take();
        if let Some(source) = source {
            source.remove();
        }
    }

    fn submit_catalog(&self, command: CatalogCommand) -> Option<u64> {
        match self.catalog_worker.submit(command) {
            Ok(request) => {
                self.catalog_outstanding
                    .set(self.catalog_outstanding.get().saturating_add(1));
                self.arm_catalog_poll();
                Some(request)
            }
            Err(error) => {
                self.show_launch_error(&error.to_string());
                None
            }
        }
    }

    /// Sends a bounded, silent counter update. A saturated queue or failed
    /// write may make the stored total lag; it never blocks or undoes an
    /// opening and never claims a user-visible save.
    fn submit_count(&self, command: CatalogCommand) {
        if let Ok(request) = self.catalog_worker.submit(command) {
            self.catalog.borrow_mut().count_requests.insert(request);
            self.catalog_outstanding
                .set(self.catalog_outstanding.get().saturating_add(1));
            self.arm_catalog_poll();
        }
    }

    /// Counts a correlated new tab only while its exact URL is saved.
    fn count_saved_link_launch(&self, url: &str) {
        let command = {
            let catalog = self.catalog.borrow();
            catalog
                .catalog
                .as_ref()
                .and_then(|catalog| saved_link_launch_command(catalog, url))
        };
        if let Some(command) = command {
            self.submit_count(command);
        }
    }

    fn submit_icon_fetch(&self, ticket: u64, url: String) -> Result<(), IconFetchError> {
        if !pending_begin(&self.network_outstanding) {
            return Err(IconFetchError::Busy);
        }
        match self.icon_worker.submit(ticket, url) {
            Ok(()) => {
                self.arm_catalog_poll();
                Ok(())
            }
            Err(error) => {
                pending_finish(&self.network_outstanding);
                Err(error)
            }
        }
    }

    /// Starts one automatic lookup after its save commit. No error surfaces:
    /// the link remains usable with its current or generic icon.
    fn submit_discovery(&self, job: DiscoveryJob) {
        if enqueue_discovery(
            self.icon_worker.as_ref(),
            self.network_outstanding.as_ref(),
            job,
            &self.favicon_diagnostics,
        ) {
            self.arm_catalog_poll();
        }
    }

    fn apply_icon_event(&self, event: IconFetchEvent) {
        let IconFetchEvent::Completed { ticket, result } = event;
        if let Some(pending) = self.browser_icon_pending.borrow_mut().remove(&ticket) {
            match result {
                Ok(icon) => {
                    let PendingBrowserIcon {
                        request_id,
                        target,
                        reply,
                    } = pending;
                    let kind = target.kind(true);
                    let command = target.into_command(icon.bytes);
                    let worker = Rc::clone(&self.catalog_worker);
                    let accepted = self.browser_mutations.borrow_mut().submit_pending(
                        request_id,
                        kind,
                        reply,
                        command,
                        move |command| worker.submit(command),
                    );
                    if accepted.is_ok() {
                        self.catalog_outstanding
                            .set(self.catalog_outstanding.get().saturating_add(1));
                        self.arm_catalog_poll();
                    }
                }
                Err(error) => {
                    let _ = pending.reply.send(ResponseEnvelope::failure(
                        pending.request_id,
                        ErrorCode::IconFetchFailed,
                        error.to_string(),
                    ));
                }
            }
            return;
        }
        let pending = {
            let mut state = self.catalog.borrow_mut();
            if !remote_ticket_matches(state.pending_icon_ticket, ticket) {
                // A dismissed form or a newer form owns the surface now. Drop
                // the late result without a catalog write or UI change.
                return;
            }
            state.pending_icon_ticket = None;
            state.pending_remote.take()
        };
        let Some(pending) = pending else {
            self.form.set_pending(false);
            return;
        };
        let link_save = matches!(
            &pending,
            PendingRemoteForm::Add { .. } | PendingRemoteForm::Update { .. }
        );
        match result {
            Ok(icon) => {
                let accepted = self.submit_catalog(pending.into_command(icon.bytes));
                match accepted {
                    Some(request) => {
                        let mut state = self.catalog.borrow_mut();
                        if link_save {
                            note_link_save(&mut state, request, &self.favicon_diagnostics);
                        } else {
                            state.pending_form_request = Some(request);
                        }
                        drop(state);
                        self.set_catalog_notice(SAVING_NOTICE);
                    }
                    None => {
                        if link_save {
                            self.favicon_diagnostics
                                .record(FaviconTrace::SaveResultRefused);
                        }
                        self.form.set_pending(false);
                        self.clear_catalog_notice();
                    }
                }
            }
            Err(error) => {
                if link_save {
                    self.favicon_diagnostics
                        .record(FaviconTrace::SaveResultIconFetchFailed);
                }
                self.form.set_pending(false);
                self.show_launch_error(&error.to_string());
                self.clear_catalog_notice();
            }
        }
    }

    /// Successful discovery bytes are attached only through the serialized
    /// writer, which rechecks the exact URL, ticket, and provenance. A failed
    /// lookup, stale ticket, or saturated writer leaves the link untouched.
    fn apply_discovery_event(&self, event: IconDiscoveryEvent) {
        let Some(command) = discovery_attach(event) else {
            return;
        };
        let accepted = {
            let mut state = self.catalog.borrow_mut();
            enqueue_automatic_attach(
                self.catalog_worker.as_ref(),
                &mut state,
                command,
                &self.favicon_diagnostics,
            )
        };
        if accepted.is_some() {
            self.catalog_outstanding
                .set(self.catalog_outstanding.get().saturating_add(1));
            self.arm_catalog_poll();
        }
    }

    fn clear_catalog_notice(&self) {
        self.catalog.borrow_mut().notice = None;
        self.render_catalog_status();
    }

    fn recover_from_icon_worker_stop(&self) {
        let pending = {
            let mut state = self.catalog.borrow_mut();
            state.pending_icon_ticket = None;
            state.pending_remote.take()
        };
        // An automatic-only failure stays silent; a direct form still needs
        // its pending state cleared and an actionable error.
        let Some(_pending) = pending else {
            return;
        };
        self.form.set_pending(false);
        self.clear_catalog_notice();
        self.show_launch_error("The image downloader stopped");
    }

    fn apply_catalog_event(&self, event: CatalogEvent) {
        // A browser mutation is acknowledged only after its own writer event.
        let completion = self.browser_mutations.borrow_mut().complete(&event);
        let outcome = {
            let mut state = self.catalog.borrow_mut();
            handle_catalog_event(&mut state, event, &self.favicon_diagnostics)
        };
        match outcome {
            CatalogEventOutcome::Idle => {}
            CatalogEventOutcome::Failed {
                form_failed,
                message,
                manage,
            } => {
                if form_failed {
                    self.form.set_pending(false);
                }
                self.show_launch_error(&message);
                if manage {
                    self.rerender_manage();
                }
                if self.catalog.borrow().mode == ViewMode::Settings {
                    self.render_settings();
                }
                self.render_catalog_status();
            }
            CatalogEventOutcome::Continue {
                close_form,
                discovery,
                removed,
            } => {
                self.cache_catalog_icons();
                if removed {
                    self.finish_removal();
                } else {
                    if let CompletionDecision::CloseSurface { focus_search } =
                        completion_decision(close_form, self.window.is_visible())
                    {
                        // A completion that arrives while hidden publishes the
                        // snapshot but never presents or focuses; a newer form is
                        // left untouched because a fresh opening clears the pending
                        // flag first.
                        self.close_surface_with_focus(focus_search);
                    }
                    self.refresh();
                }
                self.render_catalog_status();
                if let Some(job) = discovery {
                    self.submit_discovery(job);
                }
            }
        }

        if let Some(completion) = completion {
            if completion.committed {
                self.show_browser_notice(&completion.kind);
            }
        }
    }

    /// Names the completed browser mutation without claiming it before commit.
    fn show_browser_notice(&self, kind: &MutationKind) {
        let notice = match kind {
            MutationKind::Save { .. } => BRAVE_SAVED_NOTICE,
            MutationKind::Update { .. } => BRAVE_UPDATED_NOTICE,
            MutationKind::Delete { .. } => BRAVE_REMOVED_NOTICE,
        };
        self.catalog.borrow_mut().notice = Some(notice.to_string());
        self.render_catalog_status();
    }

    /// Loads each published PNG once outside filtering; rows reuse textures.
    fn cache_catalog_icons(&self) {
        let references: HashSet<String> = {
            let state = self.catalog.borrow();
            state
                .catalog
                .as_ref()
                .map(|catalog| catalog.icon_references())
                .unwrap_or_default()
        };
        let mut cache = self.icon_textures.borrow_mut();
        cache.retain(|name, _| references.contains(name));
        for name in references {
            if cache.contains_key(&name) {
                continue;
            }
            let path = icon_path(&self.catalog_root, &name);
            let file = gio::File::for_path(path);
            let texture = gdk::Texture::from_file(&file).ok();
            cache.insert(name, texture);
        }
    }

    fn render_catalog_status(&self) {
        let state = self.catalog.borrow();
        let message = if let Some(error) = state.load_error.as_ref() {
            Some(format!("Saved links are unavailable. {error}"))
        } else if state.catalog.is_none() {
            Some(LOADING_SAVED_LINKS.to_string())
        } else {
            state.notice.clone()
        };
        drop(state);

        match message {
            Some(message) => {
                self.catalog_status.set_text(&message);
                self.catalog_status.set_visible(true);
            }
            None => self.catalog_status.set_visible(false),
        }
    }

    fn set_catalog_notice(&self, notice: &str) {
        self.catalog.borrow_mut().notice = Some(notice.to_string());
        self.render_catalog_status();
    }

    fn show_form_surface(&self) {
        self.stack.set_visible_child_name("form");
        self.search_entry.set_visible(false);
        self.set_hint(FORM_ESC_HINT);
        self.clear_launch_error();
    }

    fn enter_add_form(&self, prefill: &str) {
        if self.catalog.borrow().mode == ViewMode::AddLink {
            return;
        }
        {
            let mut state = self.catalog.borrow_mut();
            state.mode = ViewMode::AddLink;
            state.edit_original_url = None;
            state.pending_form_request = None;
            state.pending_link_save = false;
            state.form_ticket = state.form_ticket.wrapping_add(1);
            state.pending_icon_ticket = None;
            state.pending_remote = None;
            state.remove_confirming = false;
            state.pending_removal_request = None;
            state.delete_pending = None;
        }
        self.form.title.set_text("Add saved link");
        self.form.show_link_fields(true);
        self.form
            .show_remove_action(ViewMode::AddLink.shows_link_removal());
        self.form.save_button.set_label("Save");
        self.form.restore_button.set_visible(false);
        self.form.name_entry.set_text("");
        self.form.url_entry.set_text(prefill);
        self.form.set_alias_text("");
        self.form.icon_entry.set_text("");
        self.form.icon_url_entry.set_text("");
        self.form.hint.set_text(
            "One search alias per line. Tab moves between fields. Esc cancels. Use an icon file or an image URL, not both.",
        );
        self.form.set_pending(false);
        self.show_form_surface();
        self.form.name_entry.grab_focus();
        self.render_catalog_status();
    }

    fn enter_edit_form(&self, url: &str) {
        let link = {
            let state = self.catalog.borrow();
            state
                .catalog
                .as_ref()
                .and_then(|catalog| catalog.links.iter().find(|link| link.url == url).cloned())
        };
        let Some(link) = link else {
            self.show_launch_error("That saved link was not found");
            return;
        };
        let form = LinkEditForm::from_link(&link);
        {
            let mut state = self.catalog.borrow_mut();
            state.mode = ViewMode::EditLink;
            state.edit_original_url = Some(form.original_url.clone());
            state.pending_form_request = None;
            state.pending_link_save = false;
            state.form_ticket = state.form_ticket.wrapping_add(1);
            state.pending_icon_ticket = None;
            state.pending_remote = None;
            state.remove_confirming = false;
            state.pending_removal_request = None;
            state.delete_pending = None;
        }
        self.form.title.set_text("Edit saved link");
        self.form.show_link_fields(true);
        self.form.remove_confirm_label.set_text(&format!(
            "Remove \"{}\" ({})? This can't be undone.",
            link.name, link.url,
        ));
        self.form
            .show_remove_action(ViewMode::EditLink.shows_link_removal());
        self.form.show_remove_confirmation(false);
        self.form.save_button.set_label("Save");
        self.form.restore_button.set_visible(false);
        self.form.name_entry.set_text(&form.fields.name);
        self.form.url_entry.set_text(&form.fields.url);
        self.form.set_alias_text(&form.fields.aliases);
        self.form.icon_entry.set_text("");
        self.form.icon_url_entry.set_text("");
        self.form.hint.set_text(
            "One search alias per line. Leave both icon fields empty to keep the current icon. Use a file or a URL, not both.",
        );
        self.form.set_pending(false);
        self.show_form_surface();
        self.form.name_entry.grab_focus();
        self.render_catalog_status();
    }

    fn enter_app_form(&self, desktop_id: &str, label: &str) {
        {
            let mut state = self.catalog.borrow_mut();
            state.mode = ViewMode::AppIcon;
            state.app_desktop_id = Some(desktop_id.to_string());
            state.edit_original_url = None;
            state.pending_form_request = None;
            state.pending_link_save = false;
            state.form_ticket = state.form_ticket.wrapping_add(1);
            state.pending_icon_ticket = None;
            state.pending_remote = None;
            state.remove_confirming = false;
            state.pending_removal_request = None;
            state.delete_pending = None;
        }
        let aliases = self
            .catalog
            .borrow()
            .catalog
            .as_ref()
            .map(|catalog| catalog.aliases_for_app(desktop_id).join("\n"))
            .unwrap_or_default();
        self.form.title.set_text(&format!("App: {label}"));
        self.form.show_link_fields(false);
        self.form
            .show_remove_action(ViewMode::AppIcon.shows_link_removal());
        self.form.save_button.set_label("Save");
        self.form.restore_button.set_visible(true);
        self.form.set_alias_text(&aliases);
        self.form.icon_entry.set_text("");
        self.form.icon_url_entry.set_text("");
        self.form.hint.set_text(
            "One search alias per line. Enter a local PNG, JPEG, or WebP file or a direct image URL, not both. Esc cancels.",
        );
        self.form.set_pending(false);
        self.show_form_surface();
        self.form.icon_entry.grab_focus();
        self.render_catalog_status();
    }

    fn form_fields(&self) -> LinkForm {
        LinkForm {
            name: self.form.name_entry.text().to_string(),
            url: self.form.url_entry.text().to_string(),
            icon_path: self.form.icon_entry.text().to_string(),
            icon_url: self.form.icon_url_entry.text().to_string(),
            aliases: self.form.alias_text(),
        }
    }

    fn submit_form(&self) {
        if self.catalog.borrow().remove_confirming {
            self.dismiss_removal_confirmation();
        }
        let (mode, original) = {
            let state = self.catalog.borrow();
            (state.mode, state.edit_original_url.clone())
        };
        let submit_trace = link_save_submit_trace(mode);
        let fields = self.form_fields();
        match mode {
            ViewMode::AddLink => match fields.remote_icon() {
                Ok(Some(remote)) => {
                    if let Some(trace) = submit_trace {
                        self.favicon_diagnostics.record(trace);
                    }
                    self.submit_remote_icon(PendingRemoteForm::Add {
                        name: remote.name,
                        url: remote.url,
                        icon_url: remote.icon_url,
                        aliases: remote.aliases,
                    });
                }
                Ok(None) => {
                    if let Some(trace) = submit_trace {
                        self.favicon_diagnostics.record(trace);
                    }
                    self.submit_local_command(fields.add_command(), true);
                }
                Err(error) => {
                    if let Some(trace) = link_save_invalid_trace(submit_trace) {
                        self.favicon_diagnostics.record(trace);
                    }
                    self.show_launch_error(&error.to_string());
                }
            },
            ViewMode::EditLink => {
                let Some(original_url) = original else {
                    return;
                };
                let edit = LinkEditForm {
                    original_url: original_url.clone(),
                    fields,
                };
                match edit.remote_icon() {
                    Ok(Some(remote)) => {
                        if let Some(trace) = submit_trace {
                            self.favicon_diagnostics.record(trace);
                        }
                        self.submit_remote_icon(PendingRemoteForm::Update {
                            original_url,
                            name: remote.name,
                            url: remote.url,
                            icon_url: remote.icon_url,
                            aliases: remote.aliases,
                        });
                    }
                    Ok(None) => {
                        if let Some(trace) = submit_trace {
                            self.favicon_diagnostics.record(trace);
                        }
                        self.submit_local_command(edit.update_command(), true);
                    }
                    Err(error) => {
                        if let Some(trace) = link_save_invalid_trace(submit_trace) {
                            self.favicon_diagnostics.record(trace);
                        }
                        self.show_launch_error(&error.to_string());
                    }
                }
            }
            ViewMode::AppIcon => {
                let Some(desktop_id) = self.catalog.borrow().app_desktop_id.clone() else {
                    return;
                };
                let form = AppForm {
                    desktop_id: desktop_id.clone(),
                    icon_path: fields.icon_path,
                    icon_url: fields.icon_url,
                    aliases: fields.aliases,
                };
                match form.remote_icon() {
                    Ok(Some(remote)) => self.submit_remote_icon(PendingRemoteForm::App {
                        desktop_id,
                        icon_url: remote.icon_url,
                        aliases: remote.aliases,
                    }),
                    Ok(None) => self.submit_local_command(form.save_command(), false),
                    Err(error) => self.show_launch_error(&error.to_string()),
                }
            }
            _ => {}
        }
    }

    /// Opens the inline confirmation and keeps the draft untouched.
    fn begin_removal_form(&self) {
        let opened = {
            let mut state = self.catalog.borrow_mut();
            begin_removal(&mut state)
        };
        if opened {
            self.clear_launch_error();
            self.form.show_remove_confirmation(true);
            self.form.remove_confirm_button.grab_focus();
        }
    }

    /// Cancels the inline confirmation without submitting a command.
    fn cancel_removal_form(&self) {
        let cancelled = {
            let mut state = self.catalog.borrow_mut();
            cancel_removal(&mut state)
        };
        if cancelled {
            self.form.show_remove_confirmation(false);
            self.form.remove_button.grab_focus();
        }
    }

    fn dismiss_removal_confirmation(&self) {
        self.catalog.borrow_mut().remove_confirming = false;
        self.form.show_remove_confirmation(false);
    }

    /// Routes the confirmed removal through the existing serialized writer.
    fn submit_removal(&self) {
        let draft = self.form_fields();
        let command = {
            let mut state = self.catalog.borrow_mut();
            take_removal_command(&mut state, &draft)
        };
        let Some(command) = command else {
            return;
        };
        self.form.show_remove_confirmation(false);
        match self.submit_catalog(command) {
            Some(request) => {
                self.catalog.borrow_mut().pending_removal_request = Some(request);
                self.form.set_pending(true);
                self.set_catalog_notice(REMOVING_NOTICE);
            }
            None => {
                self.form.set_pending(false);
                self.form.remove_button.grab_focus();
            }
        }
    }

    /// Returns to the manage list only after this removal commits.
    fn finish_removal(&self) {
        {
            let mut state = self.catalog.borrow_mut();
            state.mode = ViewMode::Manage;
            state.edit_original_url = None;
            state.app_desktop_id = None;
            state.pending_form_request = None;
            state.pending_link_save = false;
            state.form_ticket = state.form_ticket.wrapping_add(1);
            state.pending_icon_ticket = None;
            state.pending_remote = None;
            state.remove_confirming = false;
            state.pending_removal_request = None;
            state.delete_pending = None;
            state.settings_reset_confirming = false;
        }
        self.form.set_pending(false);
        self.form
            .show_remove_action(ViewMode::Manage.shows_link_removal());
        self.clear_launch_error();
        let filter = parse_query(self.search_entry.text().as_ref()).text;
        self.show_manage(&filter);
        self.search_entry.grab_focus();
    }

    fn submit_local_command(&self, command: Result<CatalogCommand, CatalogError>, link_save: bool) {
        match command {
            Ok(command) => {
                let accepted = self.submit_catalog(command);
                if let Some(request) = accepted {
                    let mut state = self.catalog.borrow_mut();
                    if link_save {
                        note_link_save(&mut state, request, &self.favicon_diagnostics);
                    } else {
                        state.pending_form_request = Some(request);
                    }
                    drop(state);
                    self.form.set_pending(true);
                    self.set_catalog_notice(SAVING_NOTICE);
                } else if link_save {
                    self.favicon_diagnostics
                        .record(FaviconTrace::SaveResultRefused);
                }
            }
            Err(error) => {
                if link_save {
                    self.favicon_diagnostics
                        .record(FaviconTrace::SaveResultInvalid);
                }
                self.show_launch_error(&error.to_string());
            }
        }
    }

    fn submit_remote_icon(&self, pending: PendingRemoteForm) {
        let icon_url = pending.icon_url().to_string();
        let ticket = {
            let mut state = self.catalog.borrow_mut();
            let ticket = state.form_ticket;
            state.pending_icon_ticket = Some(ticket);
            state.pending_remote = Some(pending);
            ticket
        };
        match self.submit_icon_fetch(ticket, icon_url) {
            Ok(()) => {
                self.form.set_pending(true);
                self.set_catalog_notice(FETCHING_ICON_NOTICE);
            }
            Err(error) => {
                let mut state = self.catalog.borrow_mut();
                state.pending_icon_ticket = None;
                state.pending_remote = None;
                drop(state);
                self.form.set_pending(false);
                self.show_launch_error(&error.to_string());
                self.clear_catalog_notice();
            }
        }
    }

    fn submit_restore_default(&self) {
        let Some(desktop_id) = self.catalog.borrow().app_desktop_id.clone() else {
            return;
        };
        if let Some(request) =
            self.submit_catalog(AppForm::for_desktop(&desktop_id).restore_command())
        {
            self.catalog.borrow_mut().pending_form_request = Some(request);
            self.form.set_pending(true);
            self.set_catalog_notice(SAVING_NOTICE);
        }
    }

    fn close_surface(&self) {
        self.close_surface_with_focus(true);
    }

    fn close_surface_with_focus(&self, focus_search: bool) {
        {
            let mut state = self.catalog.borrow_mut();
            state.mode = ViewMode::Results;
            state.edit_original_url = None;
            state.app_desktop_id = None;
            state.pending_form_request = None;
            state.pending_link_save = false;
            state.form_ticket = state.form_ticket.wrapping_add(1);
            state.pending_icon_ticket = None;
            state.pending_remote = None;
            state.remove_confirming = false;
            state.pending_removal_request = None;
            state.manage_selected = 0;
            state.delete_pending = None;
            state.settings_selected = 0;
            state.settings_reset_confirming = false;
            state.pending_settings_request = None;
            state.pending_settings_notice = None;
        }
        self.stack.set_visible_child_name("results");
        self.search_entry.set_visible(true);
        self.form.set_pending(false);
        self.form
            .show_remove_action(ViewMode::Results.shows_link_removal());
        self.set_hint(ESC_HINT);
        self.updating_query.set(true);
        self.search_entry.set_text("");
        self.updating_query.set(false);
        if focus_search {
            self.search_entry.grab_focus();
        }
        self.refresh();
    }

    fn handle_escape(&self) -> bool {
        let mode = self.catalog.borrow().mode;
        if mode == ViewMode::Results {
            return false;
        }
        if mode == ViewMode::SavedUrlChooser {
            self.leave_saved_url_chooser();
        } else {
            self.close_surface();
        }
        true
    }

    fn show_manage(&self, filter: &str) {
        {
            let mut state = self.catalog.borrow_mut();
            if state.mode != ViewMode::Manage {
                state.mode = ViewMode::Manage;
                state.manage_selected = 0;
                state.delete_pending = None;
            }
        }
        self.stack.set_visible_child_name("manage");
        self.search_entry.set_visible(true);
        self.set_hint(MANAGE_ESC_HINT);

        let apps: Vec<(String, String)> = self
            .snapshot
            .entries_with_open_counts(&std::collections::HashMap::new())
            .into_iter()
            .map(|entry| (entry.id, entry.label))
            .collect();
        let items = {
            let state = self.catalog.borrow();
            let catalog = state.catalog.clone().unwrap_or_else(Catalog::empty);
            manage_items(&catalog, &apps)
        };
        let filtered = filter_manage_items(&items, filter);
        let selected = {
            let mut state = self.catalog.borrow_mut();
            state.manage_selected = if filtered.is_empty() {
                0
            } else {
                state.manage_selected.min(filtered.len() - 1)
            };
            state.manage_selected
        };
        self.render_manage(&filtered, selected);
        self.render_catalog_status();
    }

    fn render_manage(&self, items: &[ManageItem], selected: usize) {
        let pending = self.catalog.borrow().delete_pending.clone();
        self.manage_syncing.set(true);
        while let Some(child) = self.manage_list.first_child() {
            self.manage_list.remove(&child);
        }
        for item in items {
            let row = build_manage_row(item, pending.as_deref());
            self.manage_list.append(&row);
        }
        self.manage_syncing.set(false);

        let row = self
            .manage_list
            .row_at_index(selected as i32)
            .or_else(|| self.manage_list.row_at_index(0));
        self.manage_syncing.set(true);
        match row.as_ref() {
            Some(row) => self.manage_list.select_row(Some(row)),
            None => self.manage_list.unselect_all(),
        }
        self.manage_syncing.set(false);
        if let Some(row) = row {
            reveal_row(&self.manage_scroller, &row);
        }
    }

    fn rerender_manage(&self) {
        let filter = parse_query(self.search_entry.text().as_ref()).text;
        self.show_manage(&filter);
    }

    fn show_settings(&self) {
        {
            let mut state = self.catalog.borrow_mut();
            if state.mode != ViewMode::Settings {
                state.mode = ViewMode::Settings;
                state.settings_selected = 0;
                state.settings_reset_confirming = false;
            }
        }
        self.stack.set_visible_child_name("manage");
        self.search_entry.set_visible(true);
        self.set_hint(SETTINGS_ESC_HINT);
        self.render_settings();
        self.render_catalog_status();
    }

    fn render_settings(&self) {
        let (items, selected, confirming) = {
            let state = self.catalog.borrow();
            let catalog = state.catalog.clone().unwrap_or_else(Catalog::empty);
            let items = settings_items(&catalog);
            let selected = state.settings_selected.min(items.len().saturating_sub(1));
            (items, selected, state.settings_reset_confirming)
        };
        self.manage_syncing.set(true);
        while let Some(child) = self.manage_list.first_child() {
            self.manage_list.remove(&child);
        }
        for item in &items {
            self.manage_list
                .append(&build_settings_row(item, confirming));
        }
        self.manage_syncing.set(false);

        let row = self
            .manage_list
            .row_at_index(selected as i32)
            .or_else(|| self.manage_list.row_at_index(0));
        self.manage_syncing.set(true);
        match row.as_ref() {
            Some(row) => self.manage_list.select_row(Some(row)),
            None => self.manage_list.unselect_all(),
        }
        self.manage_syncing.set(false);
        if let Some(row) = row {
            reveal_row(&self.manage_scroller, &row);
        }
    }

    fn move_settings(&self, delta: isize) {
        let len = {
            let state = self.catalog.borrow();
            let catalog = state.catalog.clone().unwrap_or_else(Catalog::empty);
            settings_items(&catalog).len()
        };
        if len == 0 {
            return;
        }
        let selected = {
            let mut state = self.catalog.borrow_mut();
            if state.mode != ViewMode::Settings {
                return;
            }
            state.settings_reset_confirming = false;
            state.settings_selected =
                (state.settings_selected as isize + delta).clamp(0, len as isize - 1) as usize;
            state.settings_selected
        };
        self.render_settings();
        debug_assert!(selected < len);
    }

    fn selected_settings_item(&self) -> Option<SettingsItem> {
        let state = self.catalog.borrow();
        let catalog = state.catalog.clone().unwrap_or_else(Catalog::empty);
        settings_items(&catalog)
            .into_iter()
            .nth(state.settings_selected)
    }

    fn activate_settings(&self) {
        if self.catalog.borrow().pending_settings_request.is_some() {
            return;
        }
        let Some(item) = self.selected_settings_item() else {
            return;
        };
        let confirming = self.catalog.borrow().settings_reset_confirming;
        match settings_action(&item, confirming) {
            SettingsAction::SetOrder(order) => {
                self.catalog.borrow_mut().settings_reset_confirming = false;
                let current = self
                    .catalog
                    .borrow()
                    .catalog
                    .as_ref()
                    .map(|catalog| catalog.launch_order)
                    .unwrap_or_default();
                if current == order {
                    self.render_settings();
                    self.set_catalog_notice(match order {
                        LaunchOrder::MostOpened => "Most opened is already selected",
                        LaunchOrder::CurrentOrder => "Current order is already selected",
                    });
                    return;
                }
                self.submit_settings(CatalogCommand::SetLaunchOrder { order }, SAVED_NOTICE);
            }
            SettingsAction::ConfirmReset => {
                self.catalog.borrow_mut().settings_reset_confirming = true;
                self.render_settings();
                self.set_catalog_notice(RESET_CONFIRM_NOTICE);
            }
            SettingsAction::ResetCounts => {
                self.catalog.borrow_mut().settings_reset_confirming = false;
                self.submit_settings(CatalogCommand::ResetLaunchCounts, RESET_DONE_NOTICE);
            }
        }
    }

    fn submit_settings(&self, command: CatalogCommand, notice: &str) {
        match self.submit_catalog(command) {
            Some(request) => {
                let mut state = self.catalog.borrow_mut();
                state.pending_settings_request = Some(request);
                state.pending_settings_notice = Some(notice.to_string());
                drop(state);
                self.render_settings();
                self.set_catalog_notice(SAVING_NOTICE);
            }
            None => self.render_settings(),
        }
    }

    fn move_manage(&self, delta: isize) {
        let len = self.manage_len();
        if len == 0 {
            return;
        }
        let selected = {
            let mut state = self.catalog.borrow_mut();
            if state.mode != ViewMode::Manage {
                return;
            }
            state.manage_selected =
                (state.manage_selected as isize + delta).clamp(0, len as isize - 1) as usize;
            state.manage_selected
        };
        let filter = parse_query(self.search_entry.text().as_ref()).text;
        let items = self.filtered_manage_items(&filter);
        self.render_manage(&items, selected);
    }

    fn manage_len(&self) -> usize {
        let filter = parse_query(self.search_entry.text().as_ref()).text;
        self.filtered_manage_items(&filter).len()
    }

    fn filtered_manage_items(&self, filter: &str) -> Vec<ManageItem> {
        let apps: Vec<(String, String)> = self
            .snapshot
            .entries_with_open_counts(&std::collections::HashMap::new())
            .into_iter()
            .map(|entry| (entry.id, entry.label))
            .collect();
        let catalog = self
            .catalog
            .borrow()
            .catalog
            .clone()
            .unwrap_or_else(Catalog::empty);
        filter_manage_items(&manage_items(&catalog, &apps), filter)
    }

    fn selected_manage_item(&self) -> Option<ManageItem> {
        let filter = parse_query(self.search_entry.text().as_ref()).text;
        let items = self.filtered_manage_items(&filter);
        let selected = self.catalog.borrow().manage_selected;
        items.get(selected).cloned()
    }

    fn activate_manage(&self) {
        let Some(item) = self.selected_manage_item() else {
            return;
        };
        match enter_action(&item) {
            ManageAction::EditLink { url } => self.enter_edit_form(&url),
            ManageAction::EditApp { desktop_id } => {
                self.enter_app_form(&desktop_id, &item.label);
            }
            _ => {}
        }
    }

    fn toggle_manage_pin(&self) {
        let Some(item) = self.selected_manage_item() else {
            return;
        };
        if let ManageAction::TogglePin { desktop_id, pinned } = space_action(&item) {
            if self
                .submit_catalog(CatalogCommand::SetAppPin { desktop_id, pinned })
                .is_some()
            {
                self.set_catalog_notice(SAVING_NOTICE);
            }
        }
    }

    fn delete_manage(&self) {
        let Some(item) = self.selected_manage_item() else {
            return;
        };
        let mut pending = self.catalog.borrow_mut().delete_pending.take();
        let action = delete_action(&item, &mut pending);
        self.catalog.borrow_mut().delete_pending = pending;
        match action {
            ManageAction::ConfirmDelete { .. } => {
                self.rerender_manage();
                self.set_catalog_notice("Press Delete again to remove");
            }
            ManageAction::DeleteLink { url } => {
                if self
                    .submit_catalog(CatalogCommand::DeleteLink { url })
                    .is_some()
                {
                    self.set_catalog_notice(SAVING_NOTICE);
                    self.rerender_manage();
                }
            }
            ManageAction::RestoreDefault { desktop_id } => {
                if self
                    .submit_catalog(CatalogCommand::RestoreAppDefault { desktop_id })
                    .is_some()
                {
                    self.set_catalog_notice(SAVING_NOTICE);
                    self.rerender_manage();
                }
            }
            ManageAction::EditLink { .. }
            | ManageAction::EditApp { .. }
            | ManageAction::TogglePin { .. }
            | ManageAction::None => {}
        }
    }
}

fn visible_index_of(items: &[VisibleItem], actionable_index: usize) -> Option<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.selection_key().is_some())
        .nth(actionable_index)
        .map(|(index, _)| index)
}

/// Explains why a connected bridge cannot check the live inventory.
fn saved_url_inventory_message(status: LiveTabsStatus) -> &'static str {
    match status {
        LiveTabsStatus::Off => LIVE_TABS_OFF,
        LiveTabsStatus::Collecting => LIVE_TABS_LOADING,
        LiveTabsStatus::Revoked => LIVE_TABS_REVOKED,
        LiveTabsStatus::Disconnected => LIVE_TABS_DISCONNECTED,
        LiveTabsStatus::Active => LIVE_TABS_UNAVAILABLE,
    }
}

fn live_tabs_message(status: LiveTabsStatus, scope: QueryScope, count: usize) -> Option<String> {
    match status {
        LiveTabsStatus::Off if scope == QueryScope::Tabs => Some(LIVE_TABS_OFF.to_string()),
        LiveTabsStatus::Off => None,
        LiveTabsStatus::Collecting => Some(LIVE_TABS_LOADING.to_string()),
        LiveTabsStatus::Active if scope == QueryScope::Tabs => Some(if count == 0 {
            "No open tabs".to_string()
        } else if count == 1 {
            "1 tab".to_string()
        } else {
            format!("{count} tabs")
        }),
        LiveTabsStatus::Active => None,
        LiveTabsStatus::Revoked => Some(LIVE_TABS_REVOKED.to_string()),
        LiveTabsStatus::Disconnected => Some(LIVE_TABS_DISCONNECTED.to_string()),
    }
}

/// Exact identity of one transient live icon in the current snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LiveFaviconKey {
    generation: u64,
    tab_id: i64,
    window_id: i64,
    url: String,
}

impl LiveFaviconKey {
    fn for_target(target: &TabTarget) -> Self {
        Self {
            generation: target.generation,
            tab_id: target.tab_id,
            window_id: target.window_id,
            url: target.url.clone(),
        }
    }
}

/// Bounded in-memory cache of decoded transient live icons.
///
/// Every new snapshot revision clears the cache. Within one revision the
/// oldest inserted identity is evicted first, deterministically.
const LIVE_ICON_CACHE_LIMIT: usize = 256;

#[derive(Default)]
struct LiveFaviconCache {
    revision: u64,
    entries: HashMap<LiveFaviconKey, LiveFavicon>,
    order: VecDeque<LiveFaviconKey>,
}

impl LiveFaviconCache {
    /// Starts a snapshot revision; true when the previous contents were cleared.
    fn begin_revision(&mut self, revision: u64) -> bool {
        if revision == self.revision {
            return false;
        }
        self.entries.clear();
        self.order.clear();
        self.revision = revision;
        true
    }

    fn insert(&mut self, key: LiveFaviconKey, icon: LiveFavicon) {
        if let std::collections::hash_map::Entry::Occupied(mut existing) =
            self.entries.entry(key.clone())
        {
            existing.insert(icon);
            return;
        }
        while self.entries.len() >= LIVE_ICON_CACHE_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, icon);
    }

    fn get(&self, key: &LiveFaviconKey) -> Option<&LiveFavicon> {
        self.entries.get(key)
    }

    fn remove(&mut self, key: &LiveFaviconKey) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|existing| existing != key);
        }
    }

    fn revision(&self) -> u64 {
        self.revision
    }
}

/// One decoded icon returned by the off-thread favicon worker.
#[derive(Debug, Clone)]
struct DecodedLiveFavicon {
    generation: u64,
    revision: u64,
    tab_id: i64,
    window_id: i64,
    url: String,
    icon: Result<LiveFavicon, crate::icons::IconError>,
}

/// Accepts a decoded icon only while its exact snapshot identity is current.
fn accept_decoded_favicon(
    live: &LiveTabs,
    cache: &mut LiveFaviconCache,
    decoded: DecodedLiveFavicon,
) -> bool {
    if cache.revision() != decoded.revision
        || !live.favicon_target_current(
            decoded.generation,
            decoded.revision,
            decoded.tab_id,
            decoded.window_id,
            &decoded.url,
        )
    {
        return false;
    }
    let Ok(icon) = decoded.icon else {
        return false;
    };
    cache.insert(
        LiveFaviconKey {
            generation: decoded.generation,
            tab_id: decoded.tab_id,
            window_id: decoded.window_id,
            url: decoded.url,
        },
        icon,
    );
    true
}

/// Which icon source wins for one row, in the approved precedence order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowIconChoice {
    Saved(String),
    Live(LiveFaviconKey),
    Generic,
}

fn row_icon_choice(catalog: &Catalog, cache: &LiveFaviconCache, entry: &Entry) -> RowIconChoice {
    match &entry.action {
        EntryAction::OpenUrl(url) => catalog
            .icon_for_link(url)
            .map(|name| RowIconChoice::Saved(name.to_string()))
            .unwrap_or(RowIconChoice::Generic),
        EntryAction::ActivateTab(target) => {
            if let Some(name) = catalog.icon_for_link(&target.url) {
                return RowIconChoice::Saved(name.to_string());
            }
            let key = LiveFaviconKey::for_target(target);
            if cache.get(&key).is_some() {
                RowIconChoice::Live(key)
            } else {
                RowIconChoice::Generic
            }
        }
        _ => RowIconChoice::Generic,
    }
}

fn install_search_handler(view: &PaletteView) {
    let search_entry = view.search_entry.clone();
    let entry_for_reset = search_entry.clone();
    let view = view.clone();
    search_entry.connect_changed(move |_| {
        if view.updating_query.get() {
            return;
        }
        if view.catalog.borrow().mode == ViewMode::SavedUrlChooser {
            view.updating_query.set(true);
            entry_for_reset.set_text("");
            view.updating_query.set(false);
            return;
        }
        view.refresh();
    });
}

fn install_keyboard_handler(view: &PaletteView) {
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);

    let search_entry = view.search_entry.clone();
    let view = view.clone();
    controller.connect_key_pressed(move |controller, key, _, state| {
        let mode = view.catalog.borrow().mode;
        if mode.is_form() {
            return glib::Propagation::Proceed;
        }
        if mode == ViewMode::SavedUrlChooser {
            return match key {
                gdk::Key::Up => {
                    view.move_selection(-1);
                    glib::Propagation::Stop
                }
                gdk::Key::Down => {
                    view.move_selection(1);
                    glib::Propagation::Stop
                }
                gdk::Key::Return | gdk::Key::KP_Enter => {
                    let new_tab = state.contains(gdk::ModifierType::CONTROL_MASK);
                    view.activate_chooser_selected(new_tab);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            };
        }
        if mode == ViewMode::Manage {
            return match key {
                gdk::Key::Up => {
                    view.move_manage(-1);
                    glib::Propagation::Stop
                }
                gdk::Key::Down => {
                    view.move_manage(1);
                    glib::Propagation::Stop
                }
                gdk::Key::Return | gdk::Key::KP_Enter => {
                    view.activate_manage();
                    glib::Propagation::Stop
                }
                gdk::Key::space => {
                    view.toggle_manage_pin();
                    glib::Propagation::Stop
                }
                gdk::Key::Delete => {
                    view.delete_manage();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            };
        }
        if mode == ViewMode::Settings {
            return match key {
                gdk::Key::Up => {
                    view.move_settings(-1);
                    glib::Propagation::Stop
                }
                gdk::Key::Down => {
                    view.move_settings(1);
                    glib::Propagation::Stop
                }
                gdk::Key::Return | gdk::Key::KP_Enter => {
                    view.activate_settings();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            };
        }

        match key {
            gdk::Key::Up => {
                view.move_selection(-1);
                glib::Propagation::Stop
            }
            gdk::Key::Down => {
                view.move_selection(1);
                glib::Propagation::Stop
            }
            gdk::Key::Return | gdk::Key::KP_Enter => {
                let new_tab = state.contains(gdk::ModifierType::CONTROL_MASK);
                let timestamp = controller.current_event().map(|event| event.time());
                view.activate_selected(timestamp, new_tab);
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    });

    search_entry.add_controller(controller);
}

fn install_manage_sync(view: &PaletteView) {
    let list = view.manage_list.clone();
    let view = view.clone();
    list.connect_row_selected(move |_, row| {
        if view.manage_syncing.get() {
            return;
        }
        let Some(row) = row else {
            return;
        };
        let index = row.index();
        if index >= 0 {
            let mut state = view.catalog.borrow_mut();
            match state.mode {
                ViewMode::Manage => state.manage_selected = index as usize,
                ViewMode::Settings => state.settings_selected = index as usize,
                _ => {}
            }
        }
    });
}

fn install_form_handlers(view: &PaletteView) {
    let save_view = view.clone();
    view.form
        .save_button
        .connect_clicked(move |_| save_view.submit_form());

    let remove_view = view.clone();
    view.form.remove_button.connect_clicked(move |_| {
        remove_view.begin_removal_form();
    });

    let confirm_view = view.clone();
    view.form
        .remove_confirm_button
        .connect_clicked(move |_| confirm_view.submit_removal());

    let keep_view = view.clone();
    view.form
        .remove_keep_button
        .connect_clicked(move |_| keep_view.cancel_removal_form());

    let cancel_view = view.clone();
    view.form.cancel_button.connect_clicked(move |_| {
        cancel_view.close_surface();
    });

    let restore_view = view.clone();
    view.form.restore_button.connect_clicked(move |_| {
        restore_view.submit_restore_default();
    });

    let next = view.form.url_entry.clone();
    view.form.name_entry.connect_activate(move |_| {
        next.grab_focus();
    });

    let next = view.form.alias_view.clone();
    view.form.url_entry.connect_activate(move |_| {
        next.grab_focus();
    });

    let next = view.form.icon_url_entry.clone();
    view.form.icon_entry.connect_activate(move |_| {
        next.grab_focus();
    });

    let submit_view = view.clone();
    view.form.icon_url_entry.connect_activate(move |_| {
        submit_view.submit_form();
    });
}

fn install_selection_sync(view: &PaletteView) {
    let results_list = view.results_list.clone();
    let view = view.clone();
    results_list.connect_row_selected(move |_, row| {
        if view.syncing_selection.get() {
            return;
        }
        let Some(row) = row else {
            return;
        };
        let index = row.index();
        if index < 0 {
            return;
        }
        let key = view
            .state
            .borrow()
            .items
            .get(index as usize)
            .and_then(VisibleItem::selection_key);
        if let Some(key) = key {
            view.state.borrow_mut().navigator.select(key);
        }
    });
}

fn build_window(application: &gtk::Application) -> gtk::Window {
    let window = gtk::Window::new();
    window.set_application(Some(application));
    window.set_title(Some("Turbo Launcher"));
    window.set_default_size(WINDOW_WIDTH, -1);
    window.set_decorated(false);
    window.set_resizable(false);
    window.set_hide_on_close(true);
    window
}

fn build_search_entry() -> gtk::SearchEntry {
    let search_entry = gtk::SearchEntry::new();
    search_entry.set_placeholder_text(Some(SEARCH_PLACEHOLDER));
    search_entry.set_hexpand(true);
    search_entry
}

fn build_results_list() -> gtk::ListBox {
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_activate_on_single_click(false);
    list.set_show_separators(false);
    list.set_can_focus(false);
    list
}

fn build_results_scroller(list: &gtk::ListBox) -> gtk::ScrolledWindow {
    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_max_content_height(RESULTS_MAX_HEIGHT);
    scroller.set_propagate_natural_height(true);
    scroller.set_has_frame(false);
    scroller.set_child(Some(list));
    scroller
}

fn build_launch_error() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_halign(gtk::Align::Start);
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.add_css_class("error");
    label.set_visible(false);
    label
}

fn build_window_status() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_halign(gtk::Align::Start);
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.add_css_class("dim-label");
    label.set_visible(false);
    label
}

fn build_hint(text: &str) -> gtk::Label {
    let hint = gtk::Label::new(Some(text));
    hint.add_css_class("dim-label");
    hint.set_halign(gtk::Align::End);
    hint
}

fn build_catalog_status() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_halign(gtk::Align::Start);
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.add_css_class("dim-label");
    label.set_visible(false);
    label
}

fn build_content(
    search_entry: &gtk::SearchEntry,
    stack: &gtk::Stack,
    window_status: &gtk::Label,
    catalog_status: &gtk::Label,
    live_status: &gtk::Label,
    launch_error: &gtk::Label,
    hint: &gtk::Label,
) -> gtk::Box {
    let content = gtk::Box::new(gtk::Orientation::Vertical, CONTENT_SPACING);
    content.set_margin_top(CONTENT_MARGIN);
    content.set_margin_bottom(CONTENT_MARGIN);
    content.set_margin_start(CONTENT_MARGIN);
    content.set_margin_end(CONTENT_MARGIN);
    content.append(search_entry);
    content.append(stack);
    content.append(window_status);
    content.append(catalog_status);
    content.append(live_status);
    content.append(launch_error);
    content.append(hint);
    content
}

fn build_form_page() -> (gtk::Grid, FormWidgets) {
    let grid = gtk::Grid::new();
    grid.set_column_spacing(10);
    grid.set_row_spacing(8);
    grid.set_hexpand(true);

    let title = gtk::Label::new(None);
    title.set_halign(gtk::Align::Start);
    title.set_xalign(0.0);
    title.add_css_class("heading");

    let name_label = gtk::Label::new(Some("Name"));
    name_label.set_halign(gtk::Align::Start);
    let name_entry = gtk::Entry::new();
    name_entry.set_hexpand(true);

    let url_label = gtk::Label::new(Some("Web address"));
    url_label.set_halign(gtk::Align::Start);
    let url_entry = gtk::Entry::new();
    url_entry.set_hexpand(true);

    let alias_label = gtk::Label::new(Some("Search aliases (optional)"));
    alias_label.set_halign(gtk::Align::Start);
    alias_label.set_valign(gtk::Align::Start);
    let alias_view = gtk::TextView::new();
    alias_view.set_wrap_mode(gtk::WrapMode::WordChar);
    alias_view.set_accepts_tab(false);
    alias_view.set_hexpand(true);
    alias_view.set_height_request(64);
    alias_view.set_top_margin(4);
    alias_view.set_bottom_margin(4);
    alias_view.set_left_margin(6);
    alias_view.set_right_margin(6);

    let icon_label = gtk::Label::new(Some("Icon file (optional)"));
    icon_label.set_halign(gtk::Align::Start);
    let icon_entry = gtk::Entry::new();
    icon_entry.set_hexpand(true);

    let icon_url_label = gtk::Label::new(Some("Icon URL (optional)"));
    icon_url_label.set_halign(gtk::Align::Start);
    let icon_url_entry = gtk::Entry::new();
    icon_url_entry.set_hexpand(true);

    let save_button = gtk::Button::with_label("Save");
    let remove_button = gtk::Button::with_label("Remove saved link");
    remove_button.set_visible(false);
    let restore_button = gtk::Button::with_label("Restore default");
    restore_button.set_visible(false);
    let cancel_button = gtk::Button::with_label("Cancel");
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.append(&save_button);
    buttons.append(&remove_button);
    buttons.append(&restore_button);
    buttons.append(&cancel_button);

    let remove_confirm_label = gtk::Label::new(None);
    remove_confirm_label.set_halign(gtk::Align::Start);
    remove_confirm_label.set_xalign(0.0);
    remove_confirm_label.set_hexpand(true);
    remove_confirm_label.set_wrap(true);
    remove_confirm_label.add_css_class("error");

    let remove_confirm_button = gtk::Button::with_label("Remove link");
    remove_confirm_button.add_css_class("destructive-action");
    let remove_keep_button = gtk::Button::with_label("Keep");
    let remove_confirm_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    remove_confirm_actions.append(&remove_confirm_button);
    remove_confirm_actions.append(&remove_keep_button);
    let remove_confirm_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    remove_confirm_box.append(&remove_confirm_label);
    remove_confirm_box.append(&remove_confirm_actions);
    remove_confirm_box.set_visible(false);

    let hint = gtk::Label::new(None);
    hint.set_halign(gtk::Align::Start);
    hint.set_xalign(0.0);
    hint.set_wrap(true);
    hint.add_css_class("dim-label");

    grid.attach(&title, 0, 0, 2, 1);
    grid.attach(&name_label, 0, 1, 1, 1);
    grid.attach(&name_entry, 1, 1, 1, 1);
    grid.attach(&url_label, 0, 2, 1, 1);
    grid.attach(&url_entry, 1, 2, 1, 1);
    grid.attach(&alias_label, 0, 3, 1, 1);
    grid.attach(&alias_view, 1, 3, 1, 1);
    grid.attach(&icon_label, 0, 4, 1, 1);
    grid.attach(&icon_entry, 1, 4, 1, 1);
    grid.attach(&icon_url_label, 0, 5, 1, 1);
    grid.attach(&icon_url_entry, 1, 5, 1, 1);
    grid.attach(&buttons, 0, 6, 2, 1);
    grid.attach(&remove_confirm_box, 0, 7, 2, 1);
    grid.attach(&hint, 0, 8, 2, 1);

    let widgets = FormWidgets {
        title,
        name_label,
        name_entry,
        url_label,
        url_entry,
        alias_view,
        icon_entry,
        icon_url_entry,
        save_button,
        remove_button,
        restore_button,
        cancel_button,
        remove_confirm_box,
        remove_confirm_label,
        remove_confirm_button,
        remove_keep_button,
        hint,
    };
    (grid, widgets)
}

fn build_manage_row(item: &ManageItem, pending: Option<&str>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_can_focus(false);
    row.set_selectable(true);
    row.set_activatable(true);

    let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    content.set_margin_top(4);
    content.set_margin_bottom(4);
    content.set_margin_start(6);
    content.set_margin_end(6);

    let label = gtk::Label::new(Some(&item.label));
    label.set_halign(gtk::Align::Start);
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    content.append(&label);

    let mut detail = item.detail.clone();
    if item.kind == ManageKind::Link && pending == item.key.strip_prefix("link:") {
        detail.push_str(" - Press Delete again to remove");
    }
    let detail_label = gtk::Label::new(Some(&detail));
    detail_label.set_halign(gtk::Align::End);
    detail_label.set_xalign(1.0);
    detail_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    detail_label.add_css_class("dim-label");
    content.append(&detail_label);

    row.set_child(Some(&content));
    row
}

fn build_settings_row(item: &SettingsItem, reset_confirming: bool) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_can_focus(false);
    row.set_selectable(true);
    row.set_activatable(true);

    let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    content.set_margin_top(4);
    content.set_margin_bottom(4);
    content.set_margin_start(6);
    content.set_margin_end(6);

    let label = gtk::Label::new(Some(&item.label));
    label.set_halign(gtk::Align::Start);
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    content.append(&label);

    let mut detail = item.detail.clone();
    if reset_confirming && item.kind == SettingsKind::ResetCounts {
        detail.push_str(" - Press Enter again to reset");
    }
    let detail_label = gtk::Label::new(Some(&detail));
    detail_label.set_halign(gtk::Align::End);
    detail_label.set_xalign(1.0);
    detail_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    detail_label.add_css_class("dim-label");
    content.append(&detail_label);

    row.set_child(Some(&content));
    row
}

fn build_header_row(kind: crate::results::SectionKind) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_can_focus(false);
    row.set_selectable(false);
    row.set_activatable(false);
    let label = gtk::Label::new(Some(kind.title()));
    label.set_halign(gtk::Align::Start);
    label.set_xalign(0.0);
    label.set_margin_top(6);
    label.set_margin_bottom(2);
    label.add_css_class("dim-label");
    row.set_child(Some(&label));
    row
}

fn build_no_results_row() -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_can_focus(false);
    row.set_selectable(false);
    row.set_activatable(false);
    let label = gtk::Label::new(Some(NO_RESULTS));
    label.set_halign(gtk::Align::Start);
    label.set_xalign(0.0);
    label.set_margin_top(8);
    label.set_margin_bottom(8);
    label.add_css_class("dim-label");
    row.set_child(Some(&label));
    row
}

/// Puts a new opening at the top after GTK has laid out the rendered rows.
fn reset_scroll(scroller: &gtk::ScrolledWindow) {
    scroller.vadjustment().set_value(0.0);
    let scroller = scroller.clone();
    glib::idle_add_local_once(move || {
        scroller.vadjustment().set_value(0.0);
    });
}

/// Pointer identity of a GTK object. A repaint can replace the widget for the
/// same logical result, so deferred work compares object identity, not item
/// keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WidgetId(usize);

impl WidgetId {
    fn of(object: &glib::Object) -> Self {
        Self(glib::object::ObjectType::as_ptr(object) as usize)
    }
}

/// The identity and attachment state a deferred result reveal must revalidate
/// when its callback runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeferredRevealTarget {
    captured_row: WidgetId,
    list: WidgetId,
    attached_parent: Option<WidgetId>,
    selected_row: Option<WidgetId>,
}

impl DeferredRevealTarget {
    /// A reveal is current only while the captured row is still attached to
    /// the same list and is still that list's selected row.
    fn is_current(self) -> bool {
        self.attached_parent == Some(self.list) && self.selected_row == Some(self.captured_row)
    }
}

/// Placement of one row relative to the current viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RevealGeometry {
    row_top: f64,
    row_height: f64,
    visible_top: f64,
    page_size: f64,
}

impl RevealGeometry {
    /// Smallest scroll offset that reveals the row, or `None` when it is
    /// already fully visible.
    fn offset(self) -> Option<f64> {
        let row_bottom = self.row_top + self.row_height;
        let visible_bottom = self.visible_top + self.page_size;
        if self.row_top < self.visible_top {
            Some(self.row_top)
        } else if row_bottom > visible_bottom {
            Some(row_bottom - self.page_size)
        } else {
            None
        }
    }
}

/// Applies the visibility rule only after the target is still current, so a
/// stale callback never reads the row allocation or moves the scroll.
fn deferred_reveal_offset(
    target: DeferredRevealTarget,
    geometry: impl FnOnce() -> RevealGeometry,
) -> Option<f64> {
    if !target.is_current() {
        return None;
    }
    geometry().offset()
}

/// Captures the identity and attachment state for a result-row reveal.
fn deferred_reveal_target(list: &gtk::ListBox, row: &gtk::ListBoxRow) -> DeferredRevealTarget {
    DeferredRevealTarget {
        captured_row: WidgetId::of(row.upcast_ref::<glib::Object>()),
        list: WidgetId::of(list.upcast_ref::<glib::Object>()),
        attached_parent: row
            .parent()
            .map(|parent| WidgetId::of(parent.upcast_ref::<glib::Object>())),
        selected_row: list
            .selected_row()
            .map(|selected| WidgetId::of(selected.upcast_ref::<glib::Object>())),
    }
}

fn observed_reveal_geometry(adjustment: &gtk::Adjustment, row: &gtk::ListBoxRow) -> RevealGeometry {
    let allocation = row.allocation();
    RevealGeometry {
        row_top: f64::from(allocation.y()),
        row_height: f64::from(allocation.height()),
        visible_top: adjustment.value(),
        page_size: adjustment.page_size(),
    }
}

fn reveal_row(scroller: &gtk::ScrolledWindow, row: &gtk::ListBoxRow) {
    let scroller = scroller.clone();
    let row = row.clone();
    glib::idle_add_local_once(move || {
        let adjustment = scroller.vadjustment();
        if let Some(offset) = observed_reveal_geometry(&adjustment, &row).offset() {
            adjustment.set_value(offset);
        }
    });
}

/// Queues a reveal that must still point at the selected, attached row when
/// it runs. This is the results-list reveal; manage and settings keep
/// `reveal_row`.
fn reveal_results_row(scroller: &gtk::ScrolledWindow, list: &gtk::ListBox, row: &gtk::ListBoxRow) {
    let scroller = scroller.clone();
    let list = list.clone();
    let row = row.clone();
    glib::idle_add_local_once(move || {
        let target = deferred_reveal_target(&list, &row);
        let offset = deferred_reveal_offset(target, || {
            observed_reveal_geometry(&scroller.vadjustment(), &row)
        });
        if let Some(offset) = offset {
            scroller.vadjustment().set_value(offset);
        }
    });
}

fn install_escape_handler(window: &gtk::Window, view: &PaletteView) {
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);

    let view = view.clone();
    controller.connect_key_pressed(move |_, key, _, _| {
        if key != gdk::Key::Escape {
            return glib::Propagation::Proceed;
        }
        if !view.handle_escape() {
            hide_with_restore(&view.window, &view.presentation, &view.focus_watch);
        }
        glib::Propagation::Stop
    });

    window.add_controller(controller);
}

fn install_close_handler(
    window: &gtk::Window,
    presentation: Rc<RefCell<Option<Presentation>>>,
    focus_watch: Rc<RefCell<Option<PaletteFocusWatch>>>,
) {
    window.connect_close_request(move |window| {
        hide_with_restore(window, &presentation, &focus_watch);
        glib::Propagation::Stop
    });
}

/// Stops observation, then hides and restores while the guard still accepts it.
fn hide_with_restore(
    window: &gtk::Window,
    presentation: &Rc<RefCell<Option<Presentation>>>,
    focus_watch: &Rc<RefCell<Option<PaletteFocusWatch>>>,
) {
    stop_shared_focus_watch(focus_watch);
    let presentation = presentation.borrow_mut().take();
    if let Some(presentation) = presentation {
        if let Err(error) = presentation.restore_guarded() {
            report_failure(&error);
        }
    }
    window.set_visible(false);
}

fn install_map_probe(window: &gtk::Window, probe: &Rc<Probe>) {
    let probe = probe.clone();
    window.connect_map(move |_| probe.note_mapped());
}

fn install_readiness_probe(
    window: &gtk::Window,
    search_entry: &gtk::SearchEntry,
    probe: Rc<Probe>,
) {
    let entry_for_active = search_entry.clone();
    let probe_for_active = probe.clone();
    window.connect_is_active_notify(move |window| {
        if window.is_active() && entry_for_active.has_focus() {
            probe_for_active.note_ready();
        }
    });

    let window_for_focus = window.clone();
    search_entry.connect_has_focus_notify(move |entry| {
        if window_for_focus.is_active() && entry.has_focus() {
            probe.note_ready();
        }
    });
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    use glib::MainLoop;

    use super::*;
    use crate::catalog::LaunchOrder;
    use crate::catalog_store::{catalog_path, CatalogStore};
    use crate::icon_http::PageFixture;
    use crate::results::SectionKind;
    use crate::x11_placement::{LogicalSize, ObservedGeometry, Placement};

    static GLIB_SOURCE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn queued(events: &[bool]) -> VecDeque<bool> {
        events.iter().copied().collect()
    }

    fn iterate_context(attempts: usize) {
        let context = glib::MainContext::default();
        for _ in 0..attempts {
            let _ = context.iteration(false);
        }
    }

    #[test]
    fn drains_a_buffered_batch_before_one_focus_check() {
        let mut events = queued(&[false, true, true]);
        let mut checks = 0;
        let decision = evaluate_batch(
            || Ok(events.pop_front()),
            || {
                checks += 1;
                Ok(false)
            },
        )
        .unwrap();

        assert_eq!(decision, BatchDecision::Dismiss);
        assert_eq!(checks, 1, "duplicate cues share one live check");
        assert!(events.is_empty());
    }

    #[test]
    fn keeps_open_without_a_cue_and_skips_the_focus_check() {
        let mut events = queued(&[false, false]);
        let mut checks = 0;
        let decision = evaluate_batch(
            || Ok(events.pop_front()),
            || {
                checks += 1;
                Ok(false)
            },
        )
        .unwrap();

        assert_eq!(decision, BatchDecision::KeepOpen);
        assert_eq!(checks, 0);
    }

    #[test]
    fn checks_live_focus_once_per_ready_batch() {
        let mut first = queued(&[true, true]);
        let mut checks = 0;
        let inside = evaluate_batch(
            || Ok(first.pop_front()),
            || {
                checks += 1;
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(inside, BatchDecision::KeepOpen);

        let mut second = queued(&[true]);
        let outside = evaluate_batch(
            || Ok(second.pop_front()),
            || {
                checks += 1;
                Ok(false)
            },
        )
        .unwrap();
        assert_eq!(outside, BatchDecision::Dismiss);
        assert_eq!(checks, 2);
    }

    #[test]
    fn fails_closed_when_draining_or_verifying_fails() {
        let mut checks = 0;
        let drain_error = evaluate_batch(
            || Err(PlacementError::ObservationFailed),
            || {
                checks += 1;
                Ok(true)
            },
        );
        assert_eq!(drain_error, Err(PlacementError::ObservationFailed));
        assert_eq!(checks, 0);

        let mut events = queued(&[true]);
        let verify_error = evaluate_batch(
            || Ok(events.pop_front()),
            || {
                checks += 1;
                Err(PlacementError::FocusCheckFailed)
            },
        );
        assert_eq!(verify_error, Err(PlacementError::FocusCheckFailed));
        assert_eq!(checks, 1);
    }

    #[test]
    fn buffered_startup_batch_is_processed_without_a_readiness_edge() {
        let mut events = queued(&[true, true]);
        let mut checks = 0;
        let decision = evaluate_batch(
            || Ok(events.pop_front()),
            || {
                checks += 1;
                Ok(false)
            },
        )
        .unwrap();

        assert_eq!(decision, BatchDecision::Dismiss);
        assert_eq!(checks, 1);
        assert!(events.is_empty(), "the whole buffered batch was drained");
    }

    struct MockFocusSource {
        fd: RawFd,
        read: RefCell<UnixStream>,
        cues: Rc<RefCell<VecDeque<bool>>>,
        owns: Rc<Cell<bool>>,
        checks: Rc<Cell<usize>>,
    }

    impl FocusEventSource for MockFocusSource {
        fn raw_fd(&self) -> RawFd {
            self.fd
        }

        fn next_cue(&self) -> Result<Option<bool>, PlacementError> {
            let mut buffer = [0u8; 8];
            let _ = self.read.borrow_mut().read(&mut buffer);
            Ok(self.cues.borrow_mut().pop_front())
        }

        fn owns_focus(&self) -> Result<bool, PlacementError> {
            self.checks.set(self.checks.get() + 1);
            Ok(self.owns.get())
        }
    }

    struct MockWatch {
        shared: Rc<RefCell<Option<FocusWatch<MockFocusSource>>>>,
        cues: Rc<RefCell<VecDeque<bool>>>,
        checks: Rc<Cell<usize>>,
        hides: Rc<Cell<usize>>,
        reports: Rc<Cell<usize>>,
        write: UnixStream,
    }

    fn mock_watch(opening: u64, cues: &[bool], owns: bool) -> MockWatch {
        let (read, write) = UnixStream::pair().expect("socket pair");
        read.set_nonblocking(true).expect("nonblocking socket");
        let cues = Rc::new(RefCell::new(queued(cues)));
        let owns = Rc::new(Cell::new(owns));
        let checks = Rc::new(Cell::new(0));
        let hides = Rc::new(Cell::new(0));
        let reports = Rc::new(Cell::new(0));

        let source = MockFocusSource {
            fd: read.as_raw_fd(),
            read: RefCell::new(read),
            cues: cues.clone(),
            owns,
            checks: checks.clone(),
        };
        let hides_for_hide = hides.clone();
        let hide: Rc<dyn Fn()> = Rc::new(move || {
            hides_for_hide.set(hides_for_hide.get() + 1);
        });
        let reports_for_report = reports.clone();
        let report: Rc<dyn Fn(&PlacementError)> = Rc::new(move |_| {
            reports_for_report.set(reports_for_report.get() + 1);
        });
        let shared = Rc::new(RefCell::new(Some(FocusWatch::new(
            opening, source, hide, report,
        ))));

        MockWatch {
            shared,
            cues,
            checks,
            hides,
            reports,
            write,
        }
    }

    #[test]
    fn focus_watch_arm_drains_startup_queue_without_a_readable_fd() {
        let _guard = GLIB_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let harness = mock_watch(1, &[true, true], false);

        let outcome = FocusWatch::arm(&harness.shared).expect("arm");

        assert!(matches!(outcome, ArmOutcome::Lost));
        assert_eq!(
            harness.checks.get(),
            1,
            "duplicate startup cues share one check"
        );
        assert_eq!(harness.hides.get(), 1);
        assert_eq!(harness.reports.get(), 0);
        assert!(
            harness.shared.borrow().is_none(),
            "loss removes the opening watch"
        );
    }

    #[test]
    fn focus_watch_readiness_drains_once_and_consumes_the_fd() {
        let _guard = GLIB_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut harness = mock_watch(1, &[], true);
        assert!(matches!(
            FocusWatch::arm(&harness.shared).expect("arm"),
            ArmOutcome::Armed
        ));
        assert_eq!(harness.checks.get(), 0);

        harness.cues.borrow_mut().extend([true, true]);
        harness.write.write_all(&[1]).expect("wake");
        iterate_context(8);

        assert_eq!(harness.checks.get(), 1, "one live check per batch");
        assert_eq!(harness.hides.get(), 0);
        assert_eq!(harness.reports.get(), 0);
        assert!(harness
            .shared
            .borrow()
            .as_ref()
            .is_some_and(|watch| watch.readiness.is_armed()));

        iterate_context(8);
        assert_eq!(harness.checks.get(), 1, "the reader consumed the wake byte");

        stop_shared_focus_watch(&harness.shared);
        assert!(harness.shared.borrow().is_none());
    }

    #[test]
    fn focus_watch_readiness_dismisses_and_break_prevents_later_callbacks() {
        let _guard = GLIB_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut harness = mock_watch(1, &[], false);
        assert!(matches!(
            FocusWatch::arm(&harness.shared).expect("arm"),
            ArmOutcome::Armed
        ));

        harness.cues.borrow_mut().push_back(true);
        harness.write.write_all(&[1]).expect("wake");
        iterate_context(8);

        assert_eq!(harness.checks.get(), 1);
        assert_eq!(harness.hides.get(), 1);
        assert_eq!(harness.reports.get(), 0);
        {
            let shared = harness.shared.borrow();
            let watch = shared.as_ref().expect("watch retained for cleanup");
            assert!(!watch.readiness.is_armed());
            assert!(!watch.readiness.has_source());
        }

        let _ = harness.write.write_all(&[2]);
        iterate_context(8);
        assert_eq!(harness.checks.get(), 1, "no callback after Break");
        assert_eq!(harness.hides.get(), 1);
    }

    #[test]
    fn focus_watch_stop_prevents_later_callbacks() {
        let _guard = GLIB_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut harness = mock_watch(1, &[], true);
        assert!(matches!(
            FocusWatch::arm(&harness.shared).expect("arm"),
            ArmOutcome::Armed
        ));

        stop_shared_focus_watch(&harness.shared);
        assert!(harness.shared.borrow().is_none());

        harness.cues.borrow_mut().push_back(true);
        let _ = harness.write.write_all(&[1]);
        iterate_context(8);

        assert_eq!(harness.checks.get(), 0);
        assert_eq!(harness.hides.get(), 0);
    }

    #[test]
    fn focus_watch_stale_opening_breaks_without_outcomes() {
        let _guard = GLIB_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut harness = mock_watch(1, &[], true);
        assert!(matches!(
            FocusWatch::arm(&harness.shared).expect("arm"),
            ArmOutcome::Armed
        ));

        if let Some(watch) = harness.shared.borrow_mut().as_mut() {
            watch.opening = 2;
        }
        harness.cues.borrow_mut().push_back(true);
        harness.write.write_all(&[1]).expect("wake");
        iterate_context(8);

        assert_eq!(harness.checks.get(), 0);
        assert_eq!(harness.hides.get(), 0);
        assert_eq!(harness.reports.get(), 0);
        let shared = harness.shared.borrow();
        let watch = shared.as_ref().expect("watch retained");
        assert!(!watch.readiness.is_armed());
        assert!(!watch.readiness.has_source());
    }

    #[test]
    fn readiness_source_stops_exactly_once_and_leaves_no_callback() {
        let _guard = GLIB_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (read, mut write) = UnixStream::pair().expect("socket pair");
        let main_loop = MainLoop::new(None, false);
        let calls = Rc::new(Cell::new(0));
        let watch = ReadinessWatch::new(1);

        let loop_for_action = main_loop.clone();
        let calls_for_action = calls.clone();
        watch
            .arm(read.as_raw_fd(), move || {
                calls_for_action.set(calls_for_action.get() + 1);
                loop_for_action.quit();
                glib::ControlFlow::Break
            })
            .expect("arm the readiness source");

        write.write_all(&[1]).expect("wake the source");
        main_loop.run();

        assert_eq!(calls.get(), 1);
        assert!(!watch.is_armed());
        assert!(!watch.has_source());

        watch.stop();
        assert_eq!(calls.get(), 1, "stopping a broken source is a no-op");

        write.write_all(&[2]).expect("write after break");
        iterate_context(8);
        assert_eq!(calls.get(), 1, "no callback survives the break");
    }

    #[test]
    fn stopping_before_readiness_prevents_the_callback() {
        let _guard = GLIB_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (read, mut write) = UnixStream::pair().expect("socket pair");
        let calls = Rc::new(Cell::new(0));
        let watch = ReadinessWatch::new(1);
        let calls_for_action = calls.clone();

        watch
            .arm(read.as_raw_fd(), move || {
                calls_for_action.set(calls_for_action.get() + 1);
                glib::ControlFlow::Continue
            })
            .expect("arm");

        watch.stop();
        assert!(!watch.has_source());

        write.write_all(&[1]).expect("wake");
        iterate_context(8);
        assert_eq!(calls.get(), 0);
        watch.stop();
    }

    #[test]
    fn a_stale_opening_breaks_without_running_the_action() {
        let _guard = GLIB_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (read, mut write) = UnixStream::pair().expect("socket pair");
        let calls = Rc::new(Cell::new(0));
        let watch = ReadinessWatch::new(1);
        let calls_for_action = calls.clone();

        watch
            .arm(read.as_raw_fd(), move || {
                calls_for_action.set(calls_for_action.get() + 1);
                glib::ControlFlow::Continue
            })
            .expect("arm");

        watch.state.borrow_mut().opening = 2;
        write.write_all(&[1]).expect("wake");
        iterate_context(8);

        assert_eq!(calls.get(), 0);
        assert!(!watch.is_armed());
        assert!(!watch.has_source());
    }

    #[test]
    fn dropping_the_watch_removes_the_source() {
        let _guard = GLIB_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (read, mut write) = UnixStream::pair().expect("socket pair");
        let calls = Rc::new(Cell::new(0));
        let watch = ReadinessWatch::new(1);
        let calls_for_action = calls.clone();

        watch
            .arm(read.as_raw_fd(), move || {
                calls_for_action.set(calls_for_action.get() + 1);
                glib::ControlFlow::Continue
            })
            .expect("arm");

        drop(watch);
        write.write_all(&[1]).expect("wake");
        iterate_context(8);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn enables_placement_debug_only_for_the_exact_value_one() {
        assert!(placement_debug_enabled(Some("1")));

        for value in [
            None,
            Some(""),
            Some("0"),
            Some("true"),
            Some("01"),
            Some(" 1"),
        ] {
            assert!(!placement_debug_enabled(value), "value: {value:?}");
        }
    }

    #[test]
    fn keeps_the_established_width_and_uses_the_natural_height() {
        assert_eq!(
            opening_logical_size(LayoutMeasurement {
                minimum_width: 400,
                minimum_height: 80,
                natural_height: 307,
            }),
            Some(LogicalSize {
                width: 640,
                height: 307,
            }),
        );
    }

    #[test]
    fn respects_larger_minimum_dimensions() {
        assert_eq!(
            opening_logical_size(LayoutMeasurement {
                minimum_width: 700,
                minimum_height: 320,
                natural_height: 300,
            }),
            Some(LogicalSize {
                width: 700,
                height: 320,
            }),
        );
    }

    #[test]
    fn rejects_unusable_layout_measurements() {
        assert_eq!(
            opening_logical_size(LayoutMeasurement {
                minimum_width: -1,
                minimum_height: 80,
                natural_height: 307,
            }),
            None,
        );
        assert_eq!(
            opening_logical_size(LayoutMeasurement {
                minimum_width: 400,
                minimum_height: -1,
                natural_height: 307,
            }),
            None,
        );
        assert_eq!(
            opening_logical_size(LayoutMeasurement {
                minimum_width: 400,
                minimum_height: 80,
                natural_height: 0,
            }),
            None,
        );
    }

    #[test]
    fn stale_icon_tickets_cannot_apply_to_a_newer_form() {
        assert!(!remote_ticket_matches(Some(7), 6));
        assert!(!remote_ticket_matches(None, 7));
        assert!(remote_ticket_matches(Some(7), 7));
    }

    #[test]
    fn remote_form_results_build_the_serialized_icon_commands() {
        let add = PendingRemoteForm::Add {
            name: "Uno".to_string(),
            url: "https://example.com/a".to_string(),
            icon_url: "https://cdn.example.com/a.png".to_string(),
            aliases: vec!["marina".to_string()],
        };
        assert_eq!(add.icon_url(), "https://cdn.example.com/a.png");
        assert_eq!(
            add.into_command(vec![1, 2, 3]),
            CatalogCommand::AddLinkIcon {
                name: "Uno".to_string(),
                url: "https://example.com/a".to_string(),
                icon_png: vec![1, 2, 3],
                aliases: vec!["marina".to_string()],
            },
        );

        let update = PendingRemoteForm::Update {
            original_url: "https://example.com/a".to_string(),
            name: "Uno".to_string(),
            url: "https://example.com/b".to_string(),
            icon_url: "https://cdn.example.com/b.png".to_string(),
            aliases: vec!["marina".to_string()],
        };
        assert_eq!(
            update.into_command(vec![4, 5]),
            CatalogCommand::UpdateLinkIcon {
                original_url: "https://example.com/a".to_string(),
                name: "Uno".to_string(),
                url: "https://example.com/b".to_string(),
                icon_png: vec![4, 5],
                aliases: Some(vec!["marina".to_string()]),
            },
        );

        let app = PendingRemoteForm::App {
            desktop_id: "editor.desktop".to_string(),
            icon_url: "https://cdn.example.com/app.png".to_string(),
            aliases: vec!["navegador".to_string()],
        };
        assert_eq!(
            app.into_command(vec![6]),
            CatalogCommand::SetAppIconBytes {
                desktop_id: "editor.desktop".to_string(),
                icon_png: vec![6],
                aliases: vec!["navegador".to_string()],
            },
        );
    }

    #[test]
    fn a_newer_form_survives_completion_and_hidden_saves_do_not_focus() {
        // A newer form has a newer request; an older completion cannot match it.
        assert!(!completion_matches(Some(7), 6));
        assert_eq!(
            completion_decision(completion_matches(Some(7), 6), true),
            CompletionDecision::KeepSurface,
        );
        assert!(completion_matches(Some(7), 7));
        assert_eq!(
            completion_decision(completion_matches(Some(7), 7), true),
            CompletionDecision::CloseSurface { focus_search: true },
        );
        assert_eq!(
            completion_decision(completion_matches(Some(7), 7), false),
            CompletionDecision::CloseSurface {
                focus_search: false
            },
        );
        assert!(!completion_matches(None, 7));
    }

    #[test]
    fn remove_action_is_available_only_while_editing_a_saved_link() {
        assert!(ViewMode::EditLink.shows_link_removal());

        for mode in [
            ViewMode::Results,
            ViewMode::AddLink,
            ViewMode::AppIcon,
            ViewMode::Manage,
            ViewMode::Settings,
        ] {
            assert!(!mode.shows_link_removal(), "mode: {mode:?}");
        }
    }

    #[test]
    fn inline_removal_confirmation_can_be_cancelled_without_a_pending_write() {
        let mut state = CatalogState {
            mode: ViewMode::EditLink,
            edit_original_url: Some("https://example.com/one".to_string()),
            ..CatalogState::default()
        };
        assert!(!state.remove_confirming);

        assert!(begin_removal(&mut state));
        assert!(state.remove_confirming);

        assert!(cancel_removal(&mut state));
        assert!(!state.remove_confirming);
        assert!(state.pending_removal_request.is_none());

        for mode in [
            ViewMode::Results,
            ViewMode::AddLink,
            ViewMode::AppIcon,
            ViewMode::Manage,
            ViewMode::Settings,
        ] {
            let mut other = CatalogState {
                mode,
                edit_original_url: Some("https://example.com/one".to_string()),
                ..CatalogState::default()
            };
            assert!(!begin_removal(&mut other), "mode: {mode:?}");
            assert!(!other.remove_confirming);
        }
    }

    #[test]
    fn removal_command_is_single_use_and_keeps_the_stored_url() {
        let mut state = CatalogState {
            mode: ViewMode::EditLink,
            edit_original_url: Some("https://example.com/one?q=1#f".to_string()),
            ..CatalogState::default()
        };
        let draft = LinkForm {
            name: "Renamed".to_string(),
            url: "https://elsewhere.example/new".to_string(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: String::new(),
        };

        assert_eq!(take_removal_command(&mut state, &draft), None);
        assert!(begin_removal(&mut state));
        assert_eq!(
            take_removal_command(&mut state, &draft),
            Some(CatalogCommand::DeleteLink {
                url: "https://example.com/one?q=1#f".to_string(),
            }),
        );
        assert!(!state.remove_confirming);
        assert_eq!(
            take_removal_command(&mut state, &draft),
            None,
            "a used confirmation cannot submit twice",
        );
    }

    fn removal_catalog() -> Catalog {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Uno", "https://example.com/one?q=1#f", None)
            .unwrap();
        catalog
    }

    #[test]
    fn removal_events_correlate_only_their_own_request_and_keep_state_on_failure() {
        let diagnostics = FaviconDiagnostics::default();
        let mut state = CatalogState {
            mode: ViewMode::EditLink,
            edit_original_url: Some("https://example.com/one?q=1#f".to_string()),
            pending_removal_request: Some(7),
            catalog: Some(removal_catalog()),
            ..CatalogState::default()
        };

        let outcome = handle_catalog_event(
            &mut state,
            CatalogEvent::Committed {
                request: 8,
                catalog: removal_catalog(),
                discovery: None,
            },
            &diagnostics,
        );
        assert!(matches!(
            outcome,
            CatalogEventOutcome::Continue {
                removed: false,
                close_form: false,
                ..
            }
        ));
        assert_eq!(state.pending_removal_request, Some(7));
        assert_eq!(state.mode, ViewMode::EditLink);

        let outcome = handle_catalog_event(
            &mut state,
            CatalogEvent::Failed {
                request: 8,
                error: CatalogError::Busy,
            },
            &diagnostics,
        );
        assert!(matches!(
            outcome,
            CatalogEventOutcome::Failed {
                form_failed: false,
                ..
            }
        ));
        assert_eq!(state.pending_removal_request, Some(7));
        assert_eq!(state.mode, ViewMode::EditLink);

        let outcome = handle_catalog_event(
            &mut state,
            CatalogEvent::Failed {
                request: 7,
                error: CatalogError::Busy,
            },
            &diagnostics,
        );
        assert!(matches!(
            outcome,
            CatalogEventOutcome::Failed {
                form_failed: true,
                ..
            }
        ));
        assert!(state.pending_removal_request.is_none());
        assert!(!state.remove_confirming);
        assert_eq!(state.mode, ViewMode::EditLink);
        assert_eq!(
            state
                .catalog
                .as_ref()
                .expect("published catalog")
                .links
                .len(),
            1,
        );

        let mut state = CatalogState {
            mode: ViewMode::EditLink,
            edit_original_url: Some("https://example.com/one?q=1#f".to_string()),
            pending_removal_request: Some(9),
            catalog: Some(removal_catalog()),
            ..CatalogState::default()
        };
        let outcome = handle_catalog_event(
            &mut state,
            CatalogEvent::Committed {
                request: 9,
                catalog: Catalog::empty(),
                discovery: None,
            },
            &diagnostics,
        );
        assert!(matches!(
            outcome,
            CatalogEventOutcome::Continue {
                removed: true,
                close_form: false,
                ..
            }
        ));
        assert!(state
            .catalog
            .as_ref()
            .expect("published catalog")
            .links
            .is_empty());
        assert_eq!(state.notice.as_deref(), Some(REMOVED_NOTICE));
    }

    #[test]
    fn live_tab_status_distinguishes_unavailable_from_no_matches() {
        assert_eq!(
            live_tabs_message(LiveTabsStatus::Off, QueryScope::Tabs, 0),
            Some(LIVE_TABS_OFF.to_string())
        );
        assert_eq!(
            live_tabs_message(LiveTabsStatus::Collecting, QueryScope::Tabs, 0),
            Some(LIVE_TABS_LOADING.to_string())
        );
        assert_eq!(
            live_tabs_message(LiveTabsStatus::Active, QueryScope::Tabs, 0),
            Some("No open tabs".to_string())
        );
        assert_eq!(
            live_tabs_message(LiveTabsStatus::Active, QueryScope::Tabs, 12),
            Some("12 tabs".to_string())
        );
        assert_eq!(
            live_tabs_message(LiveTabsStatus::Active, QueryScope::Tabs, 1),
            Some("1 tab".to_string())
        );
        assert_eq!(
            live_tabs_message(LiveTabsStatus::Revoked, QueryScope::All, 0),
            Some(LIVE_TABS_REVOKED.to_string())
        );
        assert_eq!(
            live_tabs_message(LiveTabsStatus::Disconnected, QueryScope::All, 0),
            Some(LIVE_TABS_DISCONNECTED.to_string())
        );
        assert_eq!(
            live_tabs_message(LiveTabsStatus::Off, QueryScope::All, 0),
            None
        );
        assert_eq!(
            live_tabs_message(LiveTabsStatus::Active, QueryScope::All, 4),
            None
        );
    }

    #[test]
    fn saved_url_inventory_warnings_explain_every_not_ready_state() {
        assert_eq!(
            saved_url_inventory_message(LiveTabsStatus::Off),
            LIVE_TABS_OFF
        );
        assert_eq!(
            saved_url_inventory_message(LiveTabsStatus::Collecting),
            LIVE_TABS_LOADING
        );
        assert_eq!(
            saved_url_inventory_message(LiveTabsStatus::Revoked),
            LIVE_TABS_REVOKED
        );
        assert_eq!(
            saved_url_inventory_message(LiveTabsStatus::Disconnected),
            LIVE_TABS_DISCONNECTED
        );
        assert_eq!(
            saved_url_inventory_message(LiveTabsStatus::Active),
            LIVE_TABS_UNAVAILABLE,
        );
    }

    #[test]
    fn exact_live_tab_icons_are_resolved_at_the_palette_boundary() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link(
                "Saved",
                "https://example.com/a?q=1#f",
                Some("icon-0123abcd.png".to_string()),
            )
            .unwrap();

        let exact = tab_entries(&[TabEntryInput {
            generation: 7,
            tab_id: 11,
            window_id: 2,
            title: "Page".to_string(),
            url: "https://example.com/a?q=1#f".to_string(),
            domain: "example.com".to_string(),
            saved_name: Some("Saved".to_string()),
            saved_aliases: Vec::new(),
        }]);
        assert_eq!(
            row_icon_choice(&catalog, &LiveFaviconCache::default(), &exact[0]),
            RowIconChoice::Saved("icon-0123abcd.png".to_string())
        );

        let changed = tab_entries(&[TabEntryInput {
            generation: 7,
            tab_id: 12,
            window_id: 2,
            title: "Page".to_string(),
            url: "https://example.com/a?q=2#f".to_string(),
            domain: "example.com".to_string(),
            saved_name: None,
            saved_aliases: Vec::new(),
        }]);
        assert_eq!(
            row_icon_choice(&catalog, &LiveFaviconCache::default(), &changed[0]),
            RowIconChoice::Generic
        );

        let saved = Entry::new(
            "link:https://example.com/a?q=1#f",
            "Saved",
            crate::results::SectionKind::Openable,
        )
        .with_action(EntryAction::OpenUrl(
            "https://example.com/a?q=1#f".to_string(),
        ));
        assert_eq!(
            row_icon_choice(&catalog, &LiveFaviconCache::default(), &saved),
            RowIconChoice::Saved("icon-0123abcd.png".to_string())
        );
    }

    #[test]
    fn stage_lines_report_only_geometry() {
        let prepared = format_stage(
            "prepared",
            StageGeometry::from(Placement {
                x: 2006,
                y: 402,
                width: 640,
                height: 307,
            }),
        );
        let presented = format_stage(
            "presented",
            StageGeometry::from(ObservedGeometry {
                x: 1453,
                y: 119,
                width: 640,
                height: 307,
            }),
        );

        assert_eq!(
            prepared,
            "turbo-launcher placement: stage=prepared size=640x307 position=2006,402",
        );
        assert_eq!(
            presented,
            "turbo-launcher placement: stage=presented size=640x307 position=1453,119",
        );
        for line in [prepared, presented] {
            assert!(!line.contains("query"));
            assert!(!line.contains("title"));
            assert!(!line.contains("text"));
        }
    }

    #[test]
    fn scheduling_happens_only_for_a_committed_save_with_a_discovery_job() {
        let job = DiscoveryJob {
            ticket: 9,
            url: "https://example.com/a?q=1#f".to_string(),
        };
        let committed = CatalogEvent::Committed {
            request: 3,
            catalog: Catalog::empty(),
            discovery: Some(job.clone()),
        };
        assert_eq!(scheduled_discovery(&committed), Some(job.clone()));

        for event in [
            CatalogEvent::Committed {
                request: 4,
                catalog: Catalog::empty(),
                discovery: None,
            },
            CatalogEvent::Loaded(Ok(Catalog::empty())),
            CatalogEvent::DiscoveryIgnored { request: 5 },
            CatalogEvent::Failed {
                request: 6,
                error: CatalogError::Busy,
            },
        ] {
            assert_eq!(scheduled_discovery(&event), None, "event: {event:?}");
        }
    }

    #[test]
    fn discovery_success_builds_the_guarded_attachment_with_the_worker_ticket() {
        let event = IconDiscoveryEvent::Completed {
            ticket: 41,
            url: "https://example.com/a?q=1#f".to_string(),
            result: Ok(crate::icons::NormalizedIcon {
                bytes: vec![1, 2, 3],
                width: 1,
                height: 1,
            }),
        };
        assert_eq!(
            discovery_attach(event),
            Some(CatalogCommand::AttachDiscoveredIcon {
                ticket: 41,
                url: "https://example.com/a?q=1#f".to_string(),
                icon_png: vec![1, 2, 3],
            }),
        );
    }

    #[test]
    fn discovery_failure_never_builds_an_attachment_or_touches_the_notice() {
        let event = IconDiscoveryEvent::Completed {
            ticket: 41,
            url: "https://example.com/a".to_string(),
            result: Err(IconFetchError::NoIconDeclared),
        };
        assert_eq!(discovery_attach(event), None);
    }

    #[test]
    fn pending_accounting_is_bounded_and_resets_after_worker_errors() {
        let pending = Cell::new(0);
        for _ in 0..NETWORK_PENDING_LIMIT {
            assert!(pending_begin(&pending));
        }
        assert_eq!(pending.get(), NETWORK_PENDING_LIMIT);
        assert!(!pending_begin(&pending), "the bound must reject more work");

        pending_finish(&pending);
        assert_eq!(pending.get(), NETWORK_PENDING_LIMIT - 1);
        pending_reset(&pending);
        assert!(pending_is_idle(&pending));
        pending_finish(&pending);
        assert_eq!(pending.get(), 0, "finishing an empty count saturates");
    }

    #[test]
    fn catalog_request_ids_only_suppress_the_automatic_save_notice() {
        let mut automatic = HashSet::new();
        automatic.insert(77);
        assert!(take_automatic_request(&mut automatic, 77));
        assert!(!take_automatic_request(&mut automatic, 77));
        assert!(automatic.is_empty());
    }

    #[test]
    fn favicon_trace_selects_only_link_form_saves_and_discovery_outcomes() {
        assert_eq!(
            link_save_submit_trace(ViewMode::AddLink),
            Some(FaviconTrace::SaveSubmitAdd),
        );
        assert_eq!(
            link_save_submit_trace(ViewMode::EditLink),
            Some(FaviconTrace::SaveSubmitEdit),
        );
        for mode in [
            ViewMode::Results,
            ViewMode::AppIcon,
            ViewMode::Manage,
            ViewMode::Settings,
        ] {
            assert_eq!(link_save_submit_trace(mode), None, "mode: {mode:?}");
        }

        let (diagnostics, trace) = FaviconDiagnostics::recording();
        let mut state = CatalogState::default();
        note_link_save(&mut state, 7, &diagnostics);
        assert_eq!(state.pending_form_request, Some(7));
        assert!(state.pending_link_save);
        assert_eq!(
            trace.lock().expect("trace lines").as_slice(),
            ["turbo-launcher favicon: stage=save-result outcome=queued"],
        );

        let job = DiscoveryJob {
            ticket: 3,
            url: "https://example.com/a".to_string(),
        };
        assert_eq!(
            commit_discovery_trace(true, Some(&job)),
            Some(FaviconTrace::DiscoveryScheduled),
        );
        assert_eq!(
            commit_discovery_trace(true, None),
            Some(FaviconTrace::DiscoveryNotScheduled),
        );
        assert_eq!(commit_discovery_trace(false, Some(&job)), None);
        assert_eq!(commit_discovery_trace(false, None), None);
    }

    struct TempCatalog(PathBuf);

    impl TempCatalog {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "turbo-launcher-palette-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("catalog directory");
            Self(path)
        }
    }

    impl Drop for TempCatalog {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const EVENT_WAIT: Duration = Duration::from_secs(5);
    const EVENT_POLL: Duration = Duration::from_millis(1);

    fn next_catalog_event(worker: &CatalogWorker) -> CatalogEvent {
        let deadline = Instant::now() + EVENT_WAIT;
        loop {
            match worker.poll_result() {
                Ok(Some(event)) => return event,
                Ok(None) => {}
                Err(()) => panic!("catalog worker stopped"),
            }
            assert!(
                Instant::now() < deadline,
                "bounded wait for a catalog event",
            );
            std::thread::sleep(EVENT_POLL);
        }
    }

    fn next_discovery_event(worker: &IconHttpWorker) -> IconDiscoveryEvent {
        let deadline = Instant::now() + EVENT_WAIT;
        loop {
            match worker.poll_discovery() {
                Ok(Some(event)) => return event,
                Ok(None) => {}
                Err(()) => panic!("icon worker stopped"),
            }
            assert!(
                Instant::now() < deadline,
                "bounded wait for a discovery event",
            );
            std::thread::sleep(EVENT_POLL);
        }
    }

    struct RestoreCatalogPermissions(PathBuf);

    impl Drop for RestoreCatalogPermissions {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    fn seeded_link_catalog(root: &std::path::Path, links: &[(&str, &str)]) {
        let links: Vec<serde_json::Value> = links
            .iter()
            .map(|(name, url)| serde_json::json!({"name": name, "url": url}))
            .collect();
        let catalog = serde_json::json!({
            "version": 1,
            "links": links,
            "apps": [],
        });
        fs::write(
            catalog_path(root),
            serde_json::to_vec_pretty(&catalog).expect("seeded catalog json"),
        )
        .expect("seeded catalog");
    }

    fn load_into_state(worker: &CatalogWorker, state: &mut CatalogState) {
        let loaded = next_catalog_event(worker);
        assert!(matches!(
            handle_catalog_event(state, loaded, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue {
                close_form: false,
                discovery: None,
                removed: false,
            }
        ));
    }

    fn png_bytes(color: [u8; 4]) -> Vec<u8> {
        use image::ImageEncoder;
        let pixels = image::RgbaImage::from_pixel(4, 4, image::Rgba(color));
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(pixels.as_raw(), 4, 4, image::ExtendedColorType::Rgba8)
            .expect("encode png");
        bytes
    }

    #[test]
    fn edit_form_aliases_commit_with_remote_icons_and_failures_preserve_prior_aliases() {
        let directory = TempCatalog::new();
        let root = directory.0.clone();
        let url = "https://example.com/one?q=1#f";
        seeded_link_catalog(&root, &[("Café Uno", url)]);

        let worker = CatalogWorker::spawn(root.clone());
        let mut state = CatalogState::default();
        load_into_state(&worker, &mut state);
        let link = state.catalog.as_ref().expect("published catalog").links[0].clone();
        let mut edit = LinkEditForm::from_link(&link);

        edit.fields.aliases = "  marina \nMARINA \npuerto".to_string();
        worker
            .submit(edit.update_command().expect("valid alias edit"))
            .unwrap();
        let committed = next_catalog_event(&worker);
        assert!(matches!(
            handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue { .. }
        ));
        assert_eq!(
            state
                .catalog
                .as_ref()
                .expect("published catalog")
                .aliases_for_link(url),
            ["marina", "puerto"],
        );

        edit.fields.icon_url = "https://cdn.example.com/a.png".to_string();
        edit.fields.aliases = "marina\npuerto\ndocs".to_string();
        let remote = edit.remote_icon().expect("valid remote form").expect("URL");
        let pending = PendingRemoteForm::Update {
            original_url: edit.original_url.clone(),
            name: remote.name,
            url: remote.url,
            icon_url: remote.icon_url,
            aliases: remote.aliases,
        };
        worker
            .submit(pending.into_command(png_bytes([10, 20, 30, 255])))
            .unwrap();
        let committed = next_catalog_event(&worker);
        assert!(matches!(
            handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue { .. }
        ));
        let catalog = state.catalog.as_ref().expect("published catalog");
        assert_eq!(
            catalog.aliases_for_link(url),
            ["marina", "puerto", "docs"],
            "the explicit URL icon import commits aliases together",
        );
        assert!(catalog.links[0].icon.is_some());

        let persisted_before = fs::read(catalog_path(&root)).expect("persisted catalog");
        let guard = RestoreCatalogPermissions(root.clone());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).expect("read-only root");
        let mut failed_edit = edit.clone();
        failed_edit.fields.icon_url = String::new();
        failed_edit.fields.aliases = "changed".to_string();
        let request = worker
            .submit(failed_edit.update_command().expect("valid draft"))
            .unwrap();
        state.pending_form_request = Some(request);
        let failed = next_catalog_event(&worker);
        assert!(
            matches!(failed, CatalogEvent::Failed { request: event_request, .. } if event_request == request),
            "a read-only catalog root must fail the write: {failed:?}",
        );
        let outcome = handle_catalog_event(&mut state, failed, &FaviconDiagnostics::default());
        assert!(matches!(
            outcome,
            CatalogEventOutcome::Failed {
                form_failed: true,
                ..
            }
        ));
        drop(guard);

        assert_eq!(
            fs::read(catalog_path(&root)).expect("persisted catalog"),
            persisted_before,
        );
        assert_eq!(
            state
                .catalog
                .as_ref()
                .expect("published catalog")
                .aliases_for_link(url),
            ["marina", "puerto", "docs"],
        );

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().expect("reload");
        assert_eq!(catalog.aliases_for_link(url), ["marina", "puerto", "docs"]);
    }

    #[test]
    fn confirmed_edit_removal_commits_through_the_real_writer() {
        let directory = TempCatalog::new();
        let root = directory.0.clone();
        let removed_url = "https://example.com/one?q=1#f";
        let kept_url = "https://docs.example.org/two";
        seeded_link_catalog(&root, &[("Café Uno", removed_url), ("Dos", kept_url)]);

        let worker = CatalogWorker::spawn(root.clone());
        let mut state = CatalogState::default();
        load_into_state(&worker, &mut state);

        state.mode = ViewMode::EditLink;
        state.edit_original_url = Some(removed_url.to_string());
        assert!(begin_removal(&mut state));
        let draft = LinkForm {
            name: "Renamed".to_string(),
            url: "https://elsewhere.example/new".to_string(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: String::new(),
        };
        let command = take_removal_command(&mut state, &draft).expect("confirmed removal");
        assert_eq!(
            command,
            CatalogCommand::DeleteLink {
                url: removed_url.to_string(),
            },
        );

        let request = worker.submit(command).expect("accepted removal");
        state.pending_removal_request = Some(request);
        let committed = next_catalog_event(&worker);
        let outcome = handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default());
        assert!(matches!(
            outcome,
            CatalogEventOutcome::Continue {
                removed: true,
                close_form: false,
                discovery: None,
            }
        ));

        let catalog = state.catalog.as_ref().expect("published catalog");
        assert!(!catalog.links.iter().any(|link| link.url == removed_url));
        assert_eq!(catalog.links.len(), 1);

        let persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(catalog_path(&root)).expect("persisted catalog"))
                .expect("catalog json");
        let links = persisted["links"].as_array().expect("links");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["url"], kept_url);
        assert_eq!(links[0]["name"], "Dos");
    }

    #[test]
    fn failed_edit_removal_preserves_the_saved_link_and_edit_session() {
        let directory = TempCatalog::new();
        let root = directory.0.clone();
        let url = "https://example.com/one?q=1#f";
        seeded_link_catalog(&root, &[("Café Uno", url)]);

        let worker = CatalogWorker::spawn(root.clone());
        let mut state = CatalogState::default();
        load_into_state(&worker, &mut state);

        state.mode = ViewMode::EditLink;
        state.edit_original_url = Some(url.to_string());
        assert!(begin_removal(&mut state));
        let command =
            take_removal_command(&mut state, &LinkForm::default()).expect("confirmed removal");
        let form_ticket = state.form_ticket;

        let guard = RestoreCatalogPermissions(root.clone());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).expect("read-only root");
        let request = worker.submit(command).expect("accepted removal");
        state.pending_removal_request = Some(request);
        let failed = next_catalog_event(&worker);
        assert!(
            matches!(failed, CatalogEvent::Failed { request: event_request, .. } if event_request == request),
            "a read-only catalog root must fail the write: {failed:?}",
        );

        let outcome = handle_catalog_event(&mut state, failed, &FaviconDiagnostics::default());
        assert!(matches!(
            outcome,
            CatalogEventOutcome::Failed {
                form_failed: true,
                manage: false,
                ..
            }
        ));
        assert_eq!(state.mode, ViewMode::EditLink);
        assert_eq!(state.edit_original_url.as_deref(), Some(url));
        assert_eq!(state.form_ticket, form_ticket);
        assert!(state.pending_removal_request.is_none());
        assert!(!state.remove_confirming);
        assert!(state
            .catalog
            .as_ref()
            .expect("published catalog")
            .links
            .iter()
            .any(|link| link.url == url));

        let persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(catalog_path(&root)).expect("persisted catalog"))
                .expect("catalog json");
        assert!(persisted["links"]
            .as_array()
            .expect("links")
            .iter()
            .any(|link| link["url"] == url));
        drop(guard);
    }

    fn run_legacy_edit_save(
        diagnostics: FaviconDiagnostics,
        fixture: &PageFixture,
        url: &str,
    ) -> (Vec<u8>, Vec<u8>) {
        let directory = TempCatalog::new();
        let root = directory.0.clone();
        let legacy = serde_json::json!({
            "version": 1,
            "links": [{"name": "Legacy", "url": url}],
            "apps": [],
        });
        fs::write(
            catalog_path(&root),
            serde_json::to_vec_pretty(&legacy).expect("legacy catalog json"),
        )
        .expect("legacy catalog");

        let catalog_worker = CatalogWorker::spawn(root.clone());
        let mut state = CatalogState::default();
        let loaded = next_catalog_event(&catalog_worker);
        let outcome = handle_catalog_event(&mut state, loaded, &diagnostics);
        assert!(matches!(
            outcome,
            CatalogEventOutcome::Continue {
                close_form: false,
                discovery: None,
                removed: false,
            }
        ));

        let request = catalog_worker
            .submit(CatalogCommand::UpdateLink {
                original_url: url.to_string(),
                name: "Legacy".to_string(),
                url: url.to_string(),
                icon_source: None,
                aliases: None,
            })
            .expect("accepted edit save");
        note_link_save(&mut state, request, &diagnostics);

        let committed = next_catalog_event(&catalog_worker);
        let outcome = handle_catalog_event(&mut state, committed, &diagnostics);
        let CatalogEventOutcome::Continue {
            close_form: true,
            discovery: Some(job),
            removed: false,
        } = outcome
        else {
            panic!("legacy edit save must commit and schedule discovery");
        };
        let after_edit = fs::read(catalog_path(&root)).expect("saved edit");

        let icon_worker = fixture.worker(diagnostics.clone());
        let pending = Cell::new(0);
        assert!(enqueue_discovery(&icon_worker, &pending, job, &diagnostics,));
        let discovery = next_discovery_event(&icon_worker);
        let command = discovery_attach(discovery).expect("ready fixture icon");
        assert!(
            enqueue_automatic_attach(&catalog_worker, &mut state, command, &diagnostics,).is_some()
        );

        let committed = next_catalog_event(&catalog_worker);
        let outcome = handle_catalog_event(&mut state, committed, &diagnostics);
        assert!(matches!(
            outcome,
            CatalogEventOutcome::Continue {
                close_form: false,
                discovery: None,
                removed: false,
            }
        ));
        let after_attach = fs::read(catalog_path(&root)).expect("saved attachment");

        let saturated = Cell::new(NETWORK_PENDING_LIMIT);
        assert!(!enqueue_discovery(
            &icon_worker,
            &saturated,
            DiscoveryJob {
                ticket: u64::MAX,
                url: url.to_string(),
            },
            &diagnostics,
        ));
        assert_eq!(
            after_attach,
            fs::read(catalog_path(&root)).expect("refused discovery leaves state"),
        );

        (after_edit, after_attach)
    }

    #[test]
    fn count_commits_are_silent_and_a_missing_link_never_creates_a_record() {
        let directory = TempCatalog::new();
        let root = directory.0.clone();
        let url = "https://example.com/one?q=1#f";
        seeded_link_catalog(&root, &[("Café Uno", url)]);
        let worker = CatalogWorker::spawn(root.clone());
        let mut state = CatalogState::default();
        load_into_state(&worker, &mut state);
        state.notice = Some("Existing notice".to_string());

        let request = worker
            .submit(CatalogCommand::RecordLinkLaunch {
                url: url.to_string(),
            })
            .expect("accepted counter update");
        state.count_requests.insert(request);
        let committed = next_catalog_event(&worker);
        assert!(matches!(
            handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue { .. }
        ));
        assert_eq!(state.catalog.as_ref().unwrap().link_launch_count(url), 1);
        assert_eq!(
            state.notice.as_deref(),
            Some("Existing notice"),
            "a counter commit never claims a user-visible save",
        );

        let before = state.catalog.as_ref().unwrap().links.len();
        let request = worker
            .submit(CatalogCommand::RecordLinkLaunch {
                url: "https://example.com/missing".to_string(),
            })
            .expect("accepted no-op");
        state.count_requests.insert(request);
        let committed = next_catalog_event(&worker);
        assert!(matches!(
            handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue { .. }
        ));
        assert_eq!(state.catalog.as_ref().unwrap().links.len(), before);
        assert_eq!(
            state.catalog.as_ref().unwrap().link_launch_count(url),
            1,
            "a missing link leaves every existing total alone",
        );

        let request = worker
            .submit(CatalogCommand::RecordAppLaunch {
                desktop_id: "editor.desktop".to_string(),
            })
            .expect("accepted app counter");
        state.count_requests.insert(request);
        let committed = next_catalog_event(&worker);
        assert!(matches!(
            handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue { .. }
        ));
        assert_eq!(
            state
                .catalog
                .as_ref()
                .unwrap()
                .app_launch_count("editor.desktop"),
            1,
        );

        let guard = RestoreCatalogPermissions(root.clone());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).expect("read-only root");
        let request = worker
            .submit(CatalogCommand::RecordLinkLaunch {
                url: url.to_string(),
            })
            .expect("accepted counter update");
        state.count_requests.insert(request);
        let failed = next_catalog_event(&worker);
        assert!(
            matches!(failed, CatalogEvent::Failed { request: event_request, .. } if event_request == request)
        );
        assert!(
            matches!(
                handle_catalog_event(&mut state, failed, &FaviconDiagnostics::default()),
                CatalogEventOutcome::Idle,
            ),
            "a failed counter write stays silent",
        );
        assert_eq!(state.catalog.as_ref().unwrap().link_launch_count(url), 1);
        drop(guard);
    }

    #[test]
    fn settings_apply_after_the_matching_commit_and_failures_preserve_prior_totals() {
        let directory = TempCatalog::new();
        let root = directory.0.clone();
        let url = "https://example.com/one?q=1#f";
        let worker = CatalogWorker::spawn(root.clone());
        let mut state = CatalogState::default();
        load_into_state(&worker, &mut state);

        let _add = worker
            .submit(CatalogCommand::AddLink {
                name: "Café Uno".to_string(),
                url: url.to_string(),
                icon_source: None,
                aliases: vec!["marina".to_string()],
            })
            .expect("accepted add");
        let committed = next_catalog_event(&worker);
        assert!(matches!(
            handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue { .. }
        ));
        for _ in 0..2 {
            let request = worker
                .submit(CatalogCommand::RecordLinkLaunch {
                    url: url.to_string(),
                })
                .expect("accepted counter");
            state.count_requests.insert(request);
            let committed = next_catalog_event(&worker);
            assert!(matches!(
                handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default()),
                CatalogEventOutcome::Continue { .. }
            ));
        }

        let request = worker
            .submit(CatalogCommand::SetLaunchOrder {
                order: LaunchOrder::CurrentOrder,
            })
            .expect("accepted order");
        state.pending_settings_request = Some(request);
        state.pending_settings_notice = Some("Saved".to_string());
        let unrelated = CatalogEvent::Committed {
            request: request.wrapping_add(1000),
            catalog: state.catalog.clone().expect("published catalog"),
            discovery: None,
        };
        assert!(matches!(
            handle_catalog_event(&mut state, unrelated, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue { .. }
        ));
        assert_eq!(state.pending_settings_request, Some(request));
        assert_eq!(
            state.catalog.as_ref().unwrap().launch_order,
            LaunchOrder::MostOpened,
            "an unrelated commit never applies a pending preference",
        );

        let committed = next_catalog_event(&worker);
        assert!(matches!(
            handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue { .. }
        ));
        assert!(state.pending_settings_request.is_none());
        assert_eq!(
            state.catalog.as_ref().unwrap().launch_order,
            LaunchOrder::CurrentOrder,
        );
        assert_eq!(state.notice.as_deref(), Some("Saved"));

        let request = worker
            .submit(CatalogCommand::ResetLaunchCounts)
            .expect("accepted reset");
        state.pending_settings_request = Some(request);
        state.pending_settings_notice = Some("Launch counts reset".to_string());
        let committed = next_catalog_event(&worker);
        assert!(matches!(
            handle_catalog_event(&mut state, committed, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Continue { .. }
        ));
        let catalog = state.catalog.as_ref().unwrap();
        assert_eq!(catalog.link_launch_count(url), 0);
        assert!(catalog.app_launch_counts.is_empty());
        assert_eq!(catalog.launch_order, LaunchOrder::CurrentOrder);
        assert_eq!(catalog.aliases_for_link(url), ["marina"]);
        assert_eq!(state.notice.as_deref(), Some("Launch counts reset"));

        let guard = RestoreCatalogPermissions(root.clone());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).expect("read-only root");
        let request = worker
            .submit(CatalogCommand::SetLaunchOrder {
                order: LaunchOrder::MostOpened,
            })
            .expect("accepted order");
        state.pending_settings_request = Some(request);
        state.pending_settings_notice = Some("Saved".to_string());
        let failed = next_catalog_event(&worker);
        assert!(
            matches!(failed, CatalogEvent::Failed { request: event_request, .. } if event_request == request)
        );
        assert!(matches!(
            handle_catalog_event(&mut state, failed, &FaviconDiagnostics::default()),
            CatalogEventOutcome::Failed {
                form_failed: false,
                ..
            }
        ));
        assert!(state.pending_settings_request.is_none());
        assert_eq!(
            state.catalog.as_ref().unwrap().launch_order,
            LaunchOrder::CurrentOrder,
            "a failed preference write never applies",
        );
        drop(guard);

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().expect("reload");
        assert_eq!(catalog.launch_order, LaunchOrder::CurrentOrder);
        assert_eq!(catalog.link_launch_count(url), 0);
        assert_eq!(catalog.aliases_for_link(url), ["marina"]);
        assert!(catalog.links.iter().any(|link| link.url == url));
    }

    #[test]
    fn a_legacy_iconless_edit_save_dispatches_through_the_real_workers() {
        let fixture = PageFixture::two_ready_flows();
        let url = fixture.url();
        let (off_edit, off_attach) = {
            let (diagnostics, trace) = FaviconDiagnostics::silent_recording();
            let bytes = run_legacy_edit_save(diagnostics, &fixture, &url);
            assert!(trace.lock().expect("trace lines").is_empty());
            bytes
        };
        let (diagnostics, trace) = FaviconDiagnostics::recording();
        let (on_edit, on_attach) = run_legacy_edit_save(diagnostics, &fixture, &url);

        assert_eq!(off_edit, on_edit);
        assert_eq!(off_attach, on_attach);

        let edited: serde_json::Value = serde_json::from_slice(&on_edit).expect("edited catalog");
        assert!(edited["links"][0].get("icon").is_none());
        let attached: serde_json::Value =
            serde_json::from_slice(&on_attach).expect("attached catalog");
        assert_eq!(attached["links"][0]["icon_discovered"], true);
        assert!(attached["links"][0]["icon"].is_string());

        let labels = trace.lock().expect("trace lines").clone();
        assert_eq!(
            &labels[..3],
            [
                "turbo-launcher favicon: stage=save-result outcome=queued",
                "turbo-launcher favicon: stage=save-result outcome=committed",
                "turbo-launcher favicon: stage=discovery outcome=scheduled",
            ],
        );
        assert_eq!(
            labels
                .iter()
                .filter(|line| **line == "turbo-launcher favicon: stage=discovery outcome=enqueued")
                .count(),
            1,
        );
        let position = |needle: &str| {
            labels
                .iter()
                .position(|line| line == needle)
                .unwrap_or_else(|| panic!("missing label: {needle}"))
        };
        let page = position("turbo-launcher favicon: stage=page-fetch");
        let candidate = position("turbo-launcher favicon: stage=candidate-fetch");
        let ready = position("turbo-launcher favicon: stage=image outcome=ready");
        let attach_queued = position("turbo-launcher favicon: stage=attach outcome=queued");
        let attach_committed = position("turbo-launcher favicon: stage=attach outcome=committed");
        assert!(page < candidate, "page before candidate: {labels:?}");
        assert!(candidate < ready, "candidate before ready: {labels:?}");
        assert!(
            ready < attach_queued,
            "ready before attach enqueue: {labels:?}",
        );
        assert!(
            attach_queued < attach_committed,
            "attach enqueue before commit: {labels:?}",
        );
        assert_eq!(
            labels.last().map(String::as_str),
            Some("turbo-launcher favicon: stage=discovery outcome=refused"),
        );
    }

    fn live_icon(width: u32) -> LiveFavicon {
        LiveFavicon {
            width,
            height: width,
            rgba: vec![7; (width * width * 4) as usize],
        }
    }

    fn live_key(tab_id: i64, url: &str) -> LiveFaviconKey {
        LiveFaviconKey {
            generation: 7,
            tab_id,
            window_id: 2,
            url: url.to_string(),
        }
    }

    #[test]
    fn transient_live_icons_are_bounded_and_evicted_oldest_first() {
        let mut cache = LiveFaviconCache::default();
        cache.begin_revision(3);
        for index in 0..=LIVE_ICON_CACHE_LIMIT {
            cache.insert(
                live_key(index as i64, &format!("https://example.com/{index}")),
                live_icon(1),
            );
        }
        assert_eq!(cache.entries.len(), LIVE_ICON_CACHE_LIMIT);
        assert!(
            cache.get(&live_key(0, "https://example.com/0")).is_none(),
            "the oldest inserted icon is evicted first",
        );
        assert!(cache.get(&live_key(1, "https://example.com/1")).is_some());
        assert!(cache
            .get(&live_key(
                LIVE_ICON_CACHE_LIMIT as i64,
                &format!("https://example.com/{LIVE_ICON_CACHE_LIMIT}")
            ))
            .is_some());

        cache.begin_revision(4);
        assert!(cache.entries.is_empty(), "a new revision clears the cache");
        assert!(cache.order.is_empty());
    }

    #[test]
    fn row_icon_precedence_prefers_saved_then_current_transient_then_generic() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link(
                "Saved",
                "https://example.com/a?q=1#f",
                Some("icon-0123abcd.png".to_string()),
            )
            .unwrap();

        let target = TabTarget {
            generation: 7,
            tab_id: 11,
            window_id: 2,
            url: "https://example.com/a?q=1#f".to_string(),
        };
        let entry = Entry::new("tab:7:11", "Page", SectionKind::Browser)
            .with_action(EntryAction::ActivateTab(target.clone()));
        let mut cache = LiveFaviconCache::default();
        cache.begin_revision(1);
        cache.insert(LiveFaviconKey::for_target(&target), live_icon(2));

        assert_eq!(
            row_icon_choice(&catalog, &cache, &entry),
            RowIconChoice::Saved("icon-0123abcd.png".to_string()),
            "the exact saved icon wins over a current transient icon",
        );

        let mut changed = entry.clone();
        changed.action = EntryAction::ActivateTab(TabTarget {
            url: "https://example.com/a?q=2#f".to_string(),
            ..target.clone()
        });
        assert_eq!(
            row_icon_choice(&catalog, &cache, &changed),
            RowIconChoice::Generic,
            "a changed query never inherits either icon",
        );

        assert_eq!(
            row_icon_choice(&Catalog::empty(), &cache, &entry),
            RowIconChoice::Live(LiveFaviconKey::for_target(&target)),
            "with no saved icon the current transient icon is used",
        );

        let saved = Entry::new(
            "link:https://example.com/a?q=1#f",
            "Saved",
            SectionKind::Openable,
        )
        .with_action(EntryAction::OpenUrl(
            "https://example.com/a?q=1#f".to_string(),
        ));
        assert_eq!(
            row_icon_choice(&catalog, &cache, &saved),
            RowIconChoice::Saved("icon-0123abcd.png".to_string()),
        );

        cache.begin_revision(2);
        assert_eq!(
            row_icon_choice(&Catalog::empty(), &cache, &entry),
            RowIconChoice::Generic,
            "a cleared cache leaves the generic icon",
        );
    }

    #[test]
    fn a_delayed_favicon_from_a_replaced_snapshot_cannot_change_the_row() {
        fn tab(tab_id: i64) -> crate::browser_protocol::TabView {
            crate::browser_protocol::TabView {
                tab_id,
                window_id: 2,
                title: "Page".to_string(),
                url: "https://example.com/a".to_string(),
            }
        }
        let mut live = LiveTabs::default();
        live.accept_snapshot(1, 9, 0, 1, true, vec![tab(11)])
            .expect("first snapshot");
        let replaced = live.revision();
        live.accept_snapshot(1, 9, 0, 1, true, vec![tab(11)])
            .expect("same identity in a newer snapshot");
        let current = live.revision();
        assert_ne!(
            current, replaced,
            "each complete snapshot has its own revision"
        );

        let target = TabTarget {
            generation: 9,
            tab_id: 11,
            window_id: 2,
            url: "https://example.com/a".to_string(),
        };
        let mut cache = LiveFaviconCache::default();
        cache.begin_revision(current);

        let stale = DecodedLiveFavicon {
            generation: 9,
            revision: replaced,
            tab_id: 11,
            window_id: 2,
            url: "https://example.com/a".to_string(),
            icon: Ok(live_icon(2)),
        };
        assert!(!accept_decoded_favicon(&live, &mut cache, stale));
        assert!(cache.get(&LiveFaviconKey::for_target(&target)).is_none());

        let current_icon = DecodedLiveFavicon {
            generation: 9,
            revision: current,
            tab_id: 11,
            window_id: 2,
            url: "https://example.com/a".to_string(),
            icon: Ok(live_icon(2)),
        };
        assert!(accept_decoded_favicon(&live, &mut cache, current_icon));
        assert!(cache.get(&LiveFaviconKey::for_target(&target)).is_some());
    }

    fn widget_id(value: usize) -> WidgetId {
        WidgetId(value)
    }

    fn current_reveal_target(list: WidgetId, row: WidgetId) -> DeferredRevealTarget {
        DeferredRevealTarget {
            captured_row: row,
            list,
            attached_parent: Some(list),
            selected_row: Some(row),
        }
    }

    fn off_screen_reveal_geometry() -> RevealGeometry {
        RevealGeometry {
            row_top: 420.0,
            row_height: 30.0,
            visible_top: 100.0,
            page_size: 200.0,
        }
    }

    #[test]
    fn a_reveal_for_a_changed_selection_cannot_move_the_scroll_adjustment() {
        let list = widget_id(900);
        let captured_row = widget_id(901);
        let newly_selected_row = widget_id(902);
        let target = DeferredRevealTarget {
            captured_row,
            list,
            attached_parent: Some(list),
            selected_row: Some(newly_selected_row),
        };
        let mut geometry_was_read = false;

        let offset = deferred_reveal_offset(target, || {
            geometry_was_read = true;
            off_screen_reveal_geometry()
        });

        assert_eq!(offset, None, "a stale reveal must not scroll");
        assert!(
            !geometry_was_read,
            "a stale reveal must not read the row allocation"
        );
    }

    #[test]
    fn a_reveal_for_a_repainted_row_cannot_move_the_scroll_adjustment() {
        #[derive(Clone, Copy)]
        struct LogicalRow {
            key: &'static str,
            widget: WidgetId,
        }

        let captured = LogicalRow {
            key: "same result",
            widget: widget_id(910),
        };
        let replacement = LogicalRow {
            key: "same result",
            widget: widget_id(911),
        };
        assert_eq!(captured.key, replacement.key);
        assert_ne!(
            captured.widget, replacement.widget,
            "a repaint gives the same result a new widget object"
        );

        let target = DeferredRevealTarget {
            captured_row: captured.widget,
            list: widget_id(920),
            attached_parent: None,
            selected_row: Some(replacement.widget),
        };
        let mut geometry_was_read = false;

        let offset = deferred_reveal_offset(target, || {
            geometry_was_read = true;
            off_screen_reveal_geometry()
        });

        assert_eq!(offset, None, "the replaced row's reveal must not scroll");
        assert!(
            !geometry_was_read,
            "the replaced row's reveal must not read the old allocation"
        );
    }

    #[test]
    fn a_current_off_screen_row_scrolls_only_enough_to_reveal_it() {
        let offset = deferred_reveal_offset(
            current_reveal_target(widget_id(930), widget_id(931)),
            off_screen_reveal_geometry,
        );

        assert_eq!(offset, Some(250.0));
    }

    #[test]
    fn a_current_row_above_the_viewport_scrolls_to_its_top() {
        let offset = deferred_reveal_offset(
            current_reveal_target(widget_id(940), widget_id(941)),
            || RevealGeometry {
                row_top: 40.0,
                row_height: 30.0,
                visible_top: 100.0,
                page_size: 200.0,
            },
        );

        assert_eq!(offset, Some(40.0));
    }

    #[test]
    fn a_current_visible_row_leaves_the_scroll_adjustment_unchanged() {
        let target = current_reveal_target(widget_id(950), widget_id(951));
        let fully_visible = RevealGeometry {
            row_top: 120.0,
            row_height: 30.0,
            visible_top: 100.0,
            page_size: 200.0,
        };
        let exact_fit = RevealGeometry {
            row_top: 100.0,
            row_height: 200.0,
            visible_top: 100.0,
            page_size: 200.0,
        };

        assert_eq!(deferred_reveal_offset(target, || fully_visible), None);
        assert_eq!(deferred_reveal_offset(target, || exact_fit), None);
    }
}
