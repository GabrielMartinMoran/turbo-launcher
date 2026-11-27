//! Pure search, ranking, and keyboard selection for the launcher palette.
//!
//! Matching is accent-, case-, and spacing-insensitive. Sections keep a fixed
//! order and only nonempty sections reach the view. GTK widgets and GIO
//! activation stay in their adapters so these rules can be tested headlessly.

use std::cmp::Ordering;
use std::collections::HashSet;

use unicode_normalization::UnicodeNormalization;
use url::Url;

/// Single status row shown when no section has a match.
pub const NO_RESULTS: &str = "No results";

/// Fixed section order of the unified result list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SectionKind {
    OpenWindows,
    Browser,
    Openable,
}

impl SectionKind {
    pub const ORDER: [Self; 3] = [Self::OpenWindows, Self::Browser, Self::Openable];

    /// User-visible section title.
    pub fn title(self) -> &'static str {
        match self {
            Self::OpenWindows => "Open windows",
            Self::Browser => "Browser",
            Self::Openable => "Open apps",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::OpenWindows => 0,
            Self::Browser => 1,
            Self::Openable => 2,
        }
    }
}

/// Evidence used to associate a normal window with an installed app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIdentity {
    /// Stable desktop-file ID.
    pub desktop_id: String,
    /// Optional `StartupWMClass` declared by the desktop entry.
    pub startup_wm_class: Option<String>,
}

/// Exact native window captured in a switchable row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowTarget {
    /// X11 window ID.
    pub xid: u32,
    /// WM_CLASS instance used for revalidation.
    pub wm_instance: String,
    /// WM_CLASS class used for revalidation.
    pub wm_class: String,
}

/// Exact live Brave tab captured in a switchable browser row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabTarget {
    /// Connection generation that owns this tab snapshot.
    pub generation: u64,
    /// Browser tab identity within the session.
    pub tab_id: i64,
    /// Browser window identity containing the tab.
    pub window_id: i64,
    /// Exact page address used for current-target revalidation.
    pub url: String,
}

/// Explicit `Ctrl+Enter` intent resolved from one row.
///
/// A live tab keeps its exact target for the metadata path; a saved link only
/// carries the validated URL for the command path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewTabIntent<'a> {
    LiveTab(&'a TabTarget),
    SavedUrl(&'a str),
}

/// What activating a row does.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EntryAction {
    /// Use the existing app launch flow for the entry's desktop ID.
    #[default]
    LaunchApp,
    /// Ask the window manager to switch to the captured exact window.
    ActivateWindow(WindowTarget),
    /// Open an already validated stored URL through the system browser.
    OpenUrl(String),
    /// Ask the live Brave connection to switch to or reopen this exact tab.
    ActivateTab(TabTarget),
}

/// One searchable row before ranking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Stable identity used for selection and action resolution.
    pub id: String,
    /// Text shown to the user; never rewritten for display.
    pub label: String,
    pub section: SectionKind,
    /// Known in-session activity. `None` sorts after known activity.
    pub recency: Option<u64>,
    /// Typed action resolved at activation time.
    pub action: EntryAction,
    /// Known positive open-window count. `None` means unknown, never zero.
    pub open_count: Option<usize>,
    /// Desktop ID of the app that owns a window row.
    pub owner: Option<String>,
    /// Launcher-owned secondary text shown beside a row.
    pub detail: Option<String>,
    /// Additional normalized search aliases such as a saved-link domain.
    pub keywords: Vec<String>,
    /// Stored pin marker; never changes section priority.
    pub pinned: bool,
    /// Accepted launcher-use total; only **To open** tie-breaking reads it.
    pub launch_count: u64,
}

impl Entry {
    pub fn new(id: impl Into<String>, label: impl Into<String>, section: SectionKind) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            section,
            recency: None,
            action: EntryAction::LaunchApp,
            open_count: None,
            owner: None,
            detail: None,
            keywords: Vec::new(),
            pinned: false,
            launch_count: 0,
        }
    }

    /// A switchable native window row with its exact revalidation target.
    pub fn window(
        id: impl Into<String>,
        label: impl Into<String>,
        target: WindowTarget,
        owner: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            section: SectionKind::OpenWindows,
            recency: None,
            action: EntryAction::ActivateWindow(target),
            open_count: None,
            owner,
            detail: None,
            keywords: Vec::new(),
            pinned: false,
            launch_count: 0,
        }
    }

    pub fn with_recency(mut self, recency: Option<u64>) -> Self {
        self.recency = recency;
        self
    }

    pub fn with_open_count(mut self, open_count: Option<usize>) -> Self {
        self.open_count = open_count;
        self
    }

    pub fn with_action(mut self, action: EntryAction) -> Self {
        self.action = action;
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_keywords(mut self, keywords: Vec<String>) -> Self {
        self.keywords = keywords;
        self
    }

    pub fn with_launch_count(mut self, launch_count: u64) -> Self {
        self.launch_count = launch_count;
        self
    }

    #[cfg(test)]
    pub fn with_pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }

    /// The explicit `Ctrl+Enter` intent of a live tab or saved link.
    pub fn new_tab_intent(&self) -> Option<NewTabIntent<'_>> {
        match &self.action {
            EntryAction::ActivateTab(target) => Some(NewTabIntent::LiveTab(target)),
            EntryAction::OpenUrl(url) => Some(NewTabIntent::SavedUrl(url)),
            EntryAction::LaunchApp | EntryAction::ActivateWindow(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MatchQuality {
    Substring,
    Prefix,
    Exact,
}

struct ScoredEntry {
    entry: Entry,
    quality: Option<MatchQuality>,
}

/// A nonempty section with all its ranked matches.
#[derive(Debug, Clone)]
pub struct SectionResults {
    kind: SectionKind,
    rows: Vec<Entry>,
}

impl SectionResults {
    pub fn kind(&self) -> SectionKind {
        self.kind
    }

    /// All ranked matches.
    pub fn rows(&self) -> &[Entry] {
        &self.rows
    }
}

/// Ranked, nonempty sections in fixed order.
#[derive(Debug, Default)]
pub struct SearchResults {
    sections: Vec<SectionResults>,
}

impl SearchResults {
    /// Ranks `entries` for `query` within the fixed section order.
    ///
    /// An empty query keeps every entry and falls back to deterministic order.
    /// In **To open**, equal match qualities prefer the higher launcher-use
    /// total; every other section keeps its original ordering.
    pub fn search(entries: &[Entry], query: &str) -> Self {
        Self::search_with(entries, query, true)
    }

    /// Ranks with the original comparator and ignores launcher-use totals.
    pub fn search_in_current_order(entries: &[Entry], query: &str) -> Self {
        Self::search_with(entries, query, false)
    }

    fn search_with(entries: &[Entry], query: &str, prefer_launch_totals: bool) -> Self {
        let normalized_query = normalize(query);
        let mut buckets: [Vec<ScoredEntry>; 3] = std::array::from_fn(|_| Vec::new());

        for entry in entries {
            let quality = entry_match_quality(entry, &normalized_query);
            if normalized_query.is_empty() || quality.is_some() {
                buckets[entry.section.index()].push(ScoredEntry {
                    entry: entry.clone(),
                    quality,
                });
            }
        }

        let mut sections = Vec::new();
        for kind in SectionKind::ORDER {
            let mut rows = std::mem::take(&mut buckets[kind.index()]);
            let use_totals = prefer_launch_totals && kind == SectionKind::Openable;
            rows.sort_by(|left, right| compare_scored(left, right, use_totals));
            if !rows.is_empty() {
                sections.push(SectionResults {
                    kind,
                    rows: rows.into_iter().map(|scored| scored.entry).collect(),
                });
            }
        }

        Self { sections }
    }

    pub fn sections(&self) -> &[SectionResults] {
        &self.sections
    }

    /// Items the view may render, including one header per nonempty section.
    pub fn visible_items(&self) -> Vec<VisibleItem> {
        if self.sections.is_empty() {
            return vec![VisibleItem::NoResults];
        }

        let mut items = Vec::new();
        for section in self.sections() {
            items.push(VisibleItem::Header(section.kind()));
            for entry in section.rows() {
                items.push(VisibleItem::Entry {
                    section: section.kind(),
                    entry: Box::new(entry.clone()),
                });
            }
        }
        items
    }
}

/// One rendered list item. Only `Entry` is actionable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibleItem {
    Header(SectionKind),
    Entry {
        section: SectionKind,
        entry: Box<Entry>,
    },
    NoResults,
}

impl VisibleItem {
    /// Keyboard identity of an actionable item; `None` for inert rows.
    pub fn selection_key(&self) -> Option<SelectionKey> {
        match self {
            Self::Entry { entry, .. } => Some(SelectionKey::Entry(entry.id.clone())),
            Self::Header(_) | Self::NoResults => None,
        }
    }
}

/// Identity of the row the keyboard is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionKey {
    Entry(String),
}

