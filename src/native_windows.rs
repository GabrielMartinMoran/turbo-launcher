//! EWMH window inventory and exact window activation.
//!
//! Classification, association, and recency stay pure and headlessly
//! testable. The X11 adapter publishes one bounded snapshot per hidden
//! opening; filtering never talks to the X server.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;

use x11rb::connection::Connection;
use x11rb::cookie::Cookie;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, GetPropertyReply, Window,
};
use x11rb::protocol::ErrorKind;
use x11rb::rust_connection::RustConnection;

use crate::results::{normalize, AppIdentity, Entry, WindowTarget};

/// Root property listing every window managed by the window manager.
const CLIENT_LIST: &str = "_NET_CLIENT_LIST";
/// Root property listing managed windows in bottom-to-top stacking order.
const CLIENT_LIST_STACKING: &str = "_NET_CLIENT_LIST_STACKING";
/// Root property naming the currently active window.
const ACTIVE_WINDOW: &str = "_NET_ACTIVE_WINDOW";
/// Per-window EWMH state atom list.
const WM_STATE: &str = "_NET_WM_STATE";
/// Per-window EWMH type atom list.
const WM_WINDOW_TYPE: &str = "_NET_WM_WINDOW_TYPE";
/// Per-window EWMH desktop number.
const WM_DESKTOP: &str = "_NET_WM_DESKTOP";
/// UTF-8 window title.
const NET_WM_NAME: &str = "_NET_WM_NAME";
/// UTF-8 string atom type.
const UTF8_STRING: &str = "UTF8_STRING";
/// Legacy window title.
const WM_NAME: &str = "WM_NAME";
/// Legacy window class pair.
const WM_CLASS: &str = "WM_CLASS";
/// Legacy transient relationship.
const WM_TRANSIENT_FOR: &str = "WM_TRANSIENT_FOR";
/// State atom of a minimized window.
const STATE_HIDDEN: &str = "_NET_WM_STATE_HIDDEN";
/// State atom of a taskbar- or pager-hidden infrastructure window.
const STATE_SKIP_TASKBAR: &str = "_NET_WM_STATE_SKIP_TASKBAR";
/// State atom of a pager-hidden infrastructure window.
const STATE_SKIP_PAGER: &str = "_NET_WM_STATE_SKIP_PAGER";
/// State atom of a modal dialog.
const STATE_MODAL: &str = "_NET_WM_STATE_MODAL";

/// EWMH window types that are not individually switchable app windows.
const NON_NORMAL_WINDOW_TYPES: [&str; 13] = [
    "_NET_WM_WINDOW_TYPE_DESKTOP",
    "_NET_WM_WINDOW_TYPE_DOCK",
    "_NET_WM_WINDOW_TYPE_TOOLBAR",
    "_NET_WM_WINDOW_TYPE_MENU",
    "_NET_WM_WINDOW_TYPE_UTILITY",
    "_NET_WM_WINDOW_TYPE_SPLASH",
    "_NET_WM_WINDOW_TYPE_DIALOG",
    "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
    "_NET_WM_WINDOW_TYPE_POPUP_MENU",
    "_NET_WM_WINDOW_TYPE_TOOLTIP",
    "_NET_WM_WINDOW_TYPE_NOTIFICATION",
    "_NET_WM_WINDOW_TYPE_COMBO",
    "_NET_WM_WINDOW_TYPE_DND",
];

/// Every window type interned once for classification.
const WINDOW_TYPE_NAMES: [&str; 14] = [
    "_NET_WM_WINDOW_TYPE_NORMAL",
    "_NET_WM_WINDOW_TYPE_DESKTOP",
    "_NET_WM_WINDOW_TYPE_DOCK",
    "_NET_WM_WINDOW_TYPE_TOOLBAR",
    "_NET_WM_WINDOW_TYPE_MENU",
    "_NET_WM_WINDOW_TYPE_UTILITY",
    "_NET_WM_WINDOW_TYPE_SPLASH",
    "_NET_WM_WINDOW_TYPE_DIALOG",
    "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
    "_NET_WM_WINDOW_TYPE_POPUP_MENU",
    "_NET_WM_WINDOW_TYPE_TOOLTIP",
    "_NET_WM_WINDOW_TYPE_NOTIFICATION",
    "_NET_WM_WINDOW_TYPE_COMBO",
    "_NET_WM_WINDOW_TYPE_DND",
];

/// Source indication for a direct user switch request (EWMH "pager").
const ACTIVATION_SOURCE: u32 = 2;
/// EWMH value marking a window as present on every desktop.
const ALL_DESKTOPS: u32 = u32::MAX;
/// Upper bound for root window lists, in 32-bit units.
const MAX_WINDOW_LIST_UNITS: u32 = 8192;
/// Upper bound for per-window atom lists, in 32-bit units.
const MAX_ATOM_UNITS: u32 = 256;
/// Upper bound for title text, in 32-bit units.
const MAX_TEXT_UNITS: u32 = 4096;
/// Upper bound for WM_CLASS, in 32-bit units.
const MAX_CLASS_UNITS: u32 = 64;

/// Classification of a window's primary EWMH type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowType {
    Normal,
    NonNormal,
}

/// Applies EWMH's rule that missing and unknown types behave as normal.
pub fn classify_window_type(primary_type: Option<&str>) -> WindowType {
    match primary_type {
        None | Some("_NET_WM_WINDOW_TYPE_NORMAL") => WindowType::Normal,
        Some(name) if NON_NORMAL_WINDOW_TYPES.contains(&name) => WindowType::NonNormal,
        Some(_) => WindowType::Normal,
    }
}

/// EWMH facts used to decide whether a window is individually switchable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowFacts {
    pub own: bool,
    pub window_type: Option<String>,
    pub transient: bool,
    pub skip_taskbar: bool,
    pub skip_pager: bool,
    pub modal: bool,
}

/// Includes normal windows from every workspace and every map state.
pub fn is_switchable(facts: &WindowFacts) -> bool {
    !facts.own
        && classify_window_type(facts.window_type.as_deref()) == WindowType::Normal
        && !facts.transient
        && !facts.skip_taskbar
        && !facts.skip_pager
        && !facts.modal
}

/// One switchable normal window observed during a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowRecord {
    pub xid: u32,
    pub title: String,
    pub instance: String,
    pub class: String,
    pub desktop: Option<u32>,
    pub hidden: bool,
    pub stacking: usize,
}

/// One snapshot's switchable windows. Availability is not a count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInventory {
    windows: Vec<WindowRecord>,
    available: bool,
}

impl WindowInventory {
    pub fn available(windows: Vec<WindowRecord>) -> Self {
        Self {
            windows,
            available: true,
        }
    }

    pub fn is_available(&self) -> bool {
        self.available
    }
}

/// Unique desktop-ID evidence collected from every installed app.
#[derive(Debug, Default)]
pub struct AppAssociations {
    evidence: HashMap<String, HashSet<String>>,
}

impl AppAssociations {
    pub fn new(apps: &[AppIdentity]) -> Self {
        let mut evidence: HashMap<String, HashSet<String>> = HashMap::new();

        for app in apps {
            if app.desktop_id.trim().is_empty() {
                continue;
            }

            let mut keys = vec![app.desktop_id.as_str()];
            if let Some(stem) = app.desktop_id.strip_suffix(".desktop") {
                if !stem.trim().is_empty() {
                    keys.push(stem);
                }
            }
            for key in keys {
                let normalized = normalize(key);
                if !normalized.is_empty() {
                    evidence
                        .entry(normalized)
                        .or_default()
                        .insert(app.desktop_id.clone());
                }
            }

            if let Some(startup) = app.startup_wm_class.as_deref() {
                let normalized = normalize(startup);
                if !normalized.is_empty() {
                    evidence
                        .entry(normalized)
                        .or_default()
                        .insert(app.desktop_id.clone());
                }
            }
        }

        Self { evidence }
    }

    /// Resolves only when both WM_CLASS values name the same single app.
    pub fn resolve(&self, instance: &str, class: &str) -> Option<String> {
        let mut candidates: HashSet<&str> = HashSet::new();
        for value in [instance, class] {
            let normalized = normalize(value);
            if normalized.is_empty() {
                continue;
            }
            if let Some(desktop_ids) = self.evidence.get(&normalized) {
                candidates.extend(desktop_ids.iter().map(String::as_str));
            }
        }

        if candidates.len() == 1 {
            candidates.into_iter().next().map(str::to_string)
        } else {
            None
        }
    }
}

/// Counts windows per app; unmatched or ambiguous windows are not counted.
pub fn open_counts(
    windows: &[WindowRecord],
    associations: &AppAssociations,
) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for window in windows {
        let Some(desktop_id) = associations.resolve(&window.instance, &window.class) else {
            continue;
        };
        *counts.entry(desktop_id).or_insert(0) += 1;
    }
    counts
}

/// In-session observed activity; stacking is the deterministic fallback.
#[derive(Debug, Default)]
pub struct RecencyTracker {
    sequence: u64,
    observed: HashMap<u32, u64>,
    last_active: Option<u32>,
}

impl RecencyTracker {
    /// Records a change of the observed active window; repeats are no-ops.
    pub fn observe(&mut self, active: Option<u32>) {
        let Some(active) = active else {
            return;
        };
        if self.last_active == Some(active) {
            return;
        }
        self.sequence += 1;
        self.observed.insert(active, self.sequence);
        self.last_active = Some(active);
    }

    /// Ranks switchable windows recent-first for deterministic row order.
    pub fn ranks(&self, windows: &[WindowRecord]) -> HashMap<u32, u64> {
        let mut ordered: Vec<&WindowRecord> = windows.iter().collect();
        ordered.sort_by(|left, right| self.compare(left, right));

        let count = ordered.len();
        ordered
            .iter()
            .enumerate()
            .map(|(index, window)| (window.xid, (count - index) as u64))
            .collect()
    }