/// Keyboard selection over actionable items only.
#[derive(Debug, Default)]
pub struct Navigator {
    selected: Option<SelectionKey>,
}

impl Navigator {
    pub fn selected(&self) -> Option<&SelectionKey> {
        self.selected.as_ref()
    }

    pub fn select(&mut self, key: SelectionKey) {
        self.selected = Some(key);
    }

    /// Clears the selection so the next reconcile chooses from the top.
    pub fn reset(&mut self) {
        self.selected = None;
    }

    /// Keeps the selected identity when it still exists, else selects the
    /// first actionable item. Returns the actionable index.
    pub fn reconcile(&mut self, items: &[VisibleItem]) -> Option<usize> {
        let keys = actionable_keys(items);
        if keys.is_empty() {
            self.selected = None;
            return None;
        }

        if let Some(selected) = self.selected.as_ref() {
            if let Some(index) = keys.iter().position(|key| key == selected) {
                return Some(index);
            }
        }

        self.selected = Some(keys[0].clone());
        Some(0)
    }

    /// Keeps the selected identity only while it still exists.
    ///
    /// Unlike [`Self::reconcile`], this never selects another row, so a stale
    /// chooser entry is not replaced implicitly.
    pub fn reconcile_existing(&mut self, items: &[VisibleItem]) -> Option<usize> {
        let keys = actionable_keys(items);
        let selected = self.selected.as_ref()?;
        let index = keys.iter().position(|key| key == selected);
        if index.is_none() {
            self.selected = None;
        }
        index
    }

    /// Moves by `delta` actionable rows, clamped at both ends. Returns the new
    /// actionable index.
    pub fn move_by(&mut self, items: &[VisibleItem], delta: isize) -> Option<usize> {
        let keys = actionable_keys(items);
        if keys.is_empty() {
            self.selected = None;
            return None;
        }

        let current = self
            .selected
            .as_ref()
            .and_then(|selected| keys.iter().position(|key| key == selected));
        let next = match current {
            Some(index) => (index as isize + delta).clamp(0, keys.len() as isize - 1) as usize,
            None if delta < 0 => keys.len() - 1,
            None => 0,
        };

        self.selected = Some(keys[next].clone());
        Some(next)
    }
}

fn actionable_keys(items: &[VisibleItem]) -> Vec<SelectionKey> {
    items
        .iter()
        .filter_map(VisibleItem::selection_key)
        .collect()
}

/// Combines native window rows and unopened app rows for one query.
///
/// An app row is omitted when any of its windows matches the query, so the
/// same match is never represented twice. Unknown ownership never suppresses
/// an app.
pub fn compose_entries(windows: &[Entry], apps: &[Entry], query: &str) -> Vec<Entry> {
    let normalized = normalize(query);
    let represented: HashSet<&str> = windows
        .iter()
        .filter(|window| {
            normalized.is_empty() || entry_match_quality(window, &normalized).is_some()
        })
        .filter_map(|window| window.owner.as_deref())
        .collect();

    let mut entries = windows.to_vec();
    entries.extend(
        apps.iter()
            .filter(|app| !represented.contains(app.id.as_str()))
            .cloned(),
    );
    entries
}

/// One live tab ready to become a unified browser row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabEntryInput {
    pub generation: u64,
    pub tab_id: i64,
    pub window_id: i64,
    pub title: String,
    pub url: String,
    pub domain: String,
    pub saved_name: Option<String>,
    /// Hidden aliases inherited only from the exact-URL saved link.
    pub saved_aliases: Vec<String>,
}

/// Builds browser rows for one live snapshot, applying exact-URL overrides.
pub fn tab_entries(inputs: &[TabEntryInput]) -> Vec<Entry> {
    inputs
        .iter()
        .map(|input| {
            let title = input.title.trim();
            let saved = input
                .saved_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let label = saved
                .map(str::to_string)
                .or_else(|| (!title.is_empty()).then(|| title.to_string()))
                .unwrap_or_else(|| {
                    if input.domain.trim().is_empty() {
                        input.url.clone()
                    } else {
                        input.domain.clone()
                    }
                });
            let mut keywords = vec![input.domain.clone()];
            if !title.is_empty() && title != label {
                keywords.push(title.to_string());
            }
            if let Some(saved) = saved {
                if saved != label {
                    keywords.push(saved.to_string());
                }
            }
            keywords.extend(input.saved_aliases.iter().cloned());
            keywords.sort();
            keywords.dedup();

            Entry::new(
                format!("tab:{}:{}", input.generation, input.tab_id),
                label,
                SectionKind::Browser,
            )
            .with_action(EntryAction::ActivateTab(TabTarget {
                generation: input.generation,
                tab_id: input.tab_id,
                window_id: input.window_id,
                url: input.url.clone(),
            }))
            .with_detail(input.domain.clone())
            .with_keywords(keywords)
        })
        .collect()
}

/// Connection state of the command-only saved-URL relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedUrlConnection {
    /// No compatible worker is connected; ordinary opening is safe.
    Disconnected,
    /// A different protocol version was seen; fail closed.
    Incompatible,
    /// A compatible worker is connected and polling.
    Connected,
}

/// What Enter on one saved link should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedUrlEnter {
    /// Open through the system browser because no worker is connected.
    OpenNormally,
    /// A known incompatible worker must not be used or bypassed.
    Incompatible,
    /// Connected, but no complete opted-in inventory is available; never open.
    InventoryUnavailable,
    /// A ready inventory has no match; use the explicit command-only opening.
    OpenSavedUrl,
    /// Exactly one tab matches; switch to this exact target.
    Switch(TabTarget),
    /// More than one tab matches; the user must choose.
    Choose,
}

/// True when `tab_url` is in the saved URL's origin and same or descendant path.
///
/// Paths are case-sensitive and compared at segment boundaries. A trailing
/// slash is a directory boundary, and the root path is an ancestor of every
/// path. A supplied query or fragment must match exactly; an omitted one does
/// not constrain matching.
pub fn saved_url_matches(saved_url: &str, tab_url: &str) -> bool {
    let saved = match Url::parse(saved_url.trim()) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => url,
        _ => return false,
    };
    let tab = match Url::parse(tab_url.trim()) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => url,
        _ => return false,
    };
    if saved.origin() != tab.origin() {
        return false;
    }
    if saved.query().is_some() && saved.query() != tab.query() {
        return false;
    }
    if saved.fragment().is_some() && saved.fragment() != tab.fragment() {
        return false;
    }
    path_is_same_or_ancestor(saved.path(), tab.path())
}

fn path_is_same_or_ancestor(saved: &str, tab: &str) -> bool {
    let saved = saved.trim_end_matches('/');
    let tab = tab.trim_end_matches('/');
    let saved = if saved.is_empty() { "/" } else { saved };
    let tab = if tab.is_empty() { "/" } else { tab };
    if saved == "/" {
        return true;
    }
    tab == saved
        || tab
            .strip_prefix(saved)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Exact live targets in `inputs` whose URL is inside the saved URL's scope.
pub fn saved_url_targets(saved_url: &str, inputs: &[TabEntryInput]) -> Vec<TabTarget> {
    inputs
        .iter()
        .filter(|input| saved_url_matches(saved_url, &input.url))
        .map(|input| TabTarget {
            generation: input.generation,
            tab_id: input.tab_id,
            window_id: input.window_id,
            url: input.url.clone(),
        })
        .collect()
}

/// Chooser rows for the matching live tabs, in snapshot order.
///
/// Titles stay the primary label; the detail adds the window and path needed
/// to distinguish otherwise identical rows. Actions keep the exact target.
pub fn saved_url_choices(saved_url: &str, inputs: &[TabEntryInput]) -> Vec<Entry> {
    inputs
        .iter()
        .filter(|input| saved_url_matches(saved_url, &input.url))
        .map(|input| {
            let title = input.title.trim();
            let label = if !title.is_empty() {
                title.to_string()
            } else if !input.domain.trim().is_empty() {
                input.domain.trim().to_string()
            } else {
                input.url.clone()
            };
            let path = chosen_path(&input.url);
            Entry::new(
                format!("tab:{}:{}", input.generation, input.tab_id),
                label,
                SectionKind::Browser,
            )
            .with_action(EntryAction::ActivateTab(TabTarget {
                generation: input.generation,
                tab_id: input.tab_id,
                window_id: input.window_id,
                url: input.url.clone(),
            }))
            .with_detail(format!("Window {} ({path})", input.window_id))
        })
        .collect()
}

fn chosen_path(url: &str) -> String {
    Url::parse(url)
        .ok()
        .map(|parsed| parsed.path().to_string())
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| "/".to_string())
}

/// Chooser rows without a section header, preserving their given order.
pub fn chooser_items(entries: Vec<Entry>) -> Vec<VisibleItem> {
    if entries.is_empty() {
        return vec![VisibleItem::NoResults];
    }
    entries
        .into_iter()
        .map(|entry| VisibleItem::Entry {
            section: entry.section,
            entry: Box::new(entry),
        })
        .collect()
}

/// Plans Enter on a saved link from the current bridge and inventory state.
pub fn plan_saved_url_enter(
    saved_url: &str,
    connection: SavedUrlConnection,
    inventory_ready: bool,
    inputs: &[TabEntryInput],
) -> SavedUrlEnter {
    match connection {
        SavedUrlConnection::Disconnected => SavedUrlEnter::OpenNormally,
        SavedUrlConnection::Incompatible => SavedUrlEnter::Incompatible,
        SavedUrlConnection::Connected if !inventory_ready => SavedUrlEnter::InventoryUnavailable,
        SavedUrlConnection::Connected => {
            let mut targets = saved_url_targets(saved_url, inputs);
            match targets.len() {
                0 => SavedUrlEnter::OpenSavedUrl,
                1 => SavedUrlEnter::Switch(targets.remove(0)),
                _ => SavedUrlEnter::Choose,
            }
        }
    }
}

/// A confident Brave window identity from the owner or WM_CLASS fields.
pub fn is_brave_window(entry: &Entry) -> bool {
    if entry.section != SectionKind::OpenWindows {
        return false;
    }
    let target = match &entry.action {
        EntryAction::ActivateWindow(target) => Some(target),
        _ => None,
    };
    [
        entry.owner.as_deref(),
        target.map(|t| t.wm_instance.as_str()),
        target.map(|t| t.wm_class.as_str()),
    ]
    .into_iter()
    .flatten()
    .any(|field| normalize(field).contains("brave"))
}

/// Moves matching tabs into the browser section, replacing Brave window rows.
///
/// With no matching tab, confidently identified Brave windows stay available as
/// fallback browser rows. Other native windows and unopened rows are untouched.
pub fn group_browser_rows(entries: Vec<Entry>, tabs: &[Entry], query: &str) -> Vec<Entry> {
    let normalized = normalize(query);
    let tabs_match = !tabs.is_empty()
        && (normalized.is_empty()
            || tabs
                .iter()
                .any(|tab| entry_match_quality(tab, &normalized).is_some()));

    let mut grouped = Vec::with_capacity(entries.len() + tabs.len());
    for mut entry in entries {
        if is_brave_window(&entry) {
            if tabs_match {
                continue;
            }
            entry.section = SectionKind::Browser;
        }
        grouped.push(entry);
    }
    if tabs_match {
        grouped.extend(tabs.iter().cloned());
    }
    grouped
}

/// Scope recognized at the start of the search input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryScope {
    All,
    Windows,
    Tabs,
    Add,
    Manage,
    Settings,
}

/// Parsed search input: one optional scope command plus the remaining query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    pub scope: QueryScope,
    pub text: String,
}

/// Recognizes `/windows`, `/add`, `/manage`, and `/settings` prefixes and
/// keeps the rest.
///
/// Anything else stays a regular query.
pub fn parse_query(input: &str) -> SearchQuery {
    let trimmed = input.trim_start();
    let Some(rest) = trimmed.strip_prefix('/') else {
        return SearchQuery {
            scope: QueryScope::All,
            text: input.to_string(),
        };
    };

    let mut parts = rest.splitn(2, char::is_whitespace);
    let command = normalize(parts.next().unwrap_or(""));
    let scope = match command.as_str() {
        "windows" => QueryScope::Windows,
        "tabs" => QueryScope::Tabs,
        "add" => QueryScope::Add,
        "manage" => QueryScope::Manage,
        "settings" => QueryScope::Settings,
        _ => {
            return SearchQuery {
                scope: QueryScope::All,
                text: input.to_string(),
            };
        }
    };

    SearchQuery {
        scope,
        text: parts.next().unwrap_or("").trim().to_string(),
    }
}

/// Label of a known positive open-window count.
pub fn window_count_label(count: usize) -> String {
    if count == 1 {
        "1 window".to_string()
    } else {
        format!("{count} windows")
    }
}

/// Normalizes text for matching only: lower case, no accent marks, single
/// spaces, no leading or trailing spaces.
pub fn normalize(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut needs_space = false;

    for character in text.to_lowercase().nfd() {
        if unicode_normalization::char::is_combining_mark(character) {
            continue;
        }
        if character.is_alphanumeric() {
            if needs_space && !normalized.is_empty() {
                normalized.push(' ');
            }
            needs_space = false;
            normalized.push(character);
        } else {
            needs_space = true;
        }
    }

    normalized
}

fn entry_match_quality(entry: &Entry, query: &str) -> Option<MatchQuality> {
    let mut best = match_quality(&normalize(&entry.label), query);
    for keyword in &entry.keywords {
        let quality = match_quality(&normalize(keyword), query);
        if quality > best {
            best = quality;
        }
    }
    best
}

fn match_quality(label: &str, query: &str) -> Option<MatchQuality> {
    if query.is_empty() {
        return None;
    }
    if label == query {
        Some(MatchQuality::Exact)
    } else if label.starts_with(query) {
        Some(MatchQuality::Prefix)
    } else if label.contains(query) {
        Some(MatchQuality::Substring)
    } else {
        None
    }
}

fn compare_scored(left: &ScoredEntry, right: &ScoredEntry, use_launch_totals: bool) -> Ordering {
    let total_order = if use_launch_totals {
        right.entry.launch_count.cmp(&left.entry.launch_count)
    } else {
        Ordering::Equal
    };
    right
        .quality
        .cmp(&left.quality)
        .then(total_order)
        .then_with(|| right.entry.recency.cmp(&left.entry.recency))
        .then_with(|| left.entry.id.cmp(&right.entry.id))
}