    fn compare(&self, left: &WindowRecord, right: &WindowRecord) -> Ordering {
        match (self.observed.get(&left.xid), self.observed.get(&right.xid)) {
            (Some(left_seq), Some(right_seq)) => right_seq
                .cmp(left_seq)
                .then_with(|| self.stacking_key(left, right)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => self.stacking_key(left, right),
        }
    }

    fn stacking_key(&self, left: &WindowRecord, right: &WindowRecord) -> Ordering {
        right
            .stacking
            .cmp(&left.stacking)
            .then_with(|| left.hidden.cmp(&right.hidden))
            .then_with(|| left.desktop.cmp(&right.desktop))
            .then_with(|| left.xid.cmp(&right.xid))
    }
}

/// Uses the title unless it is blank; never rewrites a real title.
pub fn display_title(window: &WindowRecord) -> String {
    let title = window.title.trim();
    if !title.is_empty() {
        return window.title.clone();
    }
    let class = window.class.trim();
    if !class.is_empty() {
        return window.class.clone();
    }
    let instance = window.instance.trim();
    if !instance.is_empty() {
        return window.instance.clone();
    }
    format!("Window {:#010x}", window.xid)
}

/// Searchable rows and known open counts for one window snapshot.
#[derive(Debug)]
pub struct WindowModel {
    entries: Vec<Entry>,
    counts: HashMap<String, usize>,
    available: bool,
}

impl WindowModel {
    pub fn unavailable() -> Self {
        Self {
            entries: Vec::new(),
            counts: HashMap::new(),
            available: false,
        }
    }

    /// Builds typed rows; `available` stays distinct from zero windows.
    pub fn from_inventory(
        inventory: &WindowInventory,
        apps: &[AppIdentity],
        tracker: &RecencyTracker,
    ) -> Self {
        if !inventory.is_available() {
            return Self::unavailable();
        }

        let associations = AppAssociations::new(apps);
        let ranks = tracker.ranks(&inventory.windows);
        let mut entries = Vec::with_capacity(inventory.windows.len());
        for window in &inventory.windows {
            let owner = associations.resolve(&window.instance, &window.class);
            let target = WindowTarget {
                xid: window.xid,
                wm_instance: window.instance.clone(),
                wm_class: window.class.clone(),
            };
            entries.push(
                Entry::window(
                    format!("window:{}", window.xid),
                    display_title(window),
                    target,
                    owner,
                )
                .with_recency(ranks.get(&window.xid).copied()),
            );
        }
        entries.sort_by(|left, right| {
            right
                .recency
                .cmp(&left.recency)
                .then_with(|| left.id.cmp(&right.id))
        });

        Self {
            entries,
            counts: open_counts(&inventory.windows, &associations),
            available: true,
        }
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn counts(&self) -> &HashMap<String, usize> {
        &self.counts
    }

    pub fn is_available(&self) -> bool {
        self.available
    }
}

/// Why a revalidated target is not switched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationRefusal {
    NotListed,
    IdentityChanged,
    NotEligible,
}

impl fmt::Display for ActivationRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotListed | Self::IdentityChanged => {
                f.write_str("The window is no longer available")
            }
            Self::NotEligible => f.write_str("The window can no longer be activated"),
        }
    }
}

/// What is actually known after an activation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationOutcome {
    /// The request reached the X server; the WM's result is not observed.
    Requested,
    /// Revalidation refused the target; nothing was sent.
    Refused(ActivationRefusal),
    /// The request could not be issued.
    Failed,
}

/// Revalidates membership, identity, and eligibility as one decision.
pub fn revalidate(
    member: bool,
    identity_matches: bool,
    switchable: bool,
) -> Result<(), ActivationRefusal> {
    if !member {
        return Err(ActivationRefusal::NotListed);
    }
    if !identity_matches {
        return Err(ActivationRefusal::IdentityChanged);
    }
    if !switchable {
        return Err(ActivationRefusal::NotEligible);
    }
    Ok(())
}

/// Uses the event timestamp only when GTK observed a real user event.
pub fn activation_timestamp(event_time: Option<u32>) -> u32 {
    event_time
        .filter(|time| *time != 0)
        .unwrap_or(x11rb::CURRENT_TIME)
}

/// Why a fresh window snapshot or activation could not be produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowError {
    Unavailable,
    MissingClientList,
}

impl fmt::Display for WindowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("Couldn't read open windows"),
            Self::MissingClientList => {
                f.write_str("The window manager does not publish its window list")
            }
        }
    }
}

/// Retained EWMH connection for snapshots and exact activation.
pub struct WindowAdapter {
    connection: RustConnection,
    root: Window,
    atoms: Atoms,
    tracker: RecencyTracker,
}

impl WindowAdapter {
    /// Connects once for the resident palette and interns the used atoms.
    pub fn connect() -> Result<Self, WindowError> {
        let (connection, screen_number) =
            x11rb::connect(None).map_err(|_| WindowError::Unavailable)?;
        let root = connection
            .setup()
            .roots
            .get(screen_number)
            .map(|screen| screen.root)
            .ok_or(WindowError::Unavailable)?;
        let atoms = Atoms::new(&connection)?;

        Ok(Self {
            connection,
            root,
            atoms,
            tracker: RecencyTracker::default(),
        })
    }