#[cfg(test)]
mod tests {
    use super::{
        chooser_items, compose_entries, group_browser_rows, normalize, parse_query,
        plan_saved_url_enter, saved_url_choices, saved_url_matches, tab_entries,
        window_count_label, Entry, EntryAction, Navigator, NewTabIntent, QueryScope,
        SavedUrlConnection, SavedUrlEnter, SearchQuery, SearchResults, SectionKind, SelectionKey,
        TabEntryInput, TabTarget, VisibleItem, WindowTarget, NO_RESULTS,
    };

    fn entry(id: &str, label: &str, section: SectionKind) -> Entry {
        Entry::new(id, label, section)
    }

    fn app(id: &str, label: &str) -> Entry {
        entry(id, label, SectionKind::Openable)
    }

    fn recent(entry: Entry, recency: u64) -> Entry {
        Entry {
            recency: Some(recency),
            ..entry
        }
    }

    fn ids(results: &SearchResults) -> Vec<Vec<String>> {
        results
            .sections()
            .iter()
            .map(|section| {
                section
                    .rows()
                    .iter()
                    .map(|entry| entry.id.clone())
                    .collect()
            })
            .collect()
    }

    fn labels(items: &[VisibleItem]) -> Vec<&str> {
        items
            .iter()
            .map(|item| match item {
                VisibleItem::Header(kind) => kind.title(),
                VisibleItem::Entry { entry, .. } => entry.label.as_str(),
                VisibleItem::NoResults => NO_RESULTS,
            })
            .collect()
    }

    #[test]
    fn normalizes_case_accents_and_whitespace() {
        assert_eq!(normalize("  Café   au Lait "), "cafe au lait");
        assert_eq!(normalize("ÁRBOL"), "arbol");
        assert_eq!(normalize("İstanbul"), "istanbul");
        assert_eq!(normalize("Tab—Título"), "tab titulo");
    }

    #[test]
    fn matches_are_accent_case_and_space_insensitive() {
        let rows = vec![
            app("cafe", "Café"),
            app("calc", "Calculadora"),
            app("other", "Otra aplicación"),
        ];

        let results = SearchResults::search(&rows, "  CAFÉ ");
        assert_eq!(ids(&results), vec![vec!["cafe"]]);
    }

    #[test]
    fn ranks_exact_then_prefix_then_substring_matches() {
        let rows = vec![
            app("sub", "My Terminal"),
            app("prefix", "Terminal"),
            app("exact", "term"),
        ];

        let results = SearchResults::search(&rows, "term");
        assert_eq!(ids(&results), vec![vec!["exact", "prefix", "sub"]]);
    }

    #[test]
    fn equal_scores_prefer_known_recency_then_identifier() {
        let rows = vec![
            app("d", "App Delta"),
            app("b", "App Beta"),
            recent(app("a", "App Alfa"), 10),
            recent(app("c", "App Cebra"), 5),
        ];

        let ordered = ids(&SearchResults::search(&rows, "app"));
        assert_eq!(ordered, vec![vec!["a", "c", "b", "d"]]);

        let mut reversed = rows;
        reversed.reverse();
        assert_eq!(ids(&SearchResults::search(&reversed, "app")), ordered);
    }

    #[test]
    fn keeps_fixed_section_order_before_match_strength() {
        let rows = vec![
            app("exact", "Terminal"),
            entry("weak", "Historial de terminal", SectionKind::Browser),
        ];

        let results = SearchResults::search(&rows, "terminal");
        let kinds: Vec<SectionKind> = results
            .sections()
            .iter()
            .map(|section| section.kind())
            .collect();
        assert_eq!(kinds, vec![SectionKind::Browser, SectionKind::Openable]);
        assert_eq!(results.sections()[0].rows()[0].id, "weak");
    }

    #[test]
    fn omits_an_empty_intermediate_section_without_gaps() {
        let rows = vec![
            entry("window", "Documento", SectionKind::OpenWindows),
            app("application", "Documento app"),
        ];

        let results = SearchResults::search(&rows, "documento");
        assert_eq!(
            labels(&results.visible_items()),
            vec!["Open windows", "Documento", "Open apps", "Documento app",]
        );
    }

    #[test]
    fn uses_english_launcher_labels() {
        assert_eq!(SectionKind::OpenWindows.title(), "Open windows");
        assert_eq!(SectionKind::Browser.title(), "Browser");
        assert_eq!(SectionKind::Openable.title(), "Open apps");
        assert_eq!(NO_RESULTS, "No results");
    }

    #[test]
    fn shows_one_status_only_when_no_section_matches() {
        let rows = vec![app("a", "Alfa"), app("b", "Beta")];
        let results = SearchResults::search(&rows, "zeta");

        assert!(results.sections().is_empty());
        assert_eq!(results.visible_items(), vec![VisibleItem::NoResults]);
        assert_eq!(labels(&results.visible_items()), vec![NO_RESULTS]);
        assert_eq!(
            SearchResults::search(&[], "").visible_items(),
            vec![VisibleItem::NoResults]
        );
    }

    #[test]
    fn shows_every_matching_row_without_an_expansion_row() {
        let rows: Vec<Entry> = (0..7)
            .map(|index| app(&format!("app-{index}"), &format!("App {index}")))
            .collect();
        let results = SearchResults::search(&rows, "app");
        let items = results.visible_items();

        assert_eq!(items.len(), 1 + 7);
        assert_eq!(
            labels(&items),
            vec![
                "Open apps",
                "App 0",
                "App 1",
                "App 2",
                "App 3",
                "App 4",
                "App 5",
                "App 6",
            ]
        );
    }

    #[test]
    fn navigation_visits_only_actionable_items() {
        let rows: Vec<Entry> = (0..5)
            .map(|index| app(&format!("app-{index}"), &format!("App {index}")))
            .collect();
        let results = SearchResults::search(&rows, "app");
        let items = results.visible_items();
        let mut navigator = Navigator::default();

        assert_eq!(navigator.reconcile(&items), Some(0));
        assert_eq!(
            navigator.selected().cloned(),
            Some(SelectionKey::Entry("app-0".to_string()))
        );
        assert_eq!(navigator.move_by(&items, 1), Some(1));
        assert_eq!(navigator.move_by(&items, 10), Some(4));
        assert_eq!(
            navigator.selected().cloned(),
            Some(SelectionKey::Entry("app-4".to_string()))
        );
        assert_eq!(navigator.move_by(&items, 1), Some(4));
        assert_eq!(navigator.move_by(&items, -10), Some(0));
    }

    #[test]
    fn fresh_opening_resets_selection_while_refresh_preserves_it() {
        let rows = vec![
            entry("window:1", "Window", SectionKind::OpenWindows),
            app("app-0", "App 0"),
            app("app-1", "App 1"),
        ];
        let results = SearchResults::search(&rows, "");
        let items = results.visible_items();
        let mut navigator = Navigator::default();
        navigator.reconcile(&items);
        navigator.select(SelectionKey::Entry("app-1".to_string()));

        assert_eq!(navigator.reconcile(&items), Some(2));
        assert_eq!(
            navigator.selected().cloned(),
            Some(SelectionKey::Entry("app-1".to_string()))
        );

        navigator.reset();
        assert_eq!(navigator.reconcile(&items), Some(0));
        assert_eq!(
            navigator.selected().cloned(),
            Some(SelectionKey::Entry("window:1".to_string()))
        );

        navigator.reset();
        let empty = SearchResults::search(&rows, "missing").visible_items();
        assert_eq!(navigator.reconcile(&empty), None);
        assert_eq!(navigator.selected(), None);
    }

    #[test]
    fn selection_survives_refresh_and_falls_back_when_gone() {
        let rows = vec![app("app-0", "App 0"), app("app-1", "App 1")];
        let results = SearchResults::search(&rows, "app");
        let items = results.visible_items();
        let mut navigator = Navigator::default();

        navigator.reconcile(&items);
        navigator.select(SelectionKey::Entry("app-1".to_string()));
        assert_eq!(navigator.reconcile(&items), Some(1));

        let reduced_rows = vec![app("app-0", "App 0")];
        let reduced = SearchResults::search(&reduced_rows, "app");
        assert_eq!(navigator.reconcile(&reduced.visible_items()), Some(0));
        assert_eq!(
            navigator.selected().cloned(),
            Some(SelectionKey::Entry("app-0".to_string()))
        );
    }