    /// Takes one fresh snapshot; the caller keeps it in memory for filtering.
    pub fn snapshot(
        &mut self,
        own: Option<u32>,
        apps: &[AppIdentity],
    ) -> Result<WindowModel, WindowError> {
        let client_list =
            read_client_list(&self.connection, self.root, self.atoms.client_list, true)?
                .unwrap_or_default();
        let stacking = read_client_list(
            &self.connection,
            self.root,
            self.atoms.client_list_stacking,
            false,
        )?
        .unwrap_or_default();
        let active = read_active(&self.connection, self.root, self.atoms.active_window)?;
        self.tracker.observe(active);

        let stacking_index: HashMap<u32, usize> = stacking
            .iter()
            .copied()
            .enumerate()
            .map(|(index, xid)| (xid, index))
            .collect();
        let candidates: Vec<u32> = client_list
            .iter()
            .copied()
            .filter(|xid| Some(*xid) != own)
            .collect();
        let observed = read_window_batch(&self.connection, &self.atoms, &candidates)?;

        let mut windows = Vec::new();
        for (xid, observed) in candidates.iter().zip(observed) {
            let Some(observed) = observed else {
                continue;
            };
            if !is_switchable(&observed.facts) {
                continue;
            }
            windows.push(WindowRecord {
                xid: *xid,
                title: observed.title,
                instance: observed.instance,
                class: observed.class,
                desktop: observed.desktop,
                hidden: observed.hidden,
                stacking: stacking_index.get(xid).copied().unwrap_or(0),
            });
        }

        Ok(WindowModel::from_inventory(
            &WindowInventory::available(windows),
            apps,
            &self.tracker,
        ))
    }

    /// Revalidates the exact target and asks the WM to activate that window.
    ///
    /// A successful request is not proof of activation; the outcome never
    /// claims WM delivery.
    pub fn activate(&mut self, target: &WindowTarget, timestamp: Option<u32>) -> ActivationOutcome {
        let client_list =
            match read_client_list(&self.connection, self.root, self.atoms.client_list, true) {
                Ok(Some(list)) => list,
                Ok(None) => Vec::new(),
                Err(_) => return ActivationOutcome::Failed,
            };
        let member = client_list.contains(&target.xid);
        let observed = match read_window_batch(
            &self.connection,
            &self.atoms,
            std::slice::from_ref(&target.xid),
        ) {
            Ok(mut batch) => batch.pop().flatten(),
            Err(_) => return ActivationOutcome::Failed,
        };
        let Some(observed) = observed else {
            return ActivationOutcome::Refused(ActivationRefusal::NotListed);
        };
        let identity_matches =
            observed.instance == target.wm_instance && observed.class == target.wm_class;
        if let Err(refusal) = revalidate(member, identity_matches, is_switchable(&observed.facts)) {
            return ActivationOutcome::Refused(refusal);
        }

        let timestamp = activation_timestamp(timestamp);
        let message = ClientMessageEvent::new(
            32,
            target.xid,
            self.atoms.active_window,
            [ACTIVATION_SOURCE, timestamp, 0, 0, 0],
        );
        let request = self.connection.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            message,
        );
        let Ok(cookie) = request else {
            return ActivationOutcome::Failed;
        };
        if cookie.check().is_err() || self.connection.flush().is_err() {
            return ActivationOutcome::Failed;
        }

        ActivationOutcome::Requested
    }
}

/// Atom IDs interned once per retained connection.
struct Atoms {
    client_list: Atom,
    client_list_stacking: Atom,
    active_window: Atom,
    wm_state: Atom,
    wm_window_type: Atom,
    wm_desktop: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
    wm_name: Atom,
    wm_class: Atom,
    wm_transient_for: Atom,
    hidden: Atom,
    skip_taskbar: Atom,
    skip_pager: Atom,
    modal: Atom,
    window_types: Vec<(Atom, &'static str)>,
}

impl Atoms {
    fn new(connection: &RustConnection) -> Result<Self, WindowError> {
        let mut names = vec![
            CLIENT_LIST,
            CLIENT_LIST_STACKING,
            ACTIVE_WINDOW,
            WM_STATE,
            WM_WINDOW_TYPE,
            WM_DESKTOP,
            NET_WM_NAME,
            UTF8_STRING,
            WM_NAME,
            WM_CLASS,
            WM_TRANSIENT_FOR,
            STATE_HIDDEN,
            STATE_SKIP_TASKBAR,
            STATE_SKIP_PAGER,
            STATE_MODAL,
        ];
        names.extend(WINDOW_TYPE_NAMES);

        let mut interned = HashMap::new();
        for name in names {
            let atom = connection
                .intern_atom(false, name.as_bytes())
                .map_err(|_| WindowError::Unavailable)?
                .reply()
                .map_err(|_| WindowError::Unavailable)?
                .atom;
            interned.insert(name, atom);
        }

        let mut take = |name: &'static str| interned.remove(name).ok_or(WindowError::Unavailable);
        let window_types = WINDOW_TYPE_NAMES
            .iter()
            .map(|name| take(name).map(|atom| (atom, *name)))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            client_list: take(CLIENT_LIST)?,
            client_list_stacking: take(CLIENT_LIST_STACKING)?,
            active_window: take(ACTIVE_WINDOW)?,
            wm_state: take(WM_STATE)?,
            wm_window_type: take(WM_WINDOW_TYPE)?,
            wm_desktop: take(WM_DESKTOP)?,
            net_wm_name: take(NET_WM_NAME)?,
            utf8_string: take(UTF8_STRING)?,
            wm_name: take(WM_NAME)?,
            wm_class: take(WM_CLASS)?,
            wm_transient_for: take(WM_TRANSIENT_FOR)?,
            hidden: take(STATE_HIDDEN)?,
            skip_taskbar: take(STATE_SKIP_TASKBAR)?,
            skip_pager: take(STATE_SKIP_PAGER)?,
            modal: take(STATE_MODAL)?,
            window_types,
        })
    }

    fn window_type_name(&self, atom: Atom) -> Option<&'static str> {
        self.window_types
            .iter()
            .find(|(candidate, _)| *candidate == atom)
            .map(|(_, name)| *name)
    }
}

/// Raw per-window evidence gathered in one pipelined batch.
struct ObservedWindow {
    facts: WindowFacts,
    title: String,
    instance: String,
    class: String,
    desktop: Option<u32>,
    hidden: bool,
}

/// Issues every property request first, then resolves the replies.
fn read_window_batch(
    connection: &RustConnection,
    atoms: &Atoms,
    xids: &[u32],
) -> Result<Vec<Option<ObservedWindow>>, WindowError> {
    struct Pending<'a> {
        window_type: Cookie<'a, RustConnection, GetPropertyReply>,
        states: Cookie<'a, RustConnection, GetPropertyReply>,
        transient: Cookie<'a, RustConnection, GetPropertyReply>,
        net_name: Cookie<'a, RustConnection, GetPropertyReply>,
        wm_name: Cookie<'a, RustConnection, GetPropertyReply>,
        class: Cookie<'a, RustConnection, GetPropertyReply>,
        desktop: Cookie<'a, RustConnection, GetPropertyReply>,
    }

    let mut pending = Vec::with_capacity(xids.len());
    for &xid in xids {
        pending.push(Pending {
            window_type: request_property(
                connection,
                xid,
                atoms.wm_window_type,
                AtomEnum::ATOM,
                MAX_ATOM_UNITS,
            )?,
            states: request_property(
                connection,
                xid,
                atoms.wm_state,
                AtomEnum::ATOM,
                MAX_ATOM_UNITS,
            )?,
            transient: request_property(
                connection,
                xid,
                atoms.wm_transient_for,
                AtomEnum::WINDOW,
                1,
            )?,
            net_name: request_property(
                connection,
                xid,
                atoms.net_wm_name,
                atoms.utf8_string,
                MAX_TEXT_UNITS,
            )?,
            wm_name: request_property(
                connection,
                xid,
                atoms.wm_name,
                AtomEnum::ANY,
                MAX_TEXT_UNITS,
            )?,
            class: request_property(
                connection,
                xid,
                atoms.wm_class,
                AtomEnum::STRING,
                MAX_CLASS_UNITS,
            )?,
            desktop: request_property(connection, xid, atoms.wm_desktop, AtomEnum::CARDINAL, 1)?,
        });
    }

    let mut observed = Vec::with_capacity(pending.len());
    for pending in pending {
        let replies = (
            resolve_property(pending.window_type)?,
            resolve_property(pending.states)?,
            resolve_property(pending.transient)?,
            resolve_property(pending.net_name)?,
            resolve_property(pending.wm_name)?,
            resolve_property(pending.class)?,
            resolve_property(pending.desktop)?,
        );
        let (
            Some(window_type),
            Some(states),
            Some(transient),
            Some(net_name),
            Some(wm_name),
            Some(class),
            Some(desktop),
        ) = replies
        else {
            // The window disappeared between the client list and its properties.
            observed.push(None);
            continue;
        };

        let type_atoms = atom_values(&window_type);
        let state_atoms = atom_values(&states);
        let transient_value = first_cardinal(&transient).is_some_and(|value| value != 0);
        let facts = WindowFacts {
            own: false,
            window_type: type_atoms
                .first()
                .copied()
                .and_then(|atom| atoms.window_type_name(atom))
                .map(str::to_string),
            transient: transient_value,
            skip_taskbar: state_atoms.contains(&atoms.skip_taskbar),
            skip_pager: state_atoms.contains(&atoms.skip_pager),
            modal: state_atoms.contains(&atoms.modal),
        };
        let (instance, class) = class_values(&class);

        observed.push(Some(ObservedWindow {
            facts,
            title: text_value(&net_name)
                .or_else(|| text_value(&wm_name))
                .unwrap_or_default(),
            instance,
            class,
            desktop: first_cardinal(&desktop).filter(|desktop| *desktop != ALL_DESKTOPS),
            hidden: state_atoms.contains(&atoms.hidden),
        }));
    }

    Ok(observed)
}