    #[test]
    fn empty_query_is_deterministic_without_activity() {
        let rows = vec![app("z", "Zeta"), app("a", "Alfa"), app("m", "Mu")];
        let ordered = ids(&SearchResults::search(&rows, ""));

        let mut reversed = rows;
        reversed.reverse();
        assert_eq!(ids(&SearchResults::search(&reversed, "")), ordered);
        assert_eq!(ordered, vec![vec!["a", "m", "z"]]);
    }

    #[test]
    fn exposes_every_ranked_match_beyond_two_hundred_rows() {
        let mut rows = Vec::new();
        for index in 0..90 {
            rows.push(entry(
                &format!("window-{index:03}"),
                &format!("Row window {index:03}"),
                SectionKind::OpenWindows,
            ));
        }
        for index in 0..60 {
            rows.push(entry(
                &format!("browser-{index:03}"),
                &format!("Row browser {index:03}"),
                SectionKind::Browser,
            ));
        }
        for index in 0..70 {
            rows.push(app(
                &format!("app-{index:03}"),
                &format!("Row app {index:03}"),
            ));
        }

        let results = SearchResults::search(&rows, "row");
        let section_lengths: Vec<usize> = results
            .sections()
            .iter()
            .map(|section| section.rows().len())
            .collect();
        assert_eq!(section_lengths, vec![90, 60, 70]);

        let items = results.visible_items();
        assert_eq!(items.len(), 3 + 220);
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item, VisibleItem::Header(_)))
                .count(),
            3
        );

        let mut navigator = Navigator::default();
        assert_eq!(navigator.reconcile(&items), Some(0));
        assert_eq!(navigator.move_by(&items, 219), Some(219));
        let last = items.last().and_then(VisibleItem::selection_key);
        assert_eq!(navigator.selected().cloned(), last);
    }

    fn window_entry(id: &str, label: &str, owner: Option<&str>, xid: u32) -> Entry {
        Entry::window(
            id,
            label,
            WindowTarget {
                xid,
                wm_instance: "instance".to_string(),
                wm_class: "Class".to_string(),
            },
            owner.map(str::to_string),
        )
    }

    #[test]
    fn omits_an_app_row_when_one_of_its_windows_matches() {
        let windows = vec![window_entry(
            "window:1",
            "Firefox — Inicio",
            Some("firefox.desktop"),
            1,
        )];
        let apps = vec![
            app("firefox.desktop", "Firefox"),
            app("terminal.desktop", "Terminal"),
        ];

        let composed = compose_entries(&windows, &apps, "firefox");
        assert!(composed.iter().any(|entry| entry.id == "window:1"));
        assert!(!composed.iter().any(|entry| entry.id == "firefox.desktop"));
        assert!(composed.iter().any(|entry| entry.id == "terminal.desktop"));

        let results = SearchResults::search(&composed, "firefox");
        assert_eq!(ids(&results), vec![vec!["window:1"]]);
    }

    #[test]
    fn keeps_an_app_row_when_no_window_of_it_matches() {
        let windows = vec![window_entry(
            "window:1",
            "Documento",
            Some("app.desktop"),
            1,
        )];
        let apps = vec![app("app.desktop", "App")];

        let composed = compose_entries(&windows, &apps, "app");
        assert!(composed.iter().any(|entry| entry.id == "app.desktop"));

        let results = SearchResults::search(&composed, "app");
        assert_eq!(ids(&results), vec![vec!["app.desktop"]]);
    }

    #[test]
    fn an_empty_query_omits_apps_represented_by_their_windows() {
        let windows = vec![window_entry(
            "window:1",
            "Documento",
            Some("app.desktop"),
            1,
        )];
        let apps = vec![app("app.desktop", "App"), app("other.desktop", "Otra")];

        let composed = compose_entries(&windows, &apps, "");
        assert!(!composed.iter().any(|entry| entry.id == "app.desktop"));
        assert!(composed.iter().any(|entry| entry.id == "other.desktop"));
    }

    #[test]
    fn unowned_windows_do_not_suppress_app_rows() {
        let windows = vec![window_entry("window:1", "App", None, 1)];
        let apps = vec![app("app.desktop", "App")];

        let composed = compose_entries(&windows, &apps, "app");
        assert!(composed.iter().any(|entry| entry.id == "app.desktop"));
    }

    #[test]
    fn parses_the_windows_scope_without_rewriting_the_search_text() {
        assert_eq!(
            parse_query("/windows"),
            SearchQuery {
                scope: QueryScope::Windows,
                text: String::new(),
            },
        );
        assert_eq!(
            parse_query("  /WINDOWS  Café  au Lait "),
            SearchQuery {
                scope: QueryScope::Windows,
                text: "Café  au Lait".to_string(),
            },
        );
        for input in ["/ventanas", "windows", "/windowsx", "/ windows"] {
            assert_eq!(parse_query(input).scope, QueryScope::All, "input: {input}");
        }
    }

    #[test]
    fn windows_scope_offers_only_native_rows_to_navigation() {
        let parsed = parse_query("/windows");
        let entries = [
            window_entry("window:1", "Editor", None, 1),
            window_entry("window:2", "Navegador", None, 2),
            app("app.desktop", "Aplicación"),
        ];
        let scoped: Vec<Entry> = entries
            .iter()
            .filter(|entry| entry.section == SectionKind::OpenWindows)
            .cloned()
            .collect();
        let results = SearchResults::search(&scoped, &parsed.text);

        assert_eq!(
            ids(&results),
            vec![vec!["window:1".to_string(), "window:2".to_string()]]
        );
        let items = results.visible_items();
        let mut navigator = Navigator::default();
        navigator.reconcile(&items);
        assert!(matches!(
            navigator.selected(),
            Some(SelectionKey::Entry(id)) if id.starts_with("window:")
        ));
        assert!(!results
            .sections()
            .iter()
            .any(|section| section.kind() == SectionKind::Openable));
    }

    #[test]
    fn formats_known_window_counts() {
        assert_eq!(window_count_label(1), "1 window");
        assert_eq!(window_count_label(2), "2 windows");
        assert_eq!(window_count_label(12), "12 windows");
    }

    #[test]
    fn saved_link_rows_match_name_and_domain_without_rewriting_the_label() {
        let link = Entry::new(
            "link:https://example.com/Path",
            "Café del Puerto",
            SectionKind::Openable,
        )
        .with_action(EntryAction::OpenUrl(
            "https://example.com/Path?q=1#f".to_string(),
        ))
        .with_detail("example.com")
        .with_keywords(vec!["example.com".to_string()]);

        let by_name = SearchResults::search(std::slice::from_ref(&link), "  CAFÉ ");
        assert_eq!(ids(&by_name), vec![vec!["link:https://example.com/Path"]]);
        assert_eq!(by_name.sections()[0].rows()[0].label, "Café del Puerto");

        let by_domain = SearchResults::search(std::slice::from_ref(&link), "EXAMPLE.COM");
        assert_eq!(ids(&by_domain), vec![vec!["link:https://example.com/Path"]]);
        assert_eq!(by_domain.sections()[0].rows()[0].label, "Café del Puerto",);
    }

    #[test]
    fn hidden_aliases_match_rows_without_replacing_their_displayed_titles() {
        let link = Entry::new(
            "link:https://example.com/Path",
            "Café del Puerto",
            SectionKind::Openable,
        )
        .with_action(EntryAction::OpenUrl("https://example.com/Path".to_string()))
        .with_detail("example.com")
        .with_keywords(vec![
            "example.com".to_string(),
            "puerto".to_string(),
            "cafe".to_string(),
        ]);

        for query in ["PUERTO", "café"] {
            let results = SearchResults::search(std::slice::from_ref(&link), query);
            assert_eq!(ids(&results), vec![vec!["link:https://example.com/Path"]]);
            let row = &results.sections()[0].rows()[0];
            assert_eq!(row.label, "Café del Puerto", "query: {query}");
            assert_eq!(row.detail.as_deref(), Some("example.com"));
            assert!(!row.label.contains("puerto"), "aliases stay hidden");
        }
    }

    #[test]
    fn an_owned_window_matching_an_app_alias_suppresses_the_redundant_app_row() {
        let mut window = window_entry("window:1", "Editor — Document", Some("editor.desktop"), 1);
        window.keywords.push("navegador".to_string());
        let apps = vec![
            app("editor.desktop", "Editor"),
            app("terminal.desktop", "Terminal"),
        ];

        let composed = compose_entries(&[window], &apps, "navegador");
        assert!(composed.iter().any(|entry| entry.id == "window:1"));
        assert!(!composed.iter().any(|entry| entry.id == "editor.desktop"));
        assert!(composed.iter().any(|entry| entry.id == "terminal.desktop"));

        let results = SearchResults::search(&composed, "navegador");
        assert_eq!(ids(&results), vec![vec!["window:1"]]);
        assert_eq!(results.sections()[0].rows()[0].label, "Editor — Document");
    }

    #[test]
    fn an_unowned_window_with_an_alias_keyword_never_suppresses_an_app_row() {
        let mut window = window_entry("window:1", "Editor", None, 1);
        window.keywords.push("navegador".to_string());
        let apps = vec![app("editor.desktop", "Editor")];

        let composed = compose_entries(&[window], &apps, "navegador");
        assert!(composed.iter().any(|entry| entry.id == "editor.desktop"));
    }

    #[test]
    fn a_domain_exact_match_ranks_before_a_name_substring_match() {
        let rows = vec![
            Entry::new("substring", "My example com page", SectionKind::Openable),
            Entry::new("domain", "Other", SectionKind::Openable)
                .with_keywords(vec!["example.com".to_string()]),
        ];

        let results = SearchResults::search(&rows, "example.com");
        assert_eq!(ids(&results), vec![vec!["domain", "substring"]]);
    }

    #[test]
    fn most_opened_breaks_to_open_ties_after_match_quality_and_never_reorders_open_sections() {
        let rows = vec![
            Entry::new("window-a", "Win Alfa", SectionKind::OpenWindows).with_launch_count(0),
            Entry::new("window-z", "Win Zeta", SectionKind::OpenWindows).with_launch_count(50),
            Entry::new("browser-a", "Win Alfa", SectionKind::Browser).with_launch_count(0),
            Entry::new("browser-z", "Win Zeta", SectionKind::Browser).with_launch_count(50),
            app("exact-low", "Terminal").with_launch_count(1),
            app("prefix-high", "Terminal app").with_launch_count(50),
            app("sub-high", "My terminal").with_launch_count(100),
        ];

        let results = SearchResults::search(&rows, "win");
        assert_eq!(
            ids(&results),
            vec![
                vec!["window-a".to_string(), "window-z".to_string()],
                vec!["browser-a".to_string(), "browser-z".to_string()],
            ],
            "launch totals never reorder open sections",
        );

        let results = SearchResults::search(&rows, "terminal");
        assert_eq!(
            ids(&results),
            vec![vec![
                "exact-low".to_string(),
                "prefix-high".to_string(),
                "sub-high".to_string(),
            ]],
            "match quality stays ahead of launch totals",
        );
    }

    #[test]
    fn empty_query_uses_launch_totals_in_to_open_and_current_order_keeps_the_original_comparator() {
        let rows = vec![
            app("a", "Alfa").with_launch_count(5),
            app("b", "Beta").with_launch_count(5),
            app("c", "Cebra").with_launch_count(9),
        ];

        assert_eq!(
            ids(&SearchResults::search(&rows, "")),
            vec![vec!["c".to_string(), "a".to_string(), "b".to_string()]],
            "highest total first; equal totals keep the current comparator",
        );
        assert_eq!(
            ids(&SearchResults::search_in_current_order(&rows, "")),
            vec![vec!["a".to_string(), "b".to_string(), "c".to_string()]],
            "Current order ignores launch totals",
        );
        assert_eq!(
            ids(&SearchResults::search_in_current_order(&rows, "a")),
            vec![vec!["a".to_string(), "b".to_string(), "c".to_string()]],
        );
    }

    #[test]
    fn pin_markers_do_not_change_section_priority_or_row_order() {
        let rows = vec![
            Entry::new("window:1", "Document", SectionKind::OpenWindows),
            Entry::new("app.desktop", "App", SectionKind::Openable).with_pinned(true),
        ];

        let results = SearchResults::search(&rows, "");
        let kinds: Vec<SectionKind> = results
            .sections()
            .iter()
            .map(|section| section.kind())
            .collect();
        assert_eq!(kinds, vec![SectionKind::OpenWindows, SectionKind::Openable]);
        assert_eq!(ids(&results), vec![vec!["window:1"], vec!["app.desktop"]],);
        assert!(results.sections()[1].rows()[0].pinned);
    }

    #[test]
    fn parses_add_and_manage_commands_case_insensitively() {
        assert_eq!(
            parse_query("/add"),
            SearchQuery {
                scope: QueryScope::Add,
                text: String::new(),
            },
        );
        assert_eq!(
            parse_query("  /ADD  https://Example.com/a?q=1#f "),
            SearchQuery {
                scope: QueryScope::Add,
                text: "https://Example.com/a?q=1#f".to_string(),
            },
        );
        assert_eq!(
            parse_query("/Manage Café"),
            SearchQuery {
                scope: QueryScope::Manage,
                text: "Café".to_string(),
            },
        );
        for input in ["/addx", "/manager", "/ agregar"] {
            assert_eq!(parse_query(input).scope, QueryScope::All, "input: {input}");
        }
    }

    #[test]
    fn parses_the_english_tabs_scope() {
        assert_eq!(
            parse_query("/tabs"),
            SearchQuery {
                scope: QueryScope::Tabs,
                text: String::new(),
            },
        );
        assert_eq!(
            parse_query("  /TABS  Docs "),
            SearchQuery {
                scope: QueryScope::Tabs,
                text: "Docs".to_string(),
            },
        );
        for input in ["/tab", "/tabsx", "/pestañas", "/ tabs"] {
            assert_eq!(parse_query(input).scope, QueryScope::All, "input: {input}");
        }
    }

    #[test]
    fn parses_the_settings_scope_case_insensitively() {
        assert_eq!(
            parse_query("/settings"),
            SearchQuery {
                scope: QueryScope::Settings,
                text: String::new(),
            },
        );
        assert_eq!(
            parse_query("  /SETTINGS Launcher "),
            SearchQuery {
                scope: QueryScope::Settings,
                text: "Launcher".to_string(),
            },
        );
        for input in ["/setting", "/settingsx", "/configuración"] {
            assert_eq!(parse_query(input).scope, QueryScope::All, "input: {input}");
        }
    }

    fn tab_input(
        tab_id: i64,
        window_id: i64,
        title: &str,
        url: &str,
        saved_name: Option<&str>,
    ) -> TabEntryInput {
        TabEntryInput {
            generation: 7,
            tab_id,
            window_id,
            title: title.to_string(),
            url: url.to_string(),
            domain: "example.com".to_string(),
            saved_name: saved_name.map(str::to_string),
            saved_aliases: Vec::new(),
        }
    }

    #[test]
    fn two_hundred_live_tabs_are_all_searchable_and_selectable() {
        let inputs: Vec<TabEntryInput> = (0..200)
            .map(|index| TabEntryInput {
                generation: 7,
                tab_id: index + 1,
                window_id: 2,
                title: format!("Document {index:03}"),
                url: format!("https://example.com/document/{index:03}"),
                domain: "example.com".to_string(),
                saved_name: None,
                saved_aliases: Vec::new(),
            })
            .collect();
        let tabs = tab_entries(&inputs);
        assert_eq!(tabs.len(), 200);

        let results = SearchResults::search(&tabs, "document 199");
        assert_eq!(ids(&results), vec![vec!["tab:7:200"]]);
        let items = results.visible_items();
        let mut navigator = Navigator::default();
        assert_eq!(navigator.reconcile(&items), Some(0));
        assert_eq!(
            navigator.selected().cloned(),
            Some(SelectionKey::Entry("tab:7:200".to_string()))
        );

        let all = SearchResults::search(&tabs, "");
        let all_items = all.visible_items();
        let mut navigator = Navigator::default();
        assert_eq!(navigator.reconcile(&all_items), Some(0));
        assert_eq!(navigator.move_by(&all_items, 199), Some(199));
        let last = all_items.last().and_then(VisibleItem::selection_key);
        assert_eq!(navigator.selected().cloned(), last);
    }

    #[test]
    fn a_live_tab_inherits_an_exact_url_saved_name_and_keeps_its_title_searchable() {
        let exact = tab_entries(&[tab_input(
            11,
            2,
            "Example page",
            "https://example.com/Path?q=1#f",
            Some("Café del Puerto"),
        )]);
        assert_eq!(exact[0].label, "Café del Puerto");
        assert_eq!(exact[0].section, SectionKind::Browser);
        assert_eq!(exact[0].detail.as_deref(), Some("example.com"));
        assert_eq!(
            exact[0].action,
            EntryAction::ActivateTab(TabTarget {
                generation: 7,
                tab_id: 11,
                window_id: 2,
                url: "https://example.com/Path?q=1#f".to_string(),
            })
        );

        let by_alias = SearchResults::search(&exact, "cafe");
        assert_eq!(ids(&by_alias), vec![vec!["tab:7:11"]]);
        let by_title = SearchResults::search(&exact, "example page");
        assert_eq!(ids(&by_title), vec![vec!["tab:7:11"]]);

        let other_url = tab_entries(&[tab_input(
            12,
            2,
            "Example page",
            "https://example.com/Path?q=2#f",
            None,
        )]);
        assert_eq!(other_url[0].label, "Example page");
    }

    #[test]
    fn exact_url_tabs_inherit_saved_aliases_while_other_urls_do_not() {
        let input = |tab_id: i64, url: &str, aliases: &[&str]| TabEntryInput {
            generation: 7,
            tab_id,
            window_id: 2,
            title: "Example page".to_string(),
            url: url.to_string(),
            domain: "example.com".to_string(),
            saved_name: Some("Café del Puerto".to_string()),
            saved_aliases: aliases.iter().map(|alias| alias.to_string()).collect(),
        };
        let tabs = tab_entries(&[
            input(11, "https://example.com/Path?q=1#f", &["marina"]),
            input(12, "https://example.com/Path?q=2#f", &[]),
        ]);

        let by_alias = SearchResults::search(&tabs, "MARINA");
        assert_eq!(ids(&by_alias), vec![vec!["tab:7:11"]]);
        assert_eq!(by_alias.sections()[0].rows()[0].label, "Café del Puerto");

        let other_url_only = tab_entries(&[input(12, "https://example.com/Path?q=2#f", &[])]);
        assert!(SearchResults::search(&other_url_only, "marina")
            .sections()
            .is_empty());
    }

    #[test]
    fn ctrl_enter_maps_live_tabs_and_saved_links_to_their_explicit_new_tab_actions() {
        let target = TabTarget {
            generation: 7,
            tab_id: 11,
            window_id: 2,
            url: "https://example.com/docs".to_string(),
        };
        let tab =
            tab_entries(&[tab_input(11, 2, "Docs", "https://example.com/docs", None)]).remove(0);
        assert_eq!(tab.new_tab_intent(), Some(NewTabIntent::LiveTab(&target)));

        let link = Entry::new(
            "link:https://example.com/docs",
            "Docs",
            SectionKind::Openable,
        )
        .with_action(EntryAction::OpenUrl("https://example.com/docs".to_string()));
        assert_eq!(
            link.new_tab_intent(),
            Some(NewTabIntent::SavedUrl("https://example.com/docs"))
        );

        for entry in [
            Entry::new("app:editor", "Editor", SectionKind::Openable),
            Entry::window(
                "window:1",
                "Editor",
                WindowTarget {
                    xid: 9,
                    wm_instance: "editor".to_string(),
                    wm_class: "Editor".to_string(),
                },
                Some("editor.desktop".to_string()),
            ),
        ] {
            assert_eq!(entry.new_tab_intent(), None);
        }
    }

    fn brave_window(id: &str, label: &str, xid: u32) -> Entry {
        Entry::window(
            id,
            label,
            WindowTarget {
                xid,
                wm_instance: "brave-browser".to_string(),
                wm_class: "Brave-browser".to_string(),
            },
            Some("brave-browser.desktop".to_string()),
        )
    }

    #[test]
    fn matching_tabs_replace_brave_window_rows_in_the_browser_section() {
        let windows = vec![
            brave_window("window:1", "Brave — Docs", 1),
            window_entry("window:2", "Editor", None, 2),
        ];
        let tabs = tab_entries(&[tab_input(
            11,
            2,
            "Docs tab",
            "https://example.com/docs",
            None,
        )]);

        let grouped = group_browser_rows(compose_entries(&windows, &[], "docs"), &tabs, "docs");
        assert!(!grouped.iter().any(|entry| entry.id == "window:1"));
        assert!(grouped.iter().any(|entry| entry.id == "window:2"));
        assert!(grouped.iter().any(|entry| entry.id == "tab:7:11"));
    }

    #[test]
    fn brave_windows_are_the_fallback_only_when_no_tab_matches() {
        let windows = vec![brave_window("window:1", "Brave — Docs", 1)];
        let tabs = tab_entries(&[tab_input(11, 2, "Mail", "https://example.com/mail", None)]);

        let grouped = group_browser_rows(compose_entries(&windows, &[], "docs"), &tabs, "docs");
        let fallback = grouped
            .iter()
            .find(|entry| entry.id == "window:1")
            .expect("Brave window fallback");
        assert_eq!(fallback.section, SectionKind::Browser);

        let with_tab = group_browser_rows(compose_entries(&windows, &[], "mail"), &tabs, "mail");
        assert!(!with_tab.iter().any(|entry| entry.id == "window:1"));
        assert!(with_tab.iter().any(|entry| entry.id == "tab:7:11"));
    }

    #[test]
    fn ambiguous_browser_like_windows_are_not_reclassified() {
        let windows = vec![window_entry(
            "window:1",
            "Brave notes",
            Some("notes.desktop"),
            1,
        )];
        let grouped = group_browser_rows(compose_entries(&windows, &[], "brave"), &[], "brave");
        assert_eq!(grouped[0].section, SectionKind::OpenWindows);
    }

    fn saved_scope_inputs() -> Vec<TabEntryInput> {
        vec![
            tab_input(
                11,
                2,
                "Docs",
                "https://example.com/app/docs?tab=1#intro",
                None,
            ),
            tab_input(12, 3, "Project", "https://example.com/app/project", None),
            tab_input(13, 2, "Mail", "https://example.com/mail", None),
        ]
    }

    #[test]
    fn saved_url_scope_requires_the_same_origin_and_a_segment_boundary_path() {
        let saved = "https://example.com/app";
        assert!(saved_url_matches(saved, "https://example.com/app"));
        assert!(saved_url_matches(saved, "https://example.com/app/"));
        assert!(saved_url_matches(saved, "https://example.com/app/docs"));
        assert!(saved_url_matches(
            saved,
            "https://example.com/app/docs/deep"
        ));
        assert!(
            !saved_url_matches(saved, "https://example.com/application"),
            "a prefix is not a segment boundary"
        );
        assert!(!saved_url_matches(saved, "https://example.com/app2"));
        assert!(!saved_url_matches(saved, "https://example.com/"));
        assert!(
            !saved_url_matches(saved, "https://example.com/APP"),
            "paths stay case-sensitive"
        );
        assert!(
            !saved_url_matches(saved, "http://example.com/app"),
            "the scheme is part of the origin"
        );
        assert!(!saved_url_matches(saved, "https://www.example.com/app"));
        assert!(
            !saved_url_matches(saved, "https://example.com:8443/app"),
            "a different effective port is a different origin"
        );
        assert!(
            saved_url_matches("https://example.com:443/app", "https://example.com/app"),
            "the default port is the same origin"
        );
        assert!(
            saved_url_matches("https://example.com/app/", "https://example.com/app"),
            "a trailing slash stays a directory boundary, not a different page"
        );
        assert!(saved_url_matches(
            "https://example.com/app/",
            "https://example.com/app/child"
        ));
        assert!(
            saved_url_matches("https://example.com", "https://example.com/anything"),
            "the root path is an ancestor of every path"
        );
        for bad in [
            "example.com/app",
            "ftp://example.com/app",
            "javascript:alert(1)",
        ] {
            assert!(
                !saved_url_matches(bad, "https://example.com/app"),
                "input: {bad}"
            );
        }
        assert!(!saved_url_matches(
            "https://example.com/app",
            "https://example.com/redirect?url=https%3A%2F%2Fexample.com%2Fapp"
        ));
        assert!(!saved_url_matches(
            "https://example.com/app",
            "https://other.example/redirect?url=https%3A%2F%2Fexample.com%2Fapp"
        ));
    }

    #[test]
    fn saved_url_scope_honors_only_supplied_query_and_fragment_components() {
        let saved = "https://example.com/app?tab=1#intro";
        assert!(saved_url_matches(
            saved,
            "https://example.com/app?tab=1#intro"
        ));
        assert!(saved_url_matches(
            saved,
            "https://example.com/app/docs?tab=1#intro"
        ));
        assert!(!saved_url_matches(
            saved,
            "https://example.com/app?tab=2#intro"
        ));
        assert!(!saved_url_matches(saved, "https://example.com/app?tab=1"));
        assert!(!saved_url_matches(saved, "https://example.com/app#intro"));
        assert!(
            saved_url_matches(
                "https://example.com/app?tab=1",
                "https://example.com/app?tab=1#any"
            ),
            "an omitted fragment does not constrain matching"
        );
        assert!(
            saved_url_matches(
                "https://example.com/app",
                "https://example.com/app?tab=1#intro"
            ),
            "omitted query and fragment do not constrain matching"
        );
        assert!(
            !saved_url_matches("https://example.com/app?", "https://example.com/app"),
            "an explicitly empty query is supplied and must match exactly"
        );
        assert!(!saved_url_matches(
            "https://example.com/app#",
            "https://example.com/app"
        ));
    }

    #[test]
    fn saved_url_enter_never_opens_when_a_connected_bridge_lacks_ready_inventory() {
        let inputs = saved_scope_inputs();
        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/app",
                SavedUrlConnection::Disconnected,
                true,
                &inputs,
            ),
            SavedUrlEnter::OpenNormally,
        );
        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/app",
                SavedUrlConnection::Incompatible,
                true,
                &inputs,
            ),
            SavedUrlEnter::Incompatible,
        );
        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/app",
                SavedUrlConnection::Connected,
                false,
                &inputs,
            ),
            SavedUrlEnter::InventoryUnavailable,
        );
        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/never-saved",
                SavedUrlConnection::Connected,
                false,
                &[],
            ),
            SavedUrlEnter::InventoryUnavailable,
            "an empty inventory is not a zero-match ready inventory",
        );
    }

    #[test]
    fn saved_url_enter_opens_zero_switches_one_and_chooses_many() {
        let inputs = saved_scope_inputs();
        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/missing",
                SavedUrlConnection::Connected,
                true,
                &inputs,
            ),
            SavedUrlEnter::OpenSavedUrl,
        );
        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/app/docs?tab=1#intro",
                SavedUrlConnection::Connected,
                true,
                &inputs,
            ),
            SavedUrlEnter::Switch(TabTarget {
                generation: 7,
                tab_id: 11,
                window_id: 2,
                url: "https://example.com/app/docs?tab=1#intro".to_string(),
            }),
        );
        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/app",
                SavedUrlConnection::Connected,
                true,
                &inputs,
            ),
            SavedUrlEnter::Choose,
        );
        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/app",
                SavedUrlConnection::Connected,
                true,
                &inputs[..1],
            ),
            SavedUrlEnter::Switch(TabTarget {
                generation: 7,
                tab_id: 11,
                window_id: 2,
                url: "https://example.com/app/docs?tab=1#intro".to_string(),
            }),
        );
    }

    #[test]
    fn chooser_rows_keep_exact_targets_and_show_window_and_path_context() {
        let choices = saved_url_choices("https://example.com/app", &saved_scope_inputs());
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].id, "tab:7:11");
        assert_eq!(choices[0].label, "Docs");
        assert_eq!(
            choices[0].detail.as_deref(),
            Some("Window 2 (/app/docs)"),
            "the detail distinguishes rows without their titles"
        );
        assert_eq!(
            choices[0].action,
            EntryAction::ActivateTab(TabTarget {
                generation: 7,
                tab_id: 11,
                window_id: 2,
                url: "https://example.com/app/docs?tab=1#intro".to_string(),
            }),
        );
        assert_eq!(choices[1].id, "tab:7:12");
        assert_eq!(choices[1].label, "Project");
        let detail = choices[1].detail.as_deref().expect("window and path");
        assert!(detail.contains("Window 3"));
        assert!(detail.contains("/app/project"));
        assert!(saved_url_choices("https://example.com/none", &saved_scope_inputs()).is_empty());

        let untitled = saved_url_choices(
            "https://example.com/app",
            &[tab_input(14, 4, "  ", "https://example.com/app", None)],
        );
        assert_eq!(untitled[0].label, "example.com");
    }

    #[test]
    fn chooser_items_preserve_snapshot_order_without_a_section_header() {
        let choices = saved_url_choices("https://example.com/app", &saved_scope_inputs());
        let items = chooser_items(choices);
        assert_eq!(items.len(), 2);
        assert_eq!(
            items
                .iter()
                .filter_map(VisibleItem::selection_key)
                .collect::<Vec<_>>(),
            vec![
                SelectionKey::Entry("tab:7:11".to_string()),
                SelectionKey::Entry("tab:7:12".to_string()),
            ],
        );
        assert_eq!(chooser_items(Vec::new()), vec![VisibleItem::NoResults]);
    }

    #[test]
    fn chooser_refresh_never_selects_a_replacement_row() {
        let choices = saved_url_choices("https://example.com/app", &saved_scope_inputs());
        let items = chooser_items(choices);
        let mut navigator = Navigator::default();
        assert_eq!(navigator.reconcile(&items), Some(0));
        navigator.select(SelectionKey::Entry("tab:7:12".to_string()));
        assert_eq!(navigator.reconcile_existing(&items), Some(1));
        assert_eq!(
            navigator.selected().cloned(),
            Some(SelectionKey::Entry("tab:7:12".to_string())),
        );

        let reduced: Vec<VisibleItem> = items
            .iter()
            .filter(|item| {
                item.selection_key() != Some(SelectionKey::Entry("tab:7:12".to_string()))
            })
            .cloned()
            .collect();
        assert_eq!(navigator.reconcile_existing(&reduced), None);
        assert_eq!(
            navigator.selected(),
            None,
            "a vanished chooser row is never replaced by another row",
        );

        let mut fresh = Navigator::default();
        assert_eq!(
            fresh.reconcile_existing(&items),
            None,
            "a chooser refresh never selects implicitly",
        );
        assert_eq!(fresh.reconcile_existing(&[]), None);
    }
}