/// Reads `_NET_CLIENT_LIST` or the optional stacking list.
fn read_client_list(
    connection: &RustConnection,
    root: Window,
    atom: Atom,
    required: bool,
) -> Result<Option<Vec<u32>>, WindowError> {
    let reply = connection
        .get_property(
            false,
            root,
            atom,
            AtomEnum::WINDOW,
            0,
            MAX_WINDOW_LIST_UNITS,
        )
        .map_err(|_| WindowError::Unavailable)?
        .reply();

    let reply = match reply {
        Ok(reply) => reply,
        Err(_) if required => return Err(WindowError::MissingClientList),
        Err(_) => return Ok(None),
    };
    if reply.type_ == u32::from(AtomEnum::NONE) {
        return if required {
            Err(WindowError::MissingClientList)
        } else {
            Ok(None)
        };
    }
    if reply.format != 32 || reply.bytes_after != 0 {
        return if required {
            Err(WindowError::MissingClientList)
        } else {
            Ok(None)
        };
    }

    Ok(Some(
        reply
            .value32()
            .map(|values| values.collect())
            .unwrap_or_default(),
    ))
}

/// Reads the observed active window, treating absence as unknown.
fn read_active(
    connection: &RustConnection,
    root: Window,
    atom: Atom,
) -> Result<Option<u32>, WindowError> {
    let Some(reply) = resolve_property(request_property(
        connection,
        root,
        atom,
        AtomEnum::WINDOW,
        1,
    )?)?
    else {
        return Ok(None);
    };
    if reply.type_ == u32::from(AtomEnum::NONE) {
        return Ok(None);
    }

    Ok(reply
        .value32()
        .and_then(|mut values| values.next())
        .filter(|value| *value != 0))
}

/// Issues one non-deleting property request.
fn request_property(
    connection: &RustConnection,
    window: Window,
    property: Atom,
    type_: impl Into<Atom>,
    units: u32,
) -> Result<Cookie<'_, RustConnection, GetPropertyReply>, WindowError> {
    connection
        .get_property(false, window, property, type_, 0, units)
        .map_err(|_| WindowError::Unavailable)
}

/// Resolves one property reply; a vanished window is skipped, not zeroed.
fn resolve_property(
    cookie: Cookie<'_, RustConnection, GetPropertyReply>,
) -> Result<Option<GetPropertyReply>, WindowError> {
    match cookie.reply() {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(error)) if error.error_kind == ErrorKind::Window => Ok(None),
        Err(_) => Err(WindowError::Unavailable),
    }
}

/// Parses a 32-bit atom or cardinal list, rejecting other formats.
fn cardinals(reply: &GetPropertyReply) -> Vec<u32> {
    if reply.type_ == u32::from(AtomEnum::NONE) || reply.format != 32 {
        return Vec::new();
    }
    reply
        .value32()
        .map(|values| values.collect())
        .unwrap_or_default()
}

fn atom_values(reply: &GetPropertyReply) -> Vec<Atom> {
    cardinals(reply)
}

fn first_cardinal(reply: &GetPropertyReply) -> Option<u32> {
    cardinals(reply).first().copied()
}

/// Parses a UTF-8 or legacy text property, stopping at the first NUL.
fn text_value(reply: &GetPropertyReply) -> Option<String> {
    if reply.type_ == u32::from(AtomEnum::NONE) || reply.format != 8 {
        return None;
    }
    let end = reply
        .value
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(reply.value.len());
    if end == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&reply.value[..end]).into_owned())
}

/// Parses the two NUL-separated WM_CLASS strings.
fn class_values(reply: &GetPropertyReply) -> (String, String) {
    if reply.type_ == u32::from(AtomEnum::NONE) || reply.format != 8 {
        return (String::new(), String::new());
    }
    let mut parts = reply
        .value
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty());
    let instance = parts
        .next()
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .unwrap_or_default();
    let class = parts
        .next()
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .unwrap_or_default();
    (instance, class)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;
    use crate::results::{AppIdentity, EntryAction, SectionKind, WindowTarget};

    fn app_identity(desktop_id: &str, startup_wm_class: Option<&str>) -> AppIdentity {
        AppIdentity {
            desktop_id: desktop_id.to_string(),
            startup_wm_class: startup_wm_class.map(str::to_string),
        }
    }

    fn window(xid: u32, title: &str, instance: &str, class: &str) -> WindowRecord {
        WindowRecord {
            xid,
            title: title.to_string(),
            instance: instance.to_string(),
            class: class.to_string(),
            desktop: Some(0),
            hidden: false,
            stacking: xid as usize,
        }
    }

    fn facts(window_type: Option<&str>) -> WindowFacts {
        WindowFacts {
            own: false,
            window_type: window_type.map(str::to_string),
            transient: false,
            skip_taskbar: false,
            skip_pager: false,
            modal: false,
        }
    }

    #[test]
    fn keeps_normal_windows_from_every_workspace_including_minimized() {
        let mut minimized = window(3, "Minimizada", "editor", "Editor");
        minimized.hidden = true;
        let mut other_workspace = window(4, "Otro escritorio", "editor", "Editor");
        other_workspace.desktop = Some(1);
        let mut sticky = window(5, "Todos los escritorios", "editor", "Editor");
        sticky.desktop = None;

        let inventory = WindowInventory::available(vec![
            window(2, "Actual", "editor", "Editor"),
            minimized,
            other_workspace,
            sticky,
        ]);
        assert!(inventory.is_available());

        let model = WindowModel::from_inventory(
            &inventory,
            &[app_identity("editor.desktop", Some("Editor"))],
            &RecencyTracker::default(),
        );
        let ids: Vec<&str> = model
            .entries()
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(
            ids.iter().copied().collect::<HashSet<_>>(),
            ["window:2", "window:3", "window:4", "window:5"]
                .into_iter()
                .collect(),
        );
        assert!(model
            .entries()
            .iter()
            .all(|entry| entry.section == SectionKind::OpenWindows));
        assert_eq!(model.counts().get("editor.desktop"), Some(&4));
    }

    #[test]
    fn excludes_the_launcher_and_non_normal_windows() {
        let mut own = facts(Some("_NET_WM_WINDOW_TYPE_NORMAL"));
        own.own = true;
        assert!(!is_switchable(&own));

        let mut transient = facts(Some("_NET_WM_WINDOW_TYPE_NORMAL"));
        transient.transient = true;
        assert!(!is_switchable(&transient));

        let mut modal = facts(Some("_NET_WM_WINDOW_TYPE_NORMAL"));
        modal.modal = true;
        assert!(!is_switchable(&modal));

        for state in ["skip_taskbar", "skip_pager"] {
            let mut affected = facts(Some("_NET_WM_WINDOW_TYPE_NORMAL"));
            match state {
                "skip_taskbar" => affected.skip_taskbar = true,
                _ => affected.skip_pager = true,
            }
            assert!(!is_switchable(&affected), "state: {state}");
        }

        for window_type in NON_NORMAL_WINDOW_TYPES {
            assert_eq!(
                classify_window_type(Some(window_type)),
                WindowType::NonNormal,
                "type: {window_type}",
            );
            assert!(
                !is_switchable(&facts(Some(window_type))),
                "type: {window_type}"
            );
        }
    }

    #[test]
    fn treats_normal_missing_and_unknown_types_as_switchable() {
        for window_type in [
            None,
            Some("_NET_WM_WINDOW_TYPE_NORMAL"),
            Some("_NET_WM_WINDOW_TYPE_APPLICATION_SPECIFIC"),
        ] {
            assert_eq!(
                classify_window_type(window_type),
                WindowType::Normal,
                "type: {window_type:?}",
            );
            assert!(is_switchable(&facts(window_type)), "type: {window_type:?}");
        }
    }

    #[test]
    fn associates_only_one_unambiguous_startup_wm_class() {
        let apps = vec![
            app_identity("firefox.desktop", Some("Firefox")),
            app_identity("code.desktop", Some("Code")),
        ];
        let associations = AppAssociations::new(&apps);

        assert_eq!(
            associations.resolve("firefox", "Firefox"),
            Some("firefox.desktop".to_string()),
        );
        assert_eq!(
            associations.resolve("code", "Code"),
            Some("code.desktop".to_string()),
        );
        assert_eq!(associations.resolve("unknown", "Unknown"), None);
    }

    #[test]
    fn associates_an_unambiguous_desktop_identity() {
        let apps = vec![
            app_identity("org.gnome.Nautilus.desktop", None),
            app_identity("org.gnome.Terminal.desktop", None),
        ];
        let associations = AppAssociations::new(&apps);

        assert_eq!(
            associations.resolve("org.gnome.Nautilus", "Org.gnome.Nautilus"),
            Some("org.gnome.Nautilus.desktop".to_string()),
        );
        assert_eq!(
            associations.resolve("org.gnome.Terminal", "org.gnome.Terminal"),
            Some("org.gnome.Terminal.desktop".to_string()),
        );
    }

    #[test]
    fn refuses_ambiguous_or_conflicting_metadata() {
        let shared = vec![
            app_identity("one.desktop", Some("Editor")),
            app_identity("two.desktop", Some("Editor")),
        ];
        assert_eq!(
            AppAssociations::new(&shared).resolve("editor", "Editor"),
            None,
        );

        let conflicting = vec![
            app_identity("alpha.desktop", Some("alpha")),
            app_identity("bravo.desktop", Some("bravo")),
        ];
        assert_eq!(
            AppAssociations::new(&conflicting).resolve("alpha", "bravo"),
            None,
        );

        assert_eq!(AppAssociations::new(&[]).resolve("", ""), None);
        assert_eq!(
            AppAssociations::new(&[app_identity("empty.desktop", None)]).resolve("", ""),
            None,
        );
    }

    #[test]
    fn counts_only_confidently_associated_windows() {
        let apps = vec![app_identity("editor.desktop", Some("Editor"))];
        let associations = AppAssociations::new(&apps);
        let mut minimized = window(2, "Otra", "editor", "Editor");
        minimized.hidden = true;
        let windows = vec![
            window(1, "Documento", "editor", "Editor"),
            minimized,
            window(3, "Sin identificar", "unknown", "Unknown"),
        ];

        let counts = open_counts(&windows, &associations);
        assert_eq!(counts.get("editor.desktop"), Some(&2));
        assert_eq!(counts.len(), 1);
    }

    #[test]
    fn keeps_unavailable_inventory_distinct_from_zero_windows() {
        let unavailable = WindowModel::unavailable();
        assert!(!unavailable.is_available());
        assert!(unavailable.entries().is_empty());
        assert!(unavailable.counts().is_empty());

        let empty = WindowModel::from_inventory(
            &WindowInventory::available(Vec::new()),
            &[],
            &RecencyTracker::default(),
        );
        assert!(empty.is_available());
        assert!(empty.entries().is_empty());
        assert!(empty.counts().is_empty());
    }

    #[test]
    fn keeps_unmatched_normal_windows_selectable_by_exact_xid() {
        let inventory =
            WindowInventory::available(vec![window(7, "Sin app", "mystery", "Mystery")]);
        let model = WindowModel::from_inventory(&inventory, &[], &RecencyTracker::default());
        let entry = &model.entries()[0];

        assert_eq!(entry.id, "window:7");
        assert_eq!(entry.label, "Sin app");
        assert_eq!(entry.section, SectionKind::OpenWindows);
        assert_eq!(entry.owner, None);
        assert_eq!(model.counts().len(), 0);
        match &entry.action {
            EntryAction::ActivateWindow(target) => {
                assert_eq!(
                    target,
                    &WindowTarget {
                        xid: 7,
                        wm_instance: "mystery".to_string(),
                        wm_class: "Mystery".to_string(),
                    },
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn ranks_observed_activity_before_stacking_fallback() {
        let windows = vec![
            WindowRecord {
                stacking: 0,
                ..window(1, "Uno", "app", "App")
            },
            WindowRecord {
                stacking: 1,
                ..window(2, "Dos", "app", "App")
            },
            WindowRecord {
                stacking: 2,
                ..window(3, "Tres", "app", "App")
            },
        ];
        let mut tracker = RecencyTracker::default();

        let stacked = tracker.ranks(&windows);
        assert!(stacked[&3] > stacked[&2]);
        assert!(stacked[&2] > stacked[&1]);

        tracker.observe(Some(1));
        let observed = tracker.ranks(&windows);
        assert!(observed[&1] > observed[&3]);

        tracker.observe(Some(1));
        assert_eq!(tracker.ranks(&windows), observed);

        tracker.observe(Some(2));
        let latest = tracker.ranks(&windows);
        assert!(latest[&2] > latest[&1]);
        assert!(latest[&1] > latest[&3]);

        tracker.observe(None);
        assert_eq!(tracker.ranks(&windows), latest);
    }

    #[test]
    fn revalidates_membership_identity_and_eligibility_before_activation() {
        assert_eq!(
            revalidate(false, true, true),
            Err(ActivationRefusal::NotListed)
        );
        assert_eq!(
            revalidate(true, false, true),
            Err(ActivationRefusal::IdentityChanged),
        );
        assert_eq!(
            revalidate(true, true, false),
            Err(ActivationRefusal::NotEligible),
        );
        assert_eq!(revalidate(true, true, true), Ok(()));
    }

    #[test]
    fn uses_a_real_user_event_timestamp_when_available() {
        assert_eq!(activation_timestamp(None), x11rb::CURRENT_TIME);
        assert_eq!(activation_timestamp(Some(0)), x11rb::CURRENT_TIME);
        assert_eq!(activation_timestamp(Some(12_345)), 12_345);
    }

    #[test]
    fn falls_back_to_a_display_title_without_rewriting_real_titles() {
        let mut untitled = window(7, "  ", "editor", "Editor");
        assert_eq!(display_title(&untitled), "Editor");

        untitled.class.clear();
        untitled.instance.clear();
        assert_eq!(display_title(&untitled), "Window 0x00000007");

        let titled = window(8, " Hola ", "editor", "Editor");
        assert_eq!(display_title(&titled), " Hola ");
    }

    #[test]
    fn window_rows_keep_their_exact_target_and_known_count() {
        let apps = vec![app_identity("editor.desktop", Some("Editor"))];
        let inventory =
            WindowInventory::available(vec![window(42, "Documento", "editor", "Editor")]);
        let model = WindowModel::from_inventory(&inventory, &apps, &RecencyTracker::default());
        let entry = &model.entries()[0];

        assert_eq!(entry.owner.as_deref(), Some("editor.desktop"));
        assert_eq!(entry.open_count, None);
        assert!(entry.recency.is_some());
        match &entry.action {
            EntryAction::ActivateWindow(target) => assert_eq!(target.xid, 42),
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            model.counts(),
            &HashMap::from([("editor.desktop".to_string(), 1)])
        );
    }
}
