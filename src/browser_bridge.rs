//! Private browser bridge and typed mutation translation.
//!
//! The extension host forwards bounded, versioned requests over a per-user Unix
//! socket. This module owns only transport and translation: reads come from the
//! committed catalog snapshot, and every mutation becomes one
//! [`CatalogCommand`] for the existing serialized writer. Nothing here writes
//! the catalog, runs commands, or follows browser-supplied paths.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread;
use std::time::Duration;

use crate::browser_protocol::{
    decode_base64, default_socket_path, parse_extension_origin, read_frame, BrowserRequest,
    ErrorCode, FaviconView, IconInput, LinkView, ProtocolError, ResponseEnvelope, ResponsePayload,
    SavedUrlOutcome, TabActionKind, TabActionOutcome, TabView, MAX_ICON_BYTES, MAX_INBOUND_FRAME,
    MAX_LIVE_FAVICON_BYTES, MAX_TABS_PER_MESSAGE,
};
use crate::catalog::{canonical_url, clean_link_name, Catalog, CatalogError};
use crate::catalog_forms::{canonical_icon_url, CatalogCommand};
use crate::catalog_store::CatalogEvent;
use crate::results::TabTarget;

/// One rejected browser request with an honest machine-readable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestError {
    pub code: ErrorCode,
    pub message: String,
}

impl RequestError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, message)
    }

    fn unavailable() -> Self {
        Self::new(ErrorCode::Unavailable, CatalogError::Unreadable.to_string())
    }
}

impl From<CatalogError> for RequestError {
    fn from(error: CatalogError) -> Self {
        let code = match &error {
            CatalogError::DuplicateLink => ErrorCode::Duplicate,
            CatalogError::LinkNotFound | CatalogError::StaleDiscovery => ErrorCode::NotFound,
            CatalogError::Busy => ErrorCode::Busy,
            CatalogError::Icon(_) | CatalogError::InvalidIconReference => ErrorCode::IconInvalid,
            CatalogError::SaveFailed(_) => ErrorCode::WriteFailed,
            CatalogError::UnsupportedVersion(_) | CatalogError::Unreadable => {
                ErrorCode::Unavailable
            }
            _ => ErrorCode::InvalidRequest,
        };
        Self {
            code,
            message: error.to_string(),
        }
    }
}

/// The mutation a commit should report to its requesting connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationKind {
    Save { created: bool, url: String },
    Update { url: String },
    Delete { url: String },
}

/// What an explicit icon choice needs before it can become a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconTarget {
    Save {
        name: String,
        url: String,
    },
    Update {
        original_url: String,
        name: String,
        url: String,
    },
}

/// One translated browser request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserAction {
    Reply(ResponsePayload),
    Submit {
        command: CatalogCommand,
        kind: MutationKind,
    },
    FetchIcon {
        url: String,
        target: IconTarget,
    },
}

/// Translates one validated request against the committed snapshot.
pub fn translate_request(
    catalog: Option<&Catalog>,
    request: &BrowserRequest,
) -> Result<BrowserAction, RequestError> {
    if matches!(request, BrowserRequest::Ping) {
        return Ok(BrowserAction::Reply(ResponsePayload::Pong));
    }
    let catalog = catalog.ok_or_else(RequestError::unavailable)?;

    match request {
        BrowserRequest::Ping => unreachable!(),
        BrowserRequest::TabsSnapshot { .. }
        | BrowserRequest::TabsClear { .. }
        | BrowserRequest::TabsPoll { .. }
        | BrowserRequest::TabsFavicons { .. }
        | BrowserRequest::TabActionReport { .. }
        | BrowserRequest::SavedUrlPoll {}
        | BrowserRequest::SavedUrlReport { .. } => Err(RequestError::invalid(
            "The live-tab request is handled outside the catalog",
        )),
        BrowserRequest::Status { url } => {
            let url = canonical_url(url)?;
            let link = catalog.links.iter().find(|link| link.url == url);
            Ok(BrowserAction::Reply(ResponsePayload::Status {
                saved: link.is_some(),
                link: link.map(link_view),
            }))
        }
        BrowserRequest::List { offset, limit } => {
            let total_len = catalog.links.len();
            let total = u32::try_from(total_len).map_err(|_| {
                RequestError::new(
                    ErrorCode::Unavailable,
                    "The saved-link catalog is outside the protocol range",
                )
            })?;
            let offset = *offset as usize;
            let end = offset
                .checked_add(*limit as usize)
                .ok_or_else(|| {
                    RequestError::new(
                        ErrorCode::Unavailable,
                        "The saved-link page is out of range",
                    )
                })?
                .min(total_len);
            let links = if offset < total_len {
                catalog.links[offset..end].iter().map(link_view).collect()
            } else {
                Vec::new()
            };
            let next_offset = checked_next_offset(end, total_len)?;
            Ok(BrowserAction::Reply(ResponsePayload::Links {
                links,
                total,
                next_offset,
            }))
        }
        BrowserRequest::Save { name, url, icon } => {
            let url = canonical_url(url)?;
            if let Some(link) = catalog.links.iter().find(|link| link.url == url) {
                return Ok(BrowserAction::Reply(ResponsePayload::Saved {
                    created: false,
                    link: link_view(link),
                }));
            }
            let name = clean_link_name(name)?;
            let kind = MutationKind::Save {
                created: true,
                url: url.clone(),
            };
            icon_action(name, url, icon, kind, None)
        }
        BrowserRequest::Update {
            original_url,
            name,
            url,
            icon,
        } => {
            let original_url = canonical_url(original_url)?;
            if !catalog.links.iter().any(|link| link.url == original_url) {
                return Err(CatalogError::LinkNotFound.into());
            }
            let url = canonical_url(url)?;
            let name = clean_link_name(name)?;
            let kind = MutationKind::Update { url: url.clone() };
            icon_action(name, url, icon, kind, Some(original_url))
        }
        BrowserRequest::Delete { url } => {
            let url = canonical_url(url)?;
            if !catalog.links.iter().any(|link| link.url == url) {
                return Err(CatalogError::LinkNotFound.into());
            }
            Ok(BrowserAction::Submit {
                command: CatalogCommand::DeleteLink { url: url.clone() },
                kind: MutationKind::Delete { url },
            })
        }
    }
}

/// Converts a continuation offset to the wire type without wrapping.
fn checked_next_offset(end: usize, total: usize) -> Result<Option<u32>, RequestError> {
    if end >= total {
        return Ok(None);
    }
    u32::try_from(end).map(Some).map_err(|_| {
        RequestError::new(
            ErrorCode::Unavailable,
            "The saved-link continuation is outside the protocol range",
        )
    })
}

fn icon_action(
    name: String,
    url: String,
    icon: &Option<IconInput>,
    kind: MutationKind,
    original_url: Option<String>,
) -> Result<BrowserAction, RequestError> {
    let update = original_url.is_some();
    match icon {
        None => {
            let command = if let Some(original_url) = original_url {
                CatalogCommand::UpdateLinkWithoutIcon {
                    original_url,
                    name,
                    url,
                }
            } else {
                CatalogCommand::AddLinkWithoutIcon { name, url }
            };
            Ok(BrowserAction::Submit { command, kind })
        }
        Some(IconInput::Bytes { data }) => {
            let image_bytes = crate::browser_protocol::decode_base64(data, MAX_ICON_BYTES)
                .map_err(|error| RequestError::invalid(error.to_string()))?;
            let command = if let Some(original_url) = original_url {
                CatalogCommand::UpdateLinkImageBytes {
                    original_url,
                    name,
                    url,
                    image_bytes,
                }
            } else {
                CatalogCommand::AddLinkImageBytes {
                    name,
                    url,
                    image_bytes,
                }
            };
            Ok(BrowserAction::Submit { command, kind })
        }
        Some(IconInput::Url { url: icon_url }) => {
            let icon_url = canonical_icon_url(icon_url)?;
            let target = if update {
                IconTarget::Update {
                    original_url: original_url.expect("checked above"),
                    name,
                    url,
                }
            } else {
                IconTarget::Save { name, url }
            };
            let _ = kind;
            Ok(BrowserAction::FetchIcon {
                url: icon_url,
                target,
            })
        }
    }
}

impl IconTarget {
    /// Builds the explicit-icon command after a successful bounded fetch.
    pub fn into_command(self, icon_png: Vec<u8>) -> CatalogCommand {
        match self {
            Self::Save { name, url } => CatalogCommand::AddLinkIcon {
                name,
                url,
                icon_png,
                aliases: Vec::new(),
            },
            Self::Update {
                original_url,
                name,
                url,
            } => CatalogCommand::UpdateLinkIcon {
                original_url,
                name,
                url,
                icon_png,
                aliases: None,
            },
        }
    }

    pub fn kind(&self, created: bool) -> MutationKind {
        match self {
            Self::Save { url, .. } => MutationKind::Save {
                created,
                url: url.clone(),
            },
            Self::Update { url, .. } => MutationKind::Update { url: url.clone() },
        }
    }
}

fn link_view(link: &crate::catalog::SavedLink) -> LinkView {
    LinkView {
        name: link.name.clone(),
        url: link.url.clone(),
        has_icon: link.icon.is_some(),
    }
}

/// Builds the reply for one durable commit.
pub fn committed_response(
    request_id: u64,
    kind: &MutationKind,
    catalog: &Catalog,
) -> ResponseEnvelope {
    match kind {
        MutationKind::Save { created, url } => match catalog.links.iter().find(|l| l.url == *url) {
            Some(link) => ResponseEnvelope::success(
                request_id,
                ResponsePayload::Saved {
                    created: *created,
                    link: link_view(link),
                },
            ),
            None => ResponseEnvelope::failure(
                request_id,
                ErrorCode::Internal,
                "The saved link is missing after the write",
            ),
        },
        MutationKind::Update { url } => match catalog.links.iter().find(|l| l.url == *url) {
            Some(link) => ResponseEnvelope::success(
                request_id,
                ResponsePayload::Updated {
                    link: link_view(link),
                },
            ),
            None => ResponseEnvelope::failure(
                request_id,
                ErrorCode::Internal,
                "The saved link is missing after the update",
            ),
        },
        MutationKind::Delete { url } => {
            ResponseEnvelope::success(request_id, ResponsePayload::Deleted { url: url.clone() })
        }
    }
}

/// Builds an honest failure reply for a rejected request.
pub fn failed_response(request_id: u64, error: &RequestError) -> ResponseEnvelope {
    ResponseEnvelope::failure(request_id, error.code, error.message.clone())
}

/// Convenience for a failure produced by the serialized writer.
pub fn catalog_failure(request_id: u64, error: &CatalogError) -> ResponseEnvelope {
    failed_response(request_id, &RequestError::from(error.clone()))
}

/// One browser mutation waiting for its own serialized commit or failure.
struct PendingBrowserMutation {
    request_id: u64,
    kind: MutationKind,
    reply: SyncSender<ResponseEnvelope>,
}

/// One correlated outcome released by a matching writer event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserCompletion {
    pub request_id: u64,
    pub kind: MutationKind,
    pub committed: bool,
}

/// What the resident currently knows about the opted-in live-tab connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiveTabsStatus {
    #[default]
    Off,
    Collecting,
    Active,
    Revoked,
    Disconnected,
}

/// One canonical live tab kept only in resident memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTab {
    pub tab_id: i64,
    pub window_id: i64,
    pub title: String,
    pub url: String,
}

/// Why a palette-selected tab action cannot be queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveTabActionError {
    Unavailable,
    Stale,
    Busy,
}

/// One bounded favicon captured for the exact current snapshot identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFaviconJob {
    pub generation: u64,
    pub revision: u64,
    pub tab_id: i64,
    pub window_id: i64,
    pub url: String,
    pub bytes: Vec<u8>,
}

/// Confirmed outcome returned to the palette after the extension revalidated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabActionReportResult {
    pub kind: TabActionKind,
    pub outcome: TabActionOutcome,
    /// Exact target kept in the pending action; never resent by the extension.
    pub target: TabTarget,
}

impl TabActionReportResult {
    /// The exact URL only for a fresh acknowledged **new tab** opening.
    pub fn opened_new_tab_url(&self) -> Option<&str> {
        (self.kind == TabActionKind::NewTab && self.outcome == TabActionOutcome::Opened)
            .then_some(self.target.url.as_str())
    }
}

#[derive(Debug)]
struct CollectingSnapshot {
    total: u32,
    next_sequence: u32,
    tabs: Vec<LiveTab>,
}

#[derive(Debug)]
struct PendingTabAction {
    action_id: u64,
    kind: TabActionKind,
    target: TabTarget,
    delivered: bool,
}

/// In-memory live tabs bound to one current connection generation.
///
/// Nothing is persisted, and nothing becomes visible until a complete opted-in
/// snapshot arrives. Revocation, disconnect, or a newer generation clears it
/// immediately and invalidates every older action.
#[derive(Debug, Default)]
pub struct LiveTabs {
    generation: u64,
    connection: Option<u64>,
    active: Vec<LiveTab>,
    collecting: Option<CollectingSnapshot>,
    status: LiveTabsStatus,
    pending_action: Option<PendingTabAction>,
    next_action_id: u64,
    revision: u64,
    next_revision: u64,
}

impl LiveTabs {
    pub fn status(&self) -> LiveTabsStatus {
        self.status
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn active_tabs(&self) -> &[LiveTab] {
        &self.active
    }

    /// The revision of the active complete snapshot; zero when none is active.
    pub fn revision(&self) -> u64 {
        matches!(
            self.status,
            LiveTabsStatus::Collecting | LiveTabsStatus::Active
        )
        .then_some(self.revision)
        .unwrap_or(0)
    }

    /// Checks one optional favicon batch against the exact active snapshot.
    ///
    /// The batch is bound to the connection that owns the session, the exact
    /// generation, and the revision assigned when the snapshot started. Any
    /// stale identity is skipped; malformed bounded data rejects the batch.
    pub fn accept_favicons(
        &self,
        connection: u64,
        generation: u64,
        revision: u64,
        favicons: Vec<FaviconView>,
    ) -> Result<Vec<LiveFaviconJob>, RequestError> {
        if self.status != LiveTabsStatus::Active
            || self.connection != Some(connection)
            || generation != self.generation
            || revision == 0
            || revision != self.revision
        {
            return Err(RequestError::invalid(
                "The live-favicon batch belongs to an older connection",
            ));
        }
        let mut jobs = Vec::new();
        for favicon in favicons {
            if !self.live_identity_matches(favicon.tab_id, favicon.window_id, favicon.url.as_str())
            {
                continue;
            }
            let bytes = decode_base64(&favicon.data, MAX_LIVE_FAVICON_BYTES)
                .map_err(|error| RequestError::invalid(error.to_string()))?;
            jobs.push(LiveFaviconJob {
                generation,
                revision,
                tab_id: favicon.tab_id,
                window_id: favicon.window_id,
                url: favicon.url,
                bytes,
            });
        }
        Ok(jobs)
    }

    /// True only while the decoded identity still belongs to the active snapshot.
    pub fn favicon_target_current(
        &self,
        generation: u64,
        revision: u64,
        tab_id: i64,
        window_id: i64,
        url: &str,
    ) -> bool {
        self.status == LiveTabsStatus::Active
            && revision != 0
            && generation == self.generation
            && revision == self.revision
            && self.live_identity_matches(tab_id, window_id, url)
    }

    fn live_identity_matches(&self, tab_id: i64, window_id: i64, url: &str) -> bool {
        self.active
            .iter()
            .any(|tab| tab.tab_id == tab_id && tab.window_id == window_id && tab.url == url)
    }

    /// Accepts one bounded page. Only a complete final page becomes visible.
    pub fn accept_snapshot(
        &mut self,
        connection: u64,
        generation: u64,
        sequence: u32,
        total: u32,
        final_page: bool,
        tabs: Vec<TabView>,
    ) -> Result<u32, RequestError> {
        if generation < self.generation {
            return Err(RequestError::invalid(
                "The live-tab snapshot belongs to an older connection",
            ));
        }
        if generation > self.generation {
            self.generation = generation;
            self.connection = Some(connection);
            self.active.clear();
            self.collecting = None;
            self.pending_action = None;
            self.revision = 0;
            self.status = LiveTabsStatus::Collecting;
        } else {
            match self.status {
                LiveTabsStatus::Off | LiveTabsStatus::Revoked | LiveTabsStatus::Disconnected => {
                    return Err(RequestError::invalid(
                        "The live-tab session needs a fresh generation",
                    ));
                }
                LiveTabsStatus::Collecting | LiveTabsStatus::Active => {
                    self.connection = Some(connection);
                }
            }
        }

        let page: Vec<LiveTab> = tabs
            .into_iter()
            .map(|tab| {
                if tab.tab_id <= 0 || tab.window_id <= 0 {
                    return Err(RequestError::invalid("The live-tab identity is invalid"));
                }
                let url = canonical_url(&tab.url)
                    .map_err(|error| RequestError::invalid(error.to_string()))?;
                Ok(LiveTab {
                    tab_id: tab.tab_id,
                    window_id: tab.window_id,
                    title: tab.title.trim().to_string(),
                    url,
                })
            })
            .collect::<Result<_, RequestError>>()?;
        if page.len() > MAX_TABS_PER_MESSAGE {
            return Err(RequestError::invalid("The live-tab snapshot is too large"));
        }

        if sequence == 0 {
            if page.len() > total as usize {
                return Err(RequestError::invalid(
                    "The live-tab snapshot is out of range",
                ));
            }
            self.next_revision = self.next_revision.wrapping_add(1).max(1);
            self.revision = self.next_revision;
            self.collecting = Some(CollectingSnapshot {
                total,
                next_sequence: 1,
                tabs: page,
            });
            self.status = LiveTabsStatus::Collecting;
        } else {
            let Some(mut collecting) = self.collecting.take() else {
                return Err(RequestError::invalid(
                    "The live-tab snapshot sequence is invalid",
                ));
            };
            if sequence != collecting.next_sequence || total != collecting.total {
                return Err(RequestError::invalid(
                    "The live-tab snapshot sequence is invalid",
                ));
            }
            collecting.tabs.extend(page);
            collecting.next_sequence = collecting.next_sequence.saturating_add(1);
            if collecting.tabs.len() > collecting.total as usize {
                return Err(RequestError::invalid(
                    "The live-tab snapshot is out of range",
                ));
            }
            self.collecting = Some(collecting);
        }

        if final_page {
            let Some(collecting) = self.collecting.take() else {
                return Err(RequestError::invalid(
                    "The live-tab snapshot sequence is invalid",
                ));
            };
            if collecting.tabs.len() != collecting.total as usize {
                return Err(RequestError::invalid("The live-tab snapshot is incomplete"));
            }
            self.active = collecting.tabs;
            self.status = LiveTabsStatus::Active;
        }
        Ok(total)
    }

    /// Clears metadata at once for an explicit opt-out or revocation.
    pub fn clear(&mut self, generation: u64, revoked: bool) -> Result<(), RequestError> {
        if generation < self.generation {
            return Err(RequestError::invalid(
                "The live-tab clear belongs to an older connection",
            ));
        }
        self.generation = generation;
        self.connection = None;
        self.active.clear();
        self.collecting = None;
        self.pending_action = None;
        self.revision = 0;
        self.status = if revoked {
            LiveTabsStatus::Revoked
        } else {
            LiveTabsStatus::Off
        };
        Ok(())
    }

    /// Clears a snapshot when its owning private connection closes.
    pub fn disconnected(&mut self, connection: u64) -> bool {
        if self.connection != Some(connection)
            || !matches!(
                self.status,
                LiveTabsStatus::Active | LiveTabsStatus::Collecting
            )
        {
            return false;
        }
        self.connection = None;
        self.active.clear();
        self.collecting = None;
        self.pending_action = None;
        self.revision = 0;
        self.status = LiveTabsStatus::Disconnected;
        true
    }

    /// Queues one action only for an exact tab in the active generation.
    pub fn queue_action(
        &mut self,
        kind: TabActionKind,
        target: TabTarget,
    ) -> Result<u64, LiveTabActionError> {
        if self.status != LiveTabsStatus::Active {
            return Err(LiveTabActionError::Unavailable);
        }
        if target.generation != self.generation
            || !self.active.iter().any(|tab| {
                tab.tab_id == target.tab_id
                    && tab.window_id == target.window_id
                    && tab.url == target.url
            })
        {
            return Err(LiveTabActionError::Stale);
        }
        if self.pending_action.is_some() {
            return Err(LiveTabActionError::Busy);
        }

        self.next_action_id = self.next_action_id.wrapping_add(1).max(1);
        let action_id = self.next_action_id;
        self.pending_action = Some(PendingTabAction {
            action_id,
            kind,
            target,
            delivered: false,
        });
        Ok(action_id)
    }

    /// The next extension poll receives one pending action exactly once.
    pub fn poll(&mut self, generation: u64) -> ResponsePayload {
        if self.status != LiveTabsStatus::Active || generation != self.generation {
            return ResponsePayload::TabsIdle {
                active: false,
                generation: self.generation,
            };
        }
        if let Some(pending) = self.pending_action.as_mut() {
            if !pending.delivered {
                pending.delivered = true;
                return ResponsePayload::TabAction {
                    action_id: pending.action_id,
                    action: pending.kind,
                    tab_id: pending.target.tab_id,
                    window_id: pending.target.window_id,
                    url: pending.target.url.clone(),
                };
            }
        }
        ResponsePayload::TabsIdle {
            active: true,
            generation: self.generation,
        }
    }

    /// Accepts only the report for the current action; a stale target is
    /// removed from the visible list immediately.
    pub fn report_action(
        &mut self,
        generation: u64,
        action_id: u64,
        outcome: TabActionOutcome,
    ) -> Result<TabActionReportResult, RequestError> {
        if self.status != LiveTabsStatus::Active || generation != self.generation {
            return Err(RequestError::invalid(
                "The live-tab action belongs to an older connection",
            ));
        }
        let Some(pending) = self.pending_action.take() else {
            return Err(RequestError::invalid(
                "The live-tab action is no longer current",
            ));
        };
        if pending.action_id != action_id {
            self.pending_action = Some(pending);
            return Err(RequestError::invalid(
                "The live-tab action is no longer current",
            ));
        }
        if outcome == TabActionOutcome::Stale {
            self.active.retain(|tab| {
                !(tab.tab_id == pending.target.tab_id
                    && tab.window_id == pending.target.window_id
                    && tab.url == pending.target.url)
            });
        }
        Ok(TabActionReportResult {
            kind: pending.kind,
            outcome,
            target: pending.target,
        })
    }
}

/// Why the palette cannot queue an explicit saved-URL opening.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedUrlOpenError {
    /// No compatible worker is currently connected; ordinary opening is safe.
    Disconnected,
    /// One saved-URL opening is already waiting for delivery or confirmation.
    Busy,
    /// A worker with a different protocol version was seen; fail closed.
    Incompatible,
}

/// One confirmed saved-URL opening result for the palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedUrlCompletion {
    /// The extension acknowledged a new tab or window at the exact URL.
    Opened { url: String },
    /// The extension attempted the opening and failed; never retried.
    Failed { url: String },
    /// The connection closed before delivery; the caller may open normally.
    Disconnected { url: String },
    /// The connection closed after delivery; Brave may already have opened it.
    Uncertain { url: String },
}

#[derive(Debug)]
struct PendingSavedUrlOpen {
    action_id: u64,
    url: String,
    delivered: bool,
}

/// Command-only saved-URL opening state bound to the current worker connection.
///
/// This path is deliberately independent from the opt-in live-tab metadata
/// generation: a worker that never reads tab metadata can still poll here and
/// receive one exact saved URL to open. Nothing is persisted and no command is
/// ever replayed after delivery.
#[derive(Debug, Default)]
pub struct SavedUrlCommands {
    connection: Option<u64>,
    incompatible: bool,
    pending: Option<PendingSavedUrlOpen>,
    delivery_connection: Option<u64>,
    next_action_id: u64,
}

impl SavedUrlCommands {
    /// True while a compatible worker connection has polled this resident.
    pub fn is_connected(&self) -> bool {
        self.connection.is_some()
    }

    /// Test-only alias for a resident that has a compatible worker.
    #[cfg(test)]
    pub fn is_ready(&self) -> bool {
        self.is_connected()
    }

    /// True after an incompatible worker was seen and before a compatible poll.
    pub fn is_incompatible(&self) -> bool {
        self.incompatible && self.connection.is_none()
    }

    /// Registers readiness and releases one pending command exactly once.
    pub fn poll(&mut self, connection: u64) -> ResponsePayload {
        self.connection = Some(connection);
        self.incompatible = false;
        if let Some(pending) = self.pending.as_mut() {
            if !pending.delivered {
                pending.delivered = true;
                self.delivery_connection = Some(connection);
                return ResponsePayload::SavedUrlAction {
                    action_id: pending.action_id,
                    url: pending.url.clone(),
                };
            }
        }
        ResponsePayload::SavedUrlIdle
    }

    /// Queues one exact saved URL only for an already connected worker.
    pub fn queue(&mut self, url: String) -> Result<u64, SavedUrlOpenError> {
        if self.pending.is_some() {
            return Err(SavedUrlOpenError::Busy);
        }
        if self.connection.is_none() {
            return Err(if self.incompatible {
                SavedUrlOpenError::Incompatible
            } else {
                SavedUrlOpenError::Disconnected
            });
        }
        self.next_action_id = self.next_action_id.wrapping_add(1).max(1);
        let action_id = self.next_action_id;
        self.pending = Some(PendingSavedUrlOpen {
            action_id,
            url,
            delivered: false,
        });
        self.delivery_connection = None;
        Ok(action_id)
    }

    /// Accepts only the report from the connection that received this command.
    pub fn report(
        &mut self,
        connection: u64,
        action_id: u64,
        outcome: SavedUrlOutcome,
    ) -> Result<SavedUrlCompletion, RequestError> {
        let Some(pending) = self.pending.take() else {
            return Err(RequestError::invalid(
                "The saved-link opening is no longer current",
            ));
        };
        if self.delivery_connection != Some(connection) || pending.action_id != action_id {
            self.pending = Some(pending);
            return Err(RequestError::invalid(
                "The saved-link opening is no longer current",
            ));
        }
        self.delivery_connection = None;
        Ok(match outcome {
            SavedUrlOutcome::Opened => SavedUrlCompletion::Opened { url: pending.url },
            SavedUrlOutcome::Failed => SavedUrlCompletion::Failed { url: pending.url },
        })
    }

    /// Handles one private connection close. Only a command owned by that
    /// connection yields a completion; a delivered command stays uncertain.
    pub fn disconnected(
        &mut self,
        connection: u64,
        incompatible: bool,
    ) -> Option<SavedUrlCompletion> {
        let was_current = self.connection == Some(connection);
        if was_current {
            self.connection = None;
            self.incompatible = incompatible;
        }
        let owned = self.delivery_connection == Some(connection)
            || (was_current
                && self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| !pending.delivered));
        if !owned {
            return None;
        }
        let pending = self.pending.take()?;
        self.delivery_connection = None;
        Some(if pending.delivered {
            SavedUrlCompletion::Uncertain { url: pending.url }
        } else {
            SavedUrlCompletion::Disconnected { url: pending.url }
        })
    }
}

/// What routing one bridge request needs from its GTK host.
#[derive(Debug)]
pub enum BrowserDispatchOutcome {
    /// The reply was already sent from the committed snapshot.
    Replied,
    /// A live-tab lifecycle request was answered from resident memory.
    LiveTabReplied,
    /// One optional favicon batch was checked against the active snapshot.
    FaviconsAccepted {
        generation: u64,
        revision: u64,
        jobs: Vec<LiveFaviconJob>,
    },
    /// A live-tab action was confirmed by the extension.
    TabActionCompleted {
        kind: TabActionKind,
        outcome: TabActionOutcome,
        /// Exact target retained by the resident pending action.
        target: TabTarget,
    },
    /// A command-only saved-URL lifecycle request was answered in memory.
    SavedUrlReplied,
    /// A command-only saved-URL opening was confirmed by the extension.
    SavedUrlCompleted { completion: SavedUrlCompletion },
    /// A mutation was accepted by the serialized writer.
    Submitted { request: u64 },
    /// An explicit icon URL still needs the bounded fetcher.
    IconFetch {
        request_id: u64,
        url: String,
        target: IconTarget,
        reply: SyncSender<ResponseEnvelope>,
    },
    /// The request was rejected and its failure reply was sent.
    Rejected,
}

/// Correlates browser requests with the resident's single serialized writer.
///
/// The palette and the real-host contract test share this routing and
/// completion path; only the icon fetch and presentation stay outside.
#[derive(Default)]
pub struct BrowserMutationRelay {
    pending: HashMap<u64, PendingBrowserMutation>,
}

impl BrowserMutationRelay {
    /// Translates and routes one bridge request. A success reply is sent only
    /// from [`Self::complete`], after the matching writer event.
    pub fn dispatch<F>(
        &mut self,
        catalog: Option<&Catalog>,
        live_tabs: Option<&mut LiveTabs>,
        saved_urls: Option<&mut SavedUrlCommands>,
        incoming: BridgeRequest,
        submit: F,
    ) -> BrowserDispatchOutcome
    where
        F: FnOnce(CatalogCommand) -> Result<u64, CatalogError>,
    {
        let BridgeRequest {
            request_id,
            origin,
            request,
            reply,
            connection,
        } = incoming;
        // Only the native host reaches this socket with a real browser origin.
        if origin
            .as_deref()
            .and_then(|origin| parse_extension_origin(origin).ok())
            .is_none()
        {
            let _ = reply.send(ResponseEnvelope::failure(
                request_id,
                ErrorCode::InvalidRequest,
                "The browser origin is not allowed",
            ));
            return BrowserDispatchOutcome::Rejected;
        }
        if is_live_tab_request(&request) {
            return dispatch_live_tabs(live_tabs, connection, request_id, request, reply);
        }
        if is_saved_url_request(&request) {
            return dispatch_saved_urls(saved_urls, connection, request_id, request, reply);
        }
        match translate_request(catalog, &request) {
            Ok(BrowserAction::Reply(payload)) => {
                let _ = reply.send(ResponseEnvelope::success(request_id, payload));
                BrowserDispatchOutcome::Replied
            }
            Ok(BrowserAction::Submit { command, kind }) => match submit(command) {
                Ok(request) => {
                    self.pending.insert(
                        request,
                        PendingBrowserMutation {
                            request_id,
                            kind,
                            reply,
                        },
                    );
                    BrowserDispatchOutcome::Submitted { request }
                }
                Err(error) => {
                    let _ = reply.send(catalog_failure(request_id, &error));
                    BrowserDispatchOutcome::Rejected
                }
            },
            Ok(BrowserAction::FetchIcon { url, target }) => BrowserDispatchOutcome::IconFetch {
                request_id,
                url,
                target,
                reply,
            },
            Err(error) => {
                let _ = reply.send(failed_response(request_id, &error));
                BrowserDispatchOutcome::Rejected
            }
        }
    }

    /// Accepts a follow-up command for an explicit icon fetch. A refused
    /// submission sends its own correlated failure reply.
    pub fn submit_pending<F>(
        &mut self,
        request_id: u64,
        kind: MutationKind,
        reply: SyncSender<ResponseEnvelope>,
        command: CatalogCommand,
        submit: F,
    ) -> Result<u64, CatalogError>
    where
        F: FnOnce(CatalogCommand) -> Result<u64, CatalogError>,
    {
        let request = match submit(command) {
            Ok(request) => request,
            Err(error) => {
                let _ = reply.send(catalog_failure(request_id, &error));
                return Err(error);
            }
        };
        self.pending.insert(
            request,
            PendingBrowserMutation {
                request_id,
                kind,
                reply,
            },
        );
        Ok(request)
    }

    /// Releases a browser reply only for the event carrying the same writer
    /// request. Loaded and unrelated events never answer a browser mutation.
    pub fn complete(&mut self, event: &CatalogEvent) -> Option<BrowserCompletion> {
        let request = match event {
            CatalogEvent::Committed { request, .. }
            | CatalogEvent::Failed { request, .. }
            | CatalogEvent::DiscoveryIgnored { request } => *request,
            CatalogEvent::Loaded(_) => return None,
        };
        let pending = self.pending.remove(&request)?;
        let (response, committed) = match event {
            CatalogEvent::Committed { catalog, .. } => (
                committed_response(pending.request_id, &pending.kind, catalog),
                true,
            ),
            CatalogEvent::Failed { error, .. } => {
                (catalog_failure(pending.request_id, error), false)
            }
            CatalogEvent::DiscoveryIgnored { .. } => (
                ResponseEnvelope::failure(
                    pending.request_id,
                    ErrorCode::Internal,
                    "The saved links worker is no longer available",
                ),
                false,
            ),
            CatalogEvent::Loaded(_) => unreachable!(),
        };
        let _ = pending.reply.send(response);
        Some(BrowserCompletion {
            request_id: pending.request_id,
            kind: pending.kind,
            committed,
        })
    }

    /// Fails every waiting browser request when the writer stops.
    pub fn fail_all(&mut self, message: &str) {
        let pending: Vec<PendingBrowserMutation> =
            self.pending.drain().map(|(_, pending)| pending).collect();
        for pending in pending {
            let _ = pending.reply.send(ResponseEnvelope::failure(
                pending.request_id,
                ErrorCode::Unavailable,
                message,
            ));
        }
    }
}

fn is_live_tab_request(request: &BrowserRequest) -> bool {
    matches!(
        request,
        BrowserRequest::TabsSnapshot { .. }
            | BrowserRequest::TabsClear { .. }
            | BrowserRequest::TabsPoll { .. }
            | BrowserRequest::TabsFavicons { .. }
            | BrowserRequest::TabActionReport { .. }
    )
}

fn is_saved_url_request(request: &BrowserRequest) -> bool {
    matches!(
        request,
        BrowserRequest::SavedUrlPoll {} | BrowserRequest::SavedUrlReport { .. }
    )
}

fn dispatch_live_tabs(
    live_tabs: Option<&mut LiveTabs>,
    connection: u64,
    request_id: u64,
    request: BrowserRequest,
    reply: SyncSender<ResponseEnvelope>,
) -> BrowserDispatchOutcome {
    let Some(live) = live_tabs else {
        let _ = reply.send(ResponseEnvelope::failure(
            request_id,
            ErrorCode::Unavailable,
            "Live tabs are unavailable",
        ));
        return BrowserDispatchOutcome::Rejected;
    };
    match request {
        BrowserRequest::TabsSnapshot {
            generation,
            sequence,
            total,
            final_page,
            tabs,
        } => {
            match live.accept_snapshot(connection, generation, sequence, total, final_page, tabs) {
                Ok(total) => {
                    let revision = live.revision();
                    let _ = reply.send(ResponseEnvelope::success(
                        request_id,
                        ResponsePayload::TabsAccepted {
                            generation,
                            total,
                            revision,
                        },
                    ));
                    BrowserDispatchOutcome::LiveTabReplied
                }
                Err(error) => {
                    let _ = reply.send(failed_response(request_id, &error));
                    BrowserDispatchOutcome::Rejected
                }
            }
        }
        BrowserRequest::TabsClear {
            generation,
            revoked,
        } => match live.clear(generation, revoked) {
            Ok(()) => {
                let _ = reply.send(ResponseEnvelope::success(
                    request_id,
                    ResponsePayload::TabsCleared {
                        generation,
                        revoked,
                    },
                ));
                BrowserDispatchOutcome::LiveTabReplied
            }
            Err(error) => {
                let _ = reply.send(failed_response(request_id, &error));
                BrowserDispatchOutcome::Rejected
            }
        },
        BrowserRequest::TabsPoll { generation } => {
            let _ = reply.send(ResponseEnvelope::success(request_id, live.poll(generation)));
            BrowserDispatchOutcome::LiveTabReplied
        }
        BrowserRequest::TabsFavicons {
            generation,
            revision,
            favicons,
        } => match live.accept_favicons(connection, generation, revision, favicons) {
            Ok(jobs) => {
                let accepted = jobs.len() as u32;
                let _ = reply.send(ResponseEnvelope::success(
                    request_id,
                    ResponsePayload::FaviconsAccepted { accepted },
                ));
                BrowserDispatchOutcome::FaviconsAccepted {
                    generation,
                    revision,
                    jobs,
                }
            }
            Err(error) => {
                let _ = reply.send(failed_response(request_id, &error));
                BrowserDispatchOutcome::Rejected
            }
        },
        BrowserRequest::TabActionReport {
            generation,
            action_id,
            outcome,
        } => match live.report_action(generation, action_id, outcome) {
            Ok(result) => {
                let _ = reply.send(ResponseEnvelope::success(
                    request_id,
                    ResponsePayload::TabActionAcknowledged {
                        action_id,
                        outcome: result.outcome,
                    },
                ));
                BrowserDispatchOutcome::TabActionCompleted {
                    kind: result.kind,
                    outcome: result.outcome,
                    target: result.target,
                }
            }
            Err(error) => {
                let _ = reply.send(failed_response(request_id, &error));
                BrowserDispatchOutcome::Rejected
            }
        },
        _ => unreachable!("checked by is_live_tab_request"),
    }
}

fn dispatch_saved_urls(
    saved_urls: Option<&mut SavedUrlCommands>,
    connection: u64,
    request_id: u64,
    request: BrowserRequest,
    reply: SyncSender<ResponseEnvelope>,
) -> BrowserDispatchOutcome {
    let Some(saved) = saved_urls else {
        let _ = reply.send(ResponseEnvelope::failure(
            request_id,
            ErrorCode::Unavailable,
            "Saved-link commands are unavailable",
        ));
        return BrowserDispatchOutcome::Rejected;
    };
    match request {
        BrowserRequest::SavedUrlPoll {} => {
            let payload = saved.poll(connection);
            let _ = reply.send(ResponseEnvelope::success(request_id, payload));
            BrowserDispatchOutcome::SavedUrlReplied
        }
        BrowserRequest::SavedUrlReport { action_id, outcome } => {
            match saved.report(connection, action_id, outcome) {
                Ok(completion) => {
                    let _ = reply.send(ResponseEnvelope::success(
                        request_id,
                        ResponsePayload::SavedUrlAcknowledged { action_id, outcome },
                    ));
                    BrowserDispatchOutcome::SavedUrlCompleted { completion }
                }
                Err(error) => {
                    let _ = reply.send(failed_response(request_id, &error));
                    BrowserDispatchOutcome::Rejected
                }
            }
        }
        _ => unreachable!("checked by is_saved_url_request"),
    }
}

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(35);
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);

/// One validated request waiting for the resident's reply.
pub struct BridgeRequest {
    pub connection: u64,
    pub request_id: u64,
    pub origin: Option<String>,
    pub request: BrowserRequest,
    pub reply: SyncSender<ResponseEnvelope>,
}

/// Why one private connection closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeCloseReason {
    /// The browser or host closed normally, or sent a malformed frame.
    Closed,
    /// A request with a different protocol version was refused.
    Incompatible,
}

/// One private connection closed; live tabs bound to it must clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeDisconnect {
    pub connection: u64,
    pub reason: BridgeCloseReason,
}

/// Handle to the private bridge listener.
pub struct BrowserBridge {
    requests: Option<Receiver<BridgeRequest>>,
    disconnects: Option<Receiver<BridgeDisconnect>>,
}

impl BrowserBridge {
    /// Starts on the session's private runtime path; failures stay honest but
    /// do not prevent the launcher from running.
    pub fn start_default() -> Self {
        let started = default_socket_path().and_then(|path| {
            start_server(&path)
                .map(|(requests, disconnects)| (requests, disconnects, path))
                .map_err(|_| ProtocolError::PathUnavailable)
        });
        match started {
            Ok((requests, disconnects, _socket_path)) => Self {
                requests: Some(requests),
                disconnects: Some(disconnects),
            },
            Err(error) => {
                eprintln!("turbo-launcher browser bridge unavailable: {error}");
                Self {
                    requests: None,
                    disconnects: None,
                }
            }
        }
    }

    /// Starts a bridge at an explicit path for contract tests.
    #[cfg(test)]
    pub fn start_at(path: &Path) -> io::Result<Self> {
        let (requests, disconnects) = start_server(path)?;
        Ok(Self {
            requests: Some(requests),
            disconnects: Some(disconnects),
        })
    }

    /// True while this resident owns a listening socket.
    pub fn is_enabled(&self) -> bool {
        self.requests.is_some()
    }

    /// Non-blocking request retrieval for the GTK poll.
    pub fn try_recv(&self) -> Result<Option<BridgeRequest>, ()> {
        let Some(requests) = self.requests.as_ref() else {
            return Ok(None);
        };
        match requests.try_recv() {
            Ok(request) => Ok(Some(request)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(()),
        }
    }

    /// Blocking retrieval used by the contract tests.
    #[cfg(test)]
    pub fn recv_timeout(&self, timeout: Duration) -> Option<BridgeRequest> {
        self.requests.as_ref()?.recv_timeout(timeout).ok()
    }

    /// Non-blocking close notification for the GTK poll.
    pub fn try_recv_disconnect(&self) -> Result<Option<BridgeDisconnect>, ()> {
        let Some(disconnects) = self.disconnects.as_ref() else {
            return Ok(None);
        };
        match disconnects.try_recv() {
            Ok(disconnect) => Ok(Some(disconnect)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(()),
        }
    }

    /// Blocking close notification used by contract tests.
    #[cfg(test)]
    pub fn recv_disconnect_timeout(&self, timeout: Duration) -> Option<BridgeDisconnect> {
        self.disconnects.as_ref()?.recv_timeout(timeout).ok()
    }
}

fn start_server(path: &Path) -> io::Result<(Receiver<BridgeRequest>, Receiver<BridgeDisconnect>)> {
    if let Some(parent) = path.parent() {
        ensure_private_directory(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "refusing to replace a non-socket bridge path",
                ));
            }
            // A live listener belongs to another resident; never steal it.
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another browser bridge is already listening",
                ));
            }
            fs::remove_file(path)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let (sender, receiver) = mpsc::sync_channel(8);
    let (disconnect_sender, disconnect_receiver) = mpsc::sync_channel(64);

    thread::Builder::new()
        .name("turbo-launcher-browser-accept".to_string())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    continue;
                };
                let connection = NEXT_CONNECTION.fetch_add(1, Ordering::SeqCst);
                let sender = sender.clone();
                let disconnect_sender = disconnect_sender.clone();
                let _ = thread::Builder::new()
                    .name(format!("turbo-launcher-browser-{connection}"))
                    .spawn(move || serve_connection(stream, connection, sender, disconnect_sender));
            }
        })?;

    Ok((receiver, disconnect_receiver))
}

fn ensure_private_directory(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn serve_connection(
    mut stream: UnixStream,
    connection: u64,
    requests: SyncSender<BridgeRequest>,
    disconnects: SyncSender<BridgeDisconnect>,
) {
    let _ = stream.set_read_timeout(Some(CONNECTION_IDLE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONNECTION_TIMEOUT));
    let mut incompatible = false;

    loop {
        let frame = match read_frame(&mut stream, MAX_INBOUND_FRAME) {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(crate::browser_protocol::FrameError::TooLarge)
            | Err(crate::browser_protocol::FrameError::Empty) => {
                let _ = write_response(
                    &mut stream,
                    ResponseEnvelope::failure(
                        0,
                        ErrorCode::InvalidRequest,
                        "The browser message frame is invalid",
                    ),
                );
                break;
            }
            Err(_) => break,
        };

        let envelope = match crate::browser_protocol::RequestEnvelope::parse(&frame) {
            Ok(envelope) => envelope,
            Err(error) => {
                if matches!(error, ProtocolError::UnsupportedVersion(_)) {
                    incompatible = true;
                }
                let error_id = serde_json::from_slice::<serde_json::Value>(&frame)
                    .ok()
                    .and_then(|value| value.get("id").and_then(|id| id.as_u64()))
                    .unwrap_or(0);
                let _ = write_response(
                    &mut stream,
                    ResponseEnvelope::failure(
                        error_id,
                        ErrorCode::InvalidRequest,
                        error.to_string(),
                    ),
                );
                break;
            }
        };

        let request_id = envelope.id;
        let (reply, reply_rx) = mpsc::sync_channel(1);
        let incoming = BridgeRequest {
            connection,
            request_id,
            origin: envelope.origin,
            request: envelope.request,
            reply,
        };

        match requests.try_send(incoming) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                let _ = write_response(
                    &mut stream,
                    ResponseEnvelope::failure(
                        request_id,
                        ErrorCode::Busy,
                        "The launcher is busy; try again",
                    ),
                );
                continue;
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                let _ = write_response(
                    &mut stream,
                    ResponseEnvelope::failure(
                        request_id,
                        ErrorCode::Unavailable,
                        "The launcher is not running",
                    ),
                );
                break;
            }
        }

        match reply_rx.recv_timeout(CONNECTION_TIMEOUT) {
            Ok(response) => {
                if write_response(&mut stream, response).is_err() {
                    break;
                }
            }
            Err(_) => {
                let _ = write_response(
                    &mut stream,
                    ResponseEnvelope::failure(
                        request_id,
                        ErrorCode::Internal,
                        "The launcher did not answer in time",
                    ),
                );
                break;
            }
        }
    }
    let _ = disconnects.try_send(BridgeDisconnect {
        connection,
        reason: if incompatible {
            BridgeCloseReason::Incompatible
        } else {
            BridgeCloseReason::Closed
        },
    });
}

fn write_response(stream: &mut UnixStream, response: ResponseEnvelope) -> io::Result<()> {
    let id = response.id;
    let framed = match response.to_frame_bytes() {
        Ok(framed) => framed,
        Err(_) => {
            ResponseEnvelope::failure(id, ErrorCode::Internal, "The browser response is too large")
                .to_frame_bytes()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "response too large"))?
        }
    };
    use std::io::Write;
    stream.write_all(&framed)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_protocol::*;
    use crate::catalog::Catalog;
    use crate::catalog_store::{CatalogStore, CatalogWorker};
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Duration;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "turbo-launcher-bridge-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            ));
            let _ = fs::remove_dir_all(&path);
            let _ = fs::remove_file(&path);
            fs::create_dir_all(&path).expect("test directory");
            Self(path)
        }

        fn path(&self) -> PathBuf {
            self.0.clone()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            let _ = fs::remove_dir_all(&self.0);
            let _ = fs::remove_file(&self.0);
        }
    }

    const ORIGIN: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";

    fn catalog() -> Catalog {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Saved", "https://example.com/a?q=1#f", None)
            .unwrap();
        catalog
    }

    fn request(id: u64, request: BrowserRequest) -> RequestEnvelope {
        RequestEnvelope {
            protocol: PROTOCOL_VERSION,
            id,
            origin: Some(ORIGIN.to_string()),
            request,
        }
    }

    fn send(stream: &mut UnixStream, envelope: &RequestEnvelope) {
        let bytes = envelope.to_bytes().unwrap();
        write_frame(stream, &bytes, MAX_INBOUND_FRAME).unwrap();
    }

    fn read_response(stream: &mut UnixStream) -> ResponseEnvelope {
        let frame = read_frame(stream, MAX_OUTBOUND_FRAME)
            .expect("read response")
            .expect("response frame");
        serde_json::from_slice(&frame).expect("response json")
    }

    fn saved_request(url: &str) -> BrowserRequest {
        BrowserRequest::Save {
            name: "Brave save".to_string(),
            url: url.to_string(),
            icon: None,
        }
    }

    #[test]
    fn status_matches_only_the_exact_canonical_url() {
        let catalog = catalog();
        match translate_request(
            Some(&catalog),
            &BrowserRequest::Status {
                url: "HTTPS://Example.COM/a?q=1#f".to_string(),
            },
        )
        .unwrap()
        {
            BrowserAction::Reply(ResponsePayload::Status { saved, link }) => {
                assert!(saved);
                assert_eq!(link.unwrap().name, "Saved");
            }
            other => panic!("unexpected action: {other:?}"),
        }

        for url in [
            "https://example.com/a?q=1#other",
            "https://example.com/a?q=2#f",
            "https://example.com/a",
        ] {
            match translate_request(
                Some(&catalog),
                &BrowserRequest::Status {
                    url: url.to_string(),
                },
            )
            .unwrap()
            {
                BrowserAction::Reply(ResponsePayload::Status { saved, link }) => {
                    assert!(!saved, "{url}");
                    assert!(link.is_none(), "{url}");
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }
    }

    #[test]
    fn saves_are_deduplicated_by_exact_url_and_translate_to_the_shared_writer() {
        let catalog = catalog();
        match translate_request(
            Some(&catalog),
            &saved_request("https://EXAMPLE.com/a?q=1#f"),
        )
        .unwrap()
        {
            BrowserAction::Reply(ResponsePayload::Saved { created, link }) => {
                assert!(!created);
                assert_eq!(link.name, "Saved");
            }
            other => panic!("unexpected action: {other:?}"),
        }

        match translate_request(
            Some(&catalog),
            &BrowserRequest::Save {
                name: "  New  ".to_string(),
                url: "HTTPS://Example.COM/b?q=1".to_string(),
                icon: None,
            },
        )
        .unwrap()
        {
            BrowserAction::Submit { command, kind } => {
                assert_eq!(
                    command,
                    CatalogCommand::AddLinkWithoutIcon {
                        name: "New".to_string(),
                        url: "https://example.com/b?q=1".to_string(),
                    },
                );
                assert_eq!(
                    kind,
                    MutationKind::Save {
                        created: true,
                        url: "https://example.com/b?q=1".to_string(),
                    },
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let png = vec![1u8, 2, 3];
        match translate_request(
            Some(&catalog),
            &BrowserRequest::Save {
                name: "With bytes".to_string(),
                url: "https://example.com/bytes".to_string(),
                icon: Some(IconInput::Bytes {
                    data: encode_base64(&png),
                }),
            },
        )
        .unwrap()
        {
            BrowserAction::Submit { command, .. } => assert_eq!(
                command,
                CatalogCommand::AddLinkImageBytes {
                    name: "With bytes".to_string(),
                    url: "https://example.com/bytes".to_string(),
                    image_bytes: png,
                },
            ),
            other => panic!("unexpected action: {other:?}"),
        }

        match translate_request(
            Some(&catalog),
            &BrowserRequest::Save {
                name: "With URL".to_string(),
                url: "https://example.com/url".to_string(),
                icon: Some(IconInput::Url {
                    url: "https://example.com/icon.png#fragment".to_string(),
                }),
            },
        )
        .unwrap()
        {
            BrowserAction::FetchIcon { url, target } => {
                assert_eq!(url, "https://example.com/icon.png");
                assert_eq!(
                    target,
                    IconTarget::Save {
                        name: "With URL".to_string(),
                        url: "https://example.com/url".to_string(),
                    },
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn browser_mutations_preserve_hidden_aliases_through_the_shared_writer() {
        let dir = TempDir::new();
        let root = dir.path().join("data");
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let original = "https://example.com/a?q=1#f";
        store
            .apply(CatalogCommand::AddLink {
                name: "Saved".to_string(),
                url: original.to_string(),
                icon_source: None,
                aliases: vec!["marina".to_string()],
            })
            .unwrap();

        let catalog = store.catalog().unwrap().clone();
        let update = BrowserRequest::Update {
            original_url: original.to_string(),
            name: "Renamed".to_string(),
            url: "https://example.com/b?q=2".to_string(),
            icon: None,
        };
        let BrowserAction::Submit { command, .. } =
            translate_request(Some(&catalog), &update).unwrap()
        else {
            panic!("update must become a writer command");
        };
        store.apply(command).unwrap();
        assert_eq!(
            store
                .catalog()
                .unwrap()
                .aliases_for_link("https://example.com/b?q=2"),
            ["marina"],
            "a browser URL rename keeps aliases without protocol fields",
        );

        let delete = BrowserRequest::Delete {
            url: "https://example.com/b?q=2".to_string(),
        };
        let BrowserAction::Submit { command, .. } =
            translate_request(Some(store.catalog().unwrap()), &delete).unwrap()
        else {
            panic!("delete must become a writer command");
        };
        store.apply(command).unwrap();
        assert!(store
            .catalog()
            .unwrap()
            .aliases_for_link("https://example.com/b?q=2")
            .is_empty());

        let save = BrowserRequest::Save {
            name: "Saved again".to_string(),
            url: "https://example.com/b?q=2".to_string(),
            icon: None,
        };
        let BrowserAction::Submit { command, .. } =
            translate_request(Some(store.catalog().unwrap()), &save).unwrap()
        else {
            panic!("save must become a writer command");
        };
        store.apply(command).unwrap();
        assert!(
            store
                .catalog()
                .unwrap()
                .aliases_for_link("https://example.com/b?q=2")
                .is_empty(),
            "a browser re-save starts without aliases",
        );

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert!(catalog
            .aliases_for_link("https://example.com/b?q=2")
            .is_empty());
    }

    #[test]
    fn update_and_delete_target_exact_identities_and_fail_honestly() {
        let catalog = catalog();

        match translate_request(
            Some(&catalog),
            &BrowserRequest::Update {
                original_url: "https://example.com/a?q=1#f".to_string(),
                name: "Renamed".to_string(),
                url: "https://example.com/renamed".to_string(),
                icon: None,
            },
        )
        .unwrap()
        {
            BrowserAction::Submit { command, kind } => {
                assert!(matches!(
                    command,
                    CatalogCommand::UpdateLinkWithoutIcon { .. }
                ));
                assert_eq!(
                    kind,
                    MutationKind::Update {
                        url: "https://example.com/renamed".to_string(),
                    },
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let update = BrowserRequest::Update {
            original_url: "https://example.com/missing".to_string(),
            name: "Missing".to_string(),
            url: "https://example.com/missing".to_string(),
            icon: None,
        };
        assert_eq!(
            translate_request(Some(&catalog), &update).unwrap_err().code,
            ErrorCode::NotFound,
        );

        match translate_request(
            Some(&catalog),
            &BrowserRequest::Delete {
                url: "https://example.com/a?q=1#f".to_string(),
            },
        )
        .unwrap()
        {
            BrowserAction::Submit { command, kind } => {
                assert_eq!(
                    command,
                    CatalogCommand::DeleteLink {
                        url: "https://example.com/a?q=1#f".to_string(),
                    },
                );
                assert!(matches!(kind, MutationKind::Delete { .. }));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let invalid = BrowserRequest::Save {
            name: "A".to_string(),
            url: "file:///tmp/x".to_string(),
            icon: None,
        };
        assert_eq!(
            translate_request(Some(&catalog), &invalid)
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest,
        );
    }

    #[test]
    fn list_is_paginated_within_one_snapshot() {
        let mut catalog = Catalog::empty();
        for index in 0..120 {
            catalog
                .insert_link(
                    &format!("Link {index}"),
                    &format!("https://example.com/{index}"),
                    None,
                )
                .unwrap();
        }
        match translate_request(
            Some(&catalog),
            &BrowserRequest::List {
                offset: 100,
                limit: 50,
            },
        )
        .unwrap()
        {
            BrowserAction::Reply(ResponsePayload::Links {
                links,
                total,
                next_offset,
            }) => {
                assert_eq!(links.len(), 20);
                assert_eq!(total, 120);
                assert_eq!(next_offset, None);
            }
            other => panic!("unexpected action: {other:?}"),
        }

        match translate_request(
            Some(&catalog),
            &BrowserRequest::List {
                offset: 0,
                limit: 50,
            },
        )
        .unwrap()
        {
            BrowserAction::Reply(ResponsePayload::Links {
                links, next_offset, ..
            }) => {
                assert_eq!(links.len(), 50);
                assert_eq!(next_offset, Some(50));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn list_accepts_offsets_beyond_the_former_ceiling_and_refuses_unrepresentable_continuations() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Only", "https://example.com/only", None)
            .unwrap();
        for offset in [100_001u32, u32::MAX] {
            match translate_request(Some(&catalog), &BrowserRequest::List { offset, limit: 50 })
                .unwrap()
            {
                BrowserAction::Reply(ResponsePayload::Links {
                    links,
                    total,
                    next_offset,
                }) => {
                    assert!(links.is_empty(), "offset {offset}");
                    assert_eq!(total, 1);
                    assert_eq!(next_offset, None);
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }

        assert_eq!(checked_next_offset(1, 2).unwrap(), Some(1));
        assert_eq!(checked_next_offset(2, 2).unwrap(), None);
        assert!(checked_next_offset(u32::MAX as usize + 1, u32::MAX as usize + 2).is_err());
    }

    #[test]
    fn committed_replies_follow_the_existing_serialized_writer() {
        let dir = TempDir::new();
        let root = dir.path().join("data");
        let mut store = CatalogStore::new(root.clone());
        store.load().expect("load");

        let action = translate_request(store.catalog(), &saved_request("https://example.com/new"))
            .expect("translate save");
        let BrowserAction::Submit { command, kind } = action else {
            panic!("expected a shared command");
        };
        let applied = store.apply_with_discovery(command).expect("commit");
        let response = committed_response(7, &kind, &applied.catalog);
        assert!(response.ok);
        match response.result.unwrap() {
            ResponsePayload::Saved { created, link } => {
                assert!(created);
                assert_eq!(link.url, "https://example.com/new");
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        let mut reloaded = CatalogStore::new(root);
        let catalog = reloaded.load().expect("reload");
        assert_eq!(catalog.links.len(), 1);
        assert_eq!(catalog.links[0].url, "https://example.com/new");

        match translate_request(Some(&catalog), &saved_request("https://example.com/new")).unwrap()
        {
            BrowserAction::Reply(ResponsePayload::Saved { created, .. }) => assert!(!created),
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn failed_shared_writes_are_reported_and_leave_no_record() {
        let dir = TempDir::new();
        let root = dir.path().join("data");

        // Make the catalog path unwritable after the initial load.
        fs::create_dir_all(&root).unwrap();
        let mut store = CatalogStore::new(root.clone());
        store.load().expect("load");
        fs::remove_dir_all(&root).unwrap();
        fs::write(&root, b"not a directory").unwrap();

        let command = CatalogCommand::AddLink {
            name: "A".to_string(),
            url: "https://example.com/a".to_string(),
            icon_source: None,
            aliases: Vec::new(),
        };
        let error = store.apply_with_discovery(command).unwrap_err();
        assert!(matches!(error, CatalogError::SaveFailed(_)));
        let response = catalog_failure(8, &error);
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, ErrorCode::WriteFailed);
    }

    #[test]
    fn private_socket_serves_typed_requests_and_correlates_commits() {
        let dir = TempDir::new();
        let socket = dir.path().join("private").join("bridge.sock");
        let bridge = BrowserBridge::start_at(&socket).expect("start bridge");

        let mode = fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let parent = fs::metadata(socket.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent, 0o700);

        let client_socket = socket.clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(client_socket).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            send(
                &mut stream,
                &request(11, saved_request("https://example.com/bridge")),
            );
            let saved = read_response(&mut stream);
            send(
                &mut stream,
                &request(
                    12,
                    BrowserRequest::Status {
                        url: "https://example.com/bridge".to_string(),
                    },
                ),
            );
            let status = read_response(&mut stream);
            (saved, status)
        });

        let data = dir.path().join("data");
        let mut store = CatalogStore::new(data.clone());
        store.load().expect("load");
        for _ in 0..2 {
            let incoming = bridge
                .recv_timeout(Duration::from_secs(5))
                .expect("bridge request");
            assert_eq!(incoming.origin.as_deref(), Some(ORIGIN));
            assert!(incoming.request_id > 0);
            let response = match translate_request(store.catalog(), &incoming.request) {
                Ok(BrowserAction::Submit { command, kind }) => {
                    let applied = store.apply_with_discovery(command).expect("commit");
                    committed_response(incoming.request_id, &kind, &applied.catalog)
                }
                Ok(BrowserAction::Reply(payload)) => {
                    ResponseEnvelope::success(incoming.request_id, payload)
                }
                Ok(BrowserAction::FetchIcon { .. }) => panic!("unexpected icon fetch"),
                Err(error) => failed_response(incoming.request_id, &error),
            };
            incoming.reply.send(response).expect("reply");
        }

        let (saved, status) = client.join().expect("client");
        assert!(saved.ok);
        match saved.result.unwrap() {
            ResponsePayload::Saved { created, link } => {
                assert!(created);
                assert_eq!(link.url, "https://example.com/bridge");
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        match status.result.unwrap() {
            ResponsePayload::Status { saved, link } => {
                assert!(saved);
                assert_eq!(link.unwrap().url, "https://example.com/bridge");
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        let mut reloaded = CatalogStore::new(data);
        let catalog = reloaded.load().expect("reload");
        assert_eq!(catalog.links.len(), 1);
    }

    #[test]
    fn malformed_and_oversized_frames_are_refused_without_a_write() {
        let dir = TempDir::new();
        let socket = dir.path().join("bridge.sock");
        let bridge = BrowserBridge::start_at(&socket).expect("start bridge");

        let malformed_socket = socket.clone();
        let malformed = thread::spawn(move || {
            let mut stream = UnixStream::connect(malformed_socket).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            write_frame(&mut stream, b"{}", MAX_INBOUND_FRAME).unwrap();
            let response = read_response(&mut stream);
            assert!(!response.ok);
            assert_eq!(response.error.unwrap().code, ErrorCode::InvalidRequest);
        });

        malformed.join().expect("malformed client");

        let oversized_socket = socket.clone();
        let oversized = thread::spawn(move || {
            let mut stream = UnixStream::connect(oversized_socket).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .write_all(&((MAX_INBOUND_FRAME as u32 + 1).to_le_bytes()))
                .unwrap();
            let response = read_response(&mut stream);
            assert!(!response.ok);
            assert_eq!(response.id, 0);
            assert_eq!(response.error.unwrap().code, ErrorCode::InvalidRequest);
            let mut byte = [0u8; 1];
            assert_eq!(stream.read(&mut byte).unwrap_or(0), 0, "connection closed");
        });
        oversized.join().expect("oversized client");

        // No request from either connection reached the resident handler.
        assert!(bridge.recv_timeout(Duration::from_millis(100)).is_none());
    }

    #[test]
    fn a_regular_file_is_never_replaced_by_the_socket() {
        let dir = TempDir::new();
        let socket = dir.path().join("bridge.sock");
        fs::write(&socket, b"existing").unwrap();
        assert!(BrowserBridge::start_at(&socket).is_err());
        assert_eq!(fs::read(&socket).unwrap(), b"existing");
    }

    fn tab_view(tab_id: i64, window_id: i64, title: &str, url: &str) -> TabView {
        TabView {
            tab_id,
            window_id,
            title: title.to_string(),
            url: url.to_string(),
        }
    }

    fn tab_views(range: std::ops::Range<i64>) -> Vec<TabView> {
        range
            .map(|index| {
                tab_view(
                    index,
                    2,
                    &format!("Tab {index}"),
                    &format!("https://example.com/{index}"),
                )
            })
            .collect()
    }

    fn live_target(live: &LiveTabs, tab_id: i64) -> TabTarget {
        TabTarget {
            generation: live.generation(),
            tab_id,
            window_id: 2,
            url: format!("https://example.com/{tab_id}"),
        }
    }

    #[test]
    fn live_tabs_stay_hidden_until_an_opted_in_complete_snapshot() {
        let mut live = LiveTabs::default();
        assert_eq!(live.status(), LiveTabsStatus::Off);
        assert!(live.active_tabs().is_empty());

        assert!(live
            .accept_snapshot(1, 0, 0, 1, true, tab_views(1..2))
            .is_err());
        assert!(live.active_tabs().is_empty());

        live.accept_snapshot(1, 5, 0, 2, false, tab_views(1..2))
            .expect("first bounded page");
        assert_eq!(live.status(), LiveTabsStatus::Collecting);
        assert!(
            live.active_tabs().is_empty(),
            "no metadata may be visible before the complete snapshot"
        );

        live.accept_snapshot(1, 5, 1, 2, true, tab_views(2..3))
            .expect("final page");
        assert_eq!(live.status(), LiveTabsStatus::Active);
        assert_eq!(live.active_tabs().len(), 2);
    }

    #[test]
    fn live_tab_snapshots_are_chunked_without_a_searchable_cap() {
        let mut live = LiveTabs::default();
        live.accept_snapshot(1, 1, 0, 520, false, tab_views(1..251))
            .expect("page one");
        live.accept_snapshot(1, 1, 1, 520, false, tab_views(251..501))
            .expect("page two");
        assert!(live.active_tabs().is_empty());
        live.accept_snapshot(1, 1, 2, 520, true, tab_views(501..521))
            .expect("page three");
        assert_eq!(live.active_tabs().len(), 520);

        let overfull: Vec<TabView> = tab_views(1..252);
        assert!(live.accept_snapshot(2, 2, 0, 251, true, overfull).is_err());
        assert!(
            live.active_tabs().is_empty(),
            "a new generation clears first"
        );
    }

    #[test]
    fn revocation_and_disconnect_clear_metadata_and_reject_old_snapshots() {
        let mut live = LiveTabs::default();
        live.accept_snapshot(4, 7, 0, 1, true, tab_views(1..2))
            .expect("snapshot");
        assert_eq!(live.status(), LiveTabsStatus::Active);
        let action = live
            .queue_action(TabActionKind::Switch, live_target(&live, 1))
            .expect("queued action");

        assert!(!live.disconnected(3), "another connection is unaffected");
        assert!(live.disconnected(4));
        assert_eq!(live.status(), LiveTabsStatus::Disconnected);
        assert!(live.active_tabs().is_empty());
        assert_eq!(
            live.poll(7),
            ResponsePayload::TabsIdle {
                active: false,
                generation: 7,
            }
        );
        assert_eq!(
            live.report_action(7, action, TabActionOutcome::Switched)
                .expect_err("no pending action survives disconnect")
                .code,
            ErrorCode::InvalidRequest,
        );
        assert!(
            live.accept_snapshot(5, 7, 0, 1, true, tab_views(1..2))
                .is_err(),
            "a reconnect needs a fresh generation"
        );
        assert!(live.active_tabs().is_empty());

        live.accept_snapshot(5, 8, 0, 1, true, tab_views(1..2))
            .expect("fresh generation after reconnect");
        assert_eq!(live.active_tabs().len(), 1);

        live.clear(8, true).expect("revocation");
        assert_eq!(live.status(), LiveTabsStatus::Revoked);
        assert!(live.active_tabs().is_empty());
        assert!(live
            .accept_snapshot(5, 8, 0, 1, true, tab_views(1..2))
            .is_err());
        assert!(live.active_tabs().is_empty());
    }

    #[test]
    fn only_the_exact_current_tab_queues_an_action() {
        let mut live = LiveTabs::default();
        assert_eq!(
            live.queue_action(
                TabActionKind::Switch,
                TabTarget {
                    generation: 1,
                    tab_id: 1,
                    window_id: 2,
                    url: "https://example.com/1".to_string(),
                }
            )
            .unwrap_err(),
            LiveTabActionError::Unavailable,
        );

        live.accept_snapshot(1, 5, 0, 2, true, tab_views(1..3))
            .expect("snapshot");
        assert_eq!(
            live.queue_action(
                TabActionKind::Switch,
                TabTarget {
                    generation: 4,
                    tab_id: 1,
                    window_id: 2,
                    url: "https://example.com/1".to_string(),
                }
            )
            .unwrap_err(),
            LiveTabActionError::Stale,
        );
        for target in [
            TabTarget {
                generation: 5,
                tab_id: 99,
                window_id: 2,
                url: "https://example.com/1".to_string(),
            },
            TabTarget {
                generation: 5,
                tab_id: 1,
                window_id: 3,
                url: "https://example.com/1".to_string(),
            },
            TabTarget {
                generation: 5,
                tab_id: 1,
                window_id: 2,
                url: "https://example.com/changed".to_string(),
            },
        ] {
            assert_eq!(
                live.queue_action(TabActionKind::Switch, target)
                    .unwrap_err(),
                LiveTabActionError::Stale,
            );
        }

        let first = live
            .queue_action(TabActionKind::Switch, live_target(&live, 1))
            .expect("first action");
        assert_eq!(
            live.queue_action(TabActionKind::NewTab, live_target(&live, 2))
                .unwrap_err(),
            LiveTabActionError::Busy,
        );
        assert_eq!(
            live.poll(5),
            ResponsePayload::TabAction {
                action_id: first,
                action: TabActionKind::Switch,
                tab_id: 1,
                window_id: 2,
                url: "https://example.com/1".to_string(),
            }
        );
        assert_eq!(
            live.poll(5),
            ResponsePayload::TabsIdle {
                active: true,
                generation: 5,
            },
            "one action is delivered once"
        );
    }

    #[test]
    fn switch_and_new_tab_are_distinct_and_stale_reports_drop_the_tab() {
        let mut live = LiveTabs::default();
        live.accept_snapshot(1, 5, 0, 2, true, tab_views(1..3))
            .expect("snapshot");

        let switch = live
            .queue_action(TabActionKind::Switch, live_target(&live, 1))
            .expect("switch");
        assert!(matches!(
            live.poll(5),
            ResponsePayload::TabAction {
                action: TabActionKind::Switch,
                ..
            }
        ));
        let completion = live
            .report_action(5, switch, TabActionOutcome::Switched)
            .expect("switch report");
        assert_eq!(completion.outcome, TabActionOutcome::Switched);
        assert_eq!(completion.kind, TabActionKind::Switch);

        let new_tab = live
            .queue_action(TabActionKind::NewTab, live_target(&live, 2))
            .expect("new tab");
        assert!(matches!(
            live.poll(5),
            ResponsePayload::TabAction {
                action: TabActionKind::NewTab,
                ..
            }
        ));
        let completion = live
            .report_action(5, new_tab, TabActionOutcome::Stale)
            .expect("stale report");
        assert_eq!(completion.outcome, TabActionOutcome::Stale);
        assert_eq!(completion.kind, TabActionKind::NewTab);
        assert!(
            !live.active_tabs().iter().any(|tab| tab.tab_id == 2),
            "a confirmed stale target disappears immediately"
        );

        assert!(live
            .report_action(5, new_tab, TabActionOutcome::Opened)
            .is_err());
    }

    #[test]
    fn only_a_fresh_new_tab_open_exposes_the_exact_counted_target() {
        let mut live = LiveTabs::default();
        live.accept_snapshot(1, 5, 0, 2, true, tab_views(1..3))
            .expect("snapshot");

        let switch = live
            .queue_action(TabActionKind::Switch, live_target(&live, 1))
            .expect("switch");
        let completion = live
            .report_action(5, switch, TabActionOutcome::Switched)
            .expect("switch report");
        assert_eq!(completion.opened_new_tab_url(), None);

        let failed = live
            .queue_action(TabActionKind::NewTab, live_target(&live, 1))
            .expect("new tab");
        let completion = live
            .report_action(5, failed, TabActionOutcome::Failed)
            .expect("failed report");
        assert_eq!(completion.opened_new_tab_url(), None);

        let stale = live
            .queue_action(TabActionKind::NewTab, live_target(&live, 2))
            .expect("new tab");
        let completion = live
            .report_action(5, stale, TabActionOutcome::Stale)
            .expect("stale report");
        assert_eq!(completion.opened_new_tab_url(), None);

        let opened = live
            .queue_action(TabActionKind::NewTab, live_target(&live, 1))
            .expect("new tab");
        let completion = live
            .report_action(5, opened, TabActionOutcome::Opened)
            .expect("opened report");
        assert_eq!(
            completion.opened_new_tab_url(),
            Some("https://example.com/1"),
        );
        assert_eq!(completion.target.tab_id, 1);
        assert!(
            live.report_action(5, opened, TabActionOutcome::Opened)
                .is_err(),
            "a duplicate report never counts twice",
        );
    }

    #[test]
    fn saved_url_enter_routes_the_ready_snapshot_and_never_falls_back_on_stale_choice() {
        use crate::results::{
            chooser_items, plan_saved_url_enter, saved_url_choices, EntryAction, Navigator,
            SavedUrlConnection, SavedUrlEnter, SelectionKey, TabEntryInput,
        };

        let mut live = LiveTabs::default();
        let mut saved_urls = SavedUrlCommands::default();
        let mut relay = BrowserMutationRelay::default();

        let (reply, replies) = mpsc::sync_channel(1);
        let incoming = BridgeRequest {
            connection: 9,
            request_id: 1,
            origin: Some(ORIGIN.to_string()),
            request: BrowserRequest::TabsSnapshot {
                generation: 3,
                sequence: 0,
                total: 3,
                final_page: true,
                tabs: vec![
                    tab_view(1, 7, "Docs", "https://example.com/app/docs"),
                    tab_view(2, 8, "Project", "https://example.com/app/project"),
                    tab_view(3, 7, "Mail", "https://example.com/mail"),
                ],
            },
            reply,
        };
        assert!(matches!(
            relay.dispatch(
                None,
                Some(&mut live),
                Some(&mut saved_urls),
                incoming,
                |_| { panic!("lifecycle requests never write the catalog") }
            ),
            BrowserDispatchOutcome::LiveTabReplied
        ));
        assert!(replies.recv().expect("snapshot reply").ok);
        assert_eq!(live.status(), LiveTabsStatus::Active);

        let (reply, replies) = mpsc::sync_channel(1);
        let incoming = BridgeRequest {
            connection: 9,
            request_id: 2,
            origin: Some(ORIGIN.to_string()),
            request: BrowserRequest::SavedUrlPoll {},
            reply,
        };
        assert!(matches!(
            relay.dispatch(
                None,
                Some(&mut live),
                Some(&mut saved_urls),
                incoming,
                |_| { panic!("lifecycle requests never write the catalog") }
            ),
            BrowserDispatchOutcome::SavedUrlReplied
        ));
        assert!(replies.recv().expect("poll reply").ok);
        assert!(saved_urls.is_connected());

        let inputs = |live: &LiveTabs| -> Vec<TabEntryInput> {
            live.active_tabs()
                .iter()
                .map(|tab| TabEntryInput {
                    generation: live.generation(),
                    tab_id: tab.tab_id,
                    window_id: tab.window_id,
                    title: tab.title.clone(),
                    url: tab.url.clone(),
                    domain: "example.com".to_string(),
                    saved_name: None,
                    saved_aliases: Vec::new(),
                })
                .collect()
        };
        let current = inputs(&live);

        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/app",
                SavedUrlConnection::Connected,
                true,
                &current,
            ),
            SavedUrlEnter::Choose,
        );
        let items = chooser_items(saved_url_choices("https://example.com/app", &current));
        let mut navigator = Navigator::default();
        assert_eq!(navigator.reconcile(&items), Some(0));
        navigator.select(SelectionKey::Entry("tab:3:2".to_string()));
        assert_eq!(navigator.reconcile_existing(&items), Some(1));

        let one = match plan_saved_url_enter(
            "https://example.com/app/docs",
            SavedUrlConnection::Connected,
            true,
            &current,
        ) {
            SavedUrlEnter::Switch(target) => target,
            other => panic!("expected one exact switch, got {other:?}"),
        };
        assert_eq!(
            one,
            TabTarget {
                generation: 3,
                tab_id: 1,
                window_id: 7,
                url: "https://example.com/app/docs".to_string(),
            }
        );
        let action_id = live
            .queue_action(TabActionKind::Switch, one.clone())
            .expect("exact switch");
        assert!(matches!(
            live.poll(3),
            ResponsePayload::TabAction {
                action: TabActionKind::Switch,
                tab_id: 1,
                ..
            }
        ));

        let (reply, replies) = mpsc::sync_channel(1);
        let incoming = BridgeRequest {
            connection: 9,
            request_id: 3,
            origin: Some(ORIGIN.to_string()),
            request: BrowserRequest::TabActionReport {
                generation: 3,
                action_id,
                outcome: TabActionOutcome::Switched,
            },
            reply,
        };
        let result = match relay.dispatch(
            None,
            Some(&mut live),
            Some(&mut saved_urls),
            incoming,
            |_| panic!("lifecycle requests never write the catalog"),
        ) {
            BrowserDispatchOutcome::TabActionCompleted {
                kind,
                outcome,
                target,
            } => TabActionReportResult {
                kind,
                outcome,
                target,
            },
            other => panic!("unexpected report outcome: {other:?}"),
        };
        assert!(replies.recv().expect("report reply").ok);
        assert_eq!(result.kind, TabActionKind::Switch);
        assert_eq!(result.outcome, TabActionOutcome::Switched);
        assert_eq!(
            result.opened_new_tab_url(),
            None,
            "a switch never counts as an opening",
        );
        assert!(
            live.report_action(3, action_id, TabActionOutcome::Switched)
                .is_err(),
            "a duplicate switch report never counts twice",
        );

        // A newer opted-in snapshot replaces the old metadata exactly.
        let (reply, replies) = mpsc::sync_channel(1);
        let incoming = BridgeRequest {
            connection: 9,
            request_id: 4,
            origin: Some(ORIGIN.to_string()),
            request: BrowserRequest::TabsSnapshot {
                generation: 4,
                sequence: 0,
                total: 1,
                final_page: true,
                tabs: vec![tab_view(
                    1,
                    7,
                    "Docs",
                    "https://example.com/app/docs?moved=1",
                )],
            },
            reply,
        };
        assert!(matches!(
            relay.dispatch(
                None,
                Some(&mut live),
                Some(&mut saved_urls),
                incoming,
                |_| { panic!("lifecycle requests never write the catalog") }
            ),
            BrowserDispatchOutcome::LiveTabReplied
        ));
        assert!(replies.recv().expect("snapshot reply").ok);
        let refreshed = inputs(&live);
        let refreshed_choices = saved_url_choices("https://example.com/app", &refreshed);
        assert_eq!(refreshed_choices.len(), 1);
        assert_eq!(
            refreshed_choices[0].action,
            EntryAction::ActivateTab(TabTarget {
                generation: 4,
                tab_id: 1,
                window_id: 7,
                url: "https://example.com/app/docs?moved=1".to_string(),
            }),
        );

        // The previously selected exact target is stale; it is refused and
        // nothing else is dispatched on its behalf.
        assert_eq!(
            live.queue_action(TabActionKind::Switch, one).unwrap_err(),
            LiveTabActionError::Stale,
        );
        assert_eq!(
            live.poll(4),
            ResponsePayload::TabsIdle {
                active: true,
                generation: 4,
            },
        );

        // A vanished chooser row is not replaced by the surviving row.
        let after = chooser_items(refreshed_choices);
        assert_eq!(navigator.reconcile_existing(&after), None);
        assert_eq!(navigator.selected(), None);

        assert_eq!(
            plan_saved_url_enter(
                "https://example.com/missing",
                SavedUrlConnection::Connected,
                true,
                &refreshed,
            ),
            SavedUrlEnter::OpenSavedUrl,
            "a ready zero-match inventory uses the explicit T1 opening path",
        );
    }

    #[test]
    fn a_new_connection_generation_replaces_old_metadata() {
        let mut live = LiveTabs::default();
        live.accept_snapshot(4, 9, 0, 1, true, tab_views(1..2))
            .expect("first connection");
        live.accept_snapshot(5, 10, 0, 1, true, tab_views(10..11))
            .expect("fresh connection generation");
        assert_eq!(live.generation(), 10);
        assert_eq!(live.active_tabs()[0].tab_id, 10);
        assert!(
            !live.disconnected(4),
            "the old connection cannot clear the current snapshot"
        );
        assert_eq!(live.active_tabs()[0].tab_id, 10);
        assert!(live.disconnected(5));
        assert!(live.active_tabs().is_empty());
    }

    #[test]
    fn a_same_generation_snapshot_replaces_rows_and_refuses_stale_choices() {
        let mut live = LiveTabs::default();
        live.accept_snapshot(
            4,
            9,
            0,
            3,
            true,
            vec![
                tab_view(1, 7, "Docs", "https://example.com/app/docs"),
                tab_view(2, 8, "Project", "https://example.com/app/project"),
                tab_view(3, 7, "Mail", "https://example.com/mail"),
            ],
        )
        .expect("initial snapshot");
        assert_eq!(live.status(), LiveTabsStatus::Active);
        assert_eq!(live.generation(), 9);

        // A refresh reuses the session generation. Its first page stays
        // invisible until the final page completes the replacement.
        live.accept_snapshot(
            4,
            9,
            0,
            3,
            false,
            vec![
                tab_view(1, 7, "Docs v2", "https://example.com/app/docs?moved=1"),
                tab_view(3, 7, "Mail", "https://example.com/mail"),
            ],
        )
        .expect("refresh first page");
        assert_eq!(live.status(), LiveTabsStatus::Collecting);
        assert_eq!(live.generation(), 9, "the session generation is unchanged");
        assert_eq!(
            live.active_tabs().len(),
            3,
            "a partial page never replaces the visible list",
        );
        assert_eq!(
            live.queue_action(
                TabActionKind::Switch,
                TabTarget {
                    generation: 9,
                    tab_id: 2,
                    window_id: 8,
                    url: "https://example.com/app/project".to_string(),
                },
            )
            .unwrap_err(),
            LiveTabActionError::Unavailable,
            "a refresh in progress accepts no choice",
        );

        live.accept_snapshot(
            4,
            9,
            1,
            3,
            true,
            vec![tab_view(4, 7, "New", "https://example.com/new")],
        )
        .expect("refresh final page");
        assert_eq!(live.status(), LiveTabsStatus::Active);
        assert_eq!(live.generation(), 9);
        let rows = live.active_tabs();
        assert_eq!(
            rows.iter().map(|tab| tab.tab_id).collect::<Vec<_>>(),
            vec![1, 3, 4],
            "the complete snapshot replaces the old rows exactly",
        );
        assert_eq!(rows[0].title, "Docs v2");
        assert_eq!(rows[0].url, "https://example.com/app/docs?moved=1");

        // A choice made against the replaced rows is refused, while the exact
        // current row still queues normally.
        assert_eq!(
            live.queue_action(
                TabActionKind::Switch,
                TabTarget {
                    generation: 9,
                    tab_id: 2,
                    window_id: 8,
                    url: "https://example.com/app/project".to_string(),
                },
            )
            .unwrap_err(),
            LiveTabActionError::Stale,
        );
        assert_eq!(
            live.queue_action(
                TabActionKind::Switch,
                TabTarget {
                    generation: 9,
                    tab_id: 1,
                    window_id: 7,
                    url: "https://example.com/app/docs".to_string(),
                },
            )
            .unwrap_err(),
            LiveTabActionError::Stale,
            "the previous URL for a surviving tab is also stale",
        );
        let action = live
            .queue_action(
                TabActionKind::Switch,
                TabTarget {
                    generation: 9,
                    tab_id: 1,
                    window_id: 7,
                    url: "https://example.com/app/docs?moved=1".to_string(),
                },
            )
            .expect("the exact current row queues");
        assert!(matches!(
            live.poll(9),
            ResponsePayload::TabAction {
                action_id,
                action: TabActionKind::Switch,
                tab_id: 1,
                ..
            } if action_id == action
        ));
    }

    #[test]
    fn favicon_batches_require_the_current_revision_and_exact_identity() {
        let mut live = LiveTabs::default();
        live.accept_snapshot(1, 9, 0, 2, true, tab_views(1..3))
            .expect("initial snapshot");
        let revision = live.revision();
        assert!(revision > 0, "a completed snapshot has a revision");

        let icon = |tab_id: i64| FaviconView {
            tab_id,
            window_id: 2,
            url: format!("https://example.com/{tab_id}"),
            data: crate::browser_protocol::encode_base64(&[1, 2, 3]),
        };

        let jobs = live
            .accept_favicons(1, 9, revision, vec![icon(1)])
            .expect("the exact current batch is accepted");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].bytes, vec![1, 2, 3]);
        assert!(live.favicon_target_current(9, revision, 1, 2, "https://example.com/1"));
        assert!(!live.favicon_target_current(9, revision, 1, 2, "https://example.com/1?changed"));
        assert!(!live.favicon_target_current(10, revision, 1, 2, "https://example.com/1"));
        assert!(!live.favicon_target_current(9, revision + 1, 1, 2, "https://example.com/1"));

        assert!(
            live.accept_favicons(2, 9, revision, vec![icon(1)]).is_err(),
            "another connection cannot deliver an icon",
        );
        assert!(
            live.accept_favicons(1, 10, revision, vec![icon(1)])
                .is_err(),
            "another generation cannot deliver an icon",
        );
        assert!(
            live.accept_favicons(1, 9, revision + 1, vec![icon(1)])
                .is_err(),
            "another revision cannot deliver an icon",
        );

        let stale = live
            .accept_favicons(1, 9, revision, vec![icon(3)])
            .expect("a stale identity is skipped, not accepted");
        assert!(stale.is_empty());

        live.accept_snapshot(1, 9, 0, 1, true, tab_views(1..2))
            .expect("same-generation replacement snapshot");
        assert_ne!(
            live.revision(),
            revision,
            "a new snapshot is a new revision"
        );
        assert!(
            live.accept_favicons(1, 9, revision, vec![icon(1)]).is_err(),
            "the old revision can no longer change the row",
        );
        assert!(!live.favicon_target_current(9, revision, 1, 2, "https://example.com/1"));
        assert!(live.favicon_target_current(9, live.revision(), 1, 2, "https://example.com/1"));
    }

    #[test]
    fn live_tab_contract_flows_through_the_private_socket() {
        let dir = TempDir::new();
        let socket = dir.path().join("bridge.sock");
        let bridge = BrowserBridge::start_at(&socket).expect("start bridge");
        let mut live = LiveTabs::default();
        let mut relay = BrowserMutationRelay::default();

        let snapshot = request(
            21,
            BrowserRequest::TabsSnapshot {
                generation: 3,
                sequence: 0,
                total: 200,
                final_page: true,
                tabs: (1..=200)
                    .map(|index| {
                        tab_view(
                            index,
                            2,
                            &format!("Tab {index:03}"),
                            &format!("https://example.com/{index:03}"),
                        )
                    })
                    .collect(),
            },
        );
        let client_socket = socket.clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(client_socket).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut responses = Vec::new();
            send(&mut stream, &snapshot);
            responses.push(read_response(&mut stream));
            send(
                &mut stream,
                &request(
                    22,
                    BrowserRequest::TabsFavicons {
                        generation: 3,
                        revision: 1,
                        favicons: vec![FaviconView {
                            tab_id: 1,
                            window_id: 2,
                            url: "https://example.com/001".to_string(),
                            data: crate::browser_protocol::encode_base64(&[9, 9, 9]),
                        }],
                    },
                ),
            );
            responses.push(read_response(&mut stream));
            send(
                &mut stream,
                &request(23, BrowserRequest::TabsPoll { generation: 3 }),
            );
            responses.push(read_response(&mut stream));
            send(
                &mut stream,
                &request(
                    24,
                    BrowserRequest::TabActionReport {
                        generation: 3,
                        action_id: 1,
                        outcome: TabActionOutcome::Switched,
                    },
                ),
            );
            responses.push(read_response(&mut stream));
            send(
                &mut stream,
                &request(
                    25,
                    BrowserRequest::TabsClear {
                        generation: 3,
                        revoked: true,
                    },
                ),
            );
            responses.push(read_response(&mut stream));
            responses
        });

        let incoming = bridge
            .recv_timeout(Duration::from_secs(5))
            .expect("snapshot");
        let outcome = relay.dispatch(Some(&catalog()), Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        assert!(matches!(outcome, BrowserDispatchOutcome::LiveTabReplied));
        assert_eq!(live.status(), LiveTabsStatus::Active);
        assert_eq!(live.active_tabs().len(), 200);

        let incoming = bridge
            .recv_timeout(Duration::from_secs(5))
            .expect("favicon batch");
        let outcome = relay.dispatch(Some(&catalog()), Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        match outcome {
            BrowserDispatchOutcome::FaviconsAccepted {
                generation,
                revision,
                jobs,
            } => {
                assert_eq!(generation, 3);
                assert_eq!(revision, live.revision());
                assert_eq!(jobs.len(), 1);
                assert_eq!(jobs[0].tab_id, 1);
                assert!(live.favicon_target_current(3, revision, 1, 2, "https://example.com/001"));
            }
            other => panic!("unexpected favicon outcome: {other:?}"),
        }

        let incoming = bridge.recv_timeout(Duration::from_secs(5)).expect("poll");
        let target = live_target(&live, 200);
        live.queue_action(TabActionKind::Switch, target)
            .expect("queue from the palette path");
        let outcome = relay.dispatch(None, Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        assert!(matches!(outcome, BrowserDispatchOutcome::LiveTabReplied));

        let incoming = bridge.recv_timeout(Duration::from_secs(5)).expect("report");
        let outcome = relay.dispatch(None, Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        match outcome {
            BrowserDispatchOutcome::TabActionCompleted {
                kind,
                outcome,
                target: _,
            } => {
                assert_eq!(kind, TabActionKind::Switch);
                assert_eq!(outcome, TabActionOutcome::Switched);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }

        let incoming = bridge.recv_timeout(Duration::from_secs(5)).expect("clear");
        let outcome = relay.dispatch(None, Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        assert!(matches!(outcome, BrowserDispatchOutcome::LiveTabReplied));
        assert_eq!(live.status(), LiveTabsStatus::Revoked);

        let responses = client.join().expect("client");
        assert!(responses.iter().all(|response| response.ok));
        assert_eq!(
            responses[0].result.as_ref(),
            Some(&ResponsePayload::TabsAccepted {
                generation: 3,
                total: 200,
                revision: 1,
            })
        );
        assert_eq!(
            responses[1].result.as_ref(),
            Some(&ResponsePayload::FaviconsAccepted { accepted: 1 })
        );
        assert!(matches!(
            responses[2].result.as_ref(),
            Some(ResponsePayload::TabAction {
                action: TabActionKind::Switch,
                tab_id: 200,
                ..
            })
        ));
        assert!(matches!(
            responses[3].result.as_ref(),
            Some(ResponsePayload::TabActionAcknowledged {
                outcome: TabActionOutcome::Switched,
                ..
            })
        ));
        assert_eq!(
            responses[4].result.as_ref(),
            Some(&ResponsePayload::TabsCleared {
                generation: 3,
                revoked: true,
            })
        );
    }

    #[test]
    fn saved_url_commands_work_without_metadata_and_deliver_once() {
        let mut commands = SavedUrlCommands::default();
        let live = LiveTabs::default();
        assert_eq!(live.status(), LiveTabsStatus::Off);
        assert!(!commands.is_ready());
        assert_eq!(
            commands
                .queue("https://example.com/saved".to_string())
                .unwrap_err(),
            SavedUrlOpenError::Disconnected,
            "no worker connection means the caller may fall back",
        );

        assert_eq!(commands.poll(4), ResponsePayload::SavedUrlIdle);
        assert!(commands.is_ready());
        let action_id = commands
            .queue("https://example.com/saved".to_string())
            .expect("metadata permission is irrelevant to the command path");
        assert_eq!(
            commands
                .queue("https://example.com/other".to_string())
                .unwrap_err(),
            SavedUrlOpenError::Busy,
        );
        assert_eq!(
            commands.poll(4),
            ResponsePayload::SavedUrlAction {
                action_id,
                url: "https://example.com/saved".to_string(),
            },
        );
        assert_eq!(
            commands.poll(4),
            ResponsePayload::SavedUrlIdle,
            "one pending opening is delivered exactly once",
        );
        assert_eq!(
            commands
                .report(4, action_id, SavedUrlOutcome::Opened)
                .expect("matching report"),
            SavedUrlCompletion::Opened {
                url: "https://example.com/saved".to_string(),
            },
        );
        assert!(
            commands
                .report(4, action_id, SavedUrlOutcome::Opened)
                .is_err(),
            "a duplicate report never counts twice",
        );
        assert!(commands.is_ready(), "the installed worker stays connected");
    }

    #[test]
    fn saved_url_commands_fall_back_only_before_delivery() {
        let mut commands = SavedUrlCommands::default();
        commands.poll(1);
        commands
            .queue("https://example.com/a".to_string())
            .expect("queued");
        assert_eq!(
            commands.disconnected(1, false),
            Some(SavedUrlCompletion::Disconnected {
                url: "https://example.com/a".to_string(),
            }),
            "an undelivered command may use the ordinary opening",
        );
        assert!(!commands.is_ready());
        assert_eq!(
            commands
                .queue("https://example.com/a".to_string())
                .unwrap_err(),
            SavedUrlOpenError::Disconnected,
        );

        commands.poll(2);
        let action_id = commands
            .queue("https://example.com/b".to_string())
            .expect("queued");
        assert_eq!(
            commands.poll(2),
            ResponsePayload::SavedUrlAction {
                action_id,
                url: "https://example.com/b".to_string(),
            },
        );
        assert_eq!(
            commands.disconnected(2, false),
            Some(SavedUrlCompletion::Uncertain {
                url: "https://example.com/b".to_string(),
            }),
            "after delivery an unknown outcome must never be retried",
        );
        assert!(commands
            .report(2, action_id, SavedUrlOutcome::Opened)
            .is_err());
    }

    #[test]
    fn saved_url_commands_fail_closed_for_incompatible_or_busy_workers() {
        let mut commands = SavedUrlCommands::default();
        commands.poll(3);
        assert!(commands.disconnected(3, true).is_none());
        assert!(!commands.is_ready());
        assert!(commands.is_incompatible());
        assert_eq!(
            commands
                .queue("https://example.com/a".to_string())
                .unwrap_err(),
            SavedUrlOpenError::Incompatible,
            "a known incompatible worker is not treated as disconnected",
        );

        assert_eq!(commands.poll(4), ResponsePayload::SavedUrlIdle);
        assert!(commands.is_ready());
        assert!(!commands.is_incompatible(), "a compatible poll recovers");
    }

    #[test]
    fn saved_url_contract_flows_through_the_private_socket_without_metadata() {
        let dir = TempDir::new();
        let socket = dir.path().join("bridge.sock");
        let bridge = BrowserBridge::start_at(&socket).expect("start bridge");
        let mut live = LiveTabs::default();
        let mut saved_urls = SavedUrlCommands::default();
        let mut relay = BrowserMutationRelay::default();

        let client_socket = socket.clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(client_socket).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut responses = Vec::new();
            send(&mut stream, &request(30, BrowserRequest::SavedUrlPoll {}));
            responses.push(read_response(&mut stream));
            send(&mut stream, &request(31, BrowserRequest::SavedUrlPoll {}));
            responses.push(read_response(&mut stream));
            send(
                &mut stream,
                &request(
                    32,
                    BrowserRequest::SavedUrlReport {
                        action_id: 1,
                        outcome: SavedUrlOutcome::Opened,
                    },
                ),
            );
            responses.push(read_response(&mut stream));
            responses
        });

        let incoming = bridge
            .recv_timeout(Duration::from_secs(5))
            .expect("first command poll");
        let outcome = relay.dispatch(
            None,
            Some(&mut live),
            Some(&mut saved_urls),
            incoming,
            |_| panic!("saved-url opens never write the catalog"),
        );
        assert!(matches!(outcome, BrowserDispatchOutcome::SavedUrlReplied));
        assert!(saved_urls.is_ready());
        assert_eq!(live.status(), LiveTabsStatus::Off);

        saved_urls
            .queue("https://example.com/saved".to_string())
            .expect("queue without metadata");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(5))
            .expect("command poll with pending work");
        let outcome = relay.dispatch(
            None,
            Some(&mut live),
            Some(&mut saved_urls),
            incoming,
            |_| panic!("saved-url opens never write the catalog"),
        );
        assert!(matches!(outcome, BrowserDispatchOutcome::SavedUrlReplied));

        let incoming = bridge
            .recv_timeout(Duration::from_secs(5))
            .expect("command report");
        let outcome = relay.dispatch(
            None,
            Some(&mut live),
            Some(&mut saved_urls),
            incoming,
            |_| panic!("saved-url opens never write the catalog"),
        );
        match outcome {
            BrowserDispatchOutcome::SavedUrlCompleted { completion } => assert_eq!(
                completion,
                SavedUrlCompletion::Opened {
                    url: "https://example.com/saved".to_string(),
                },
            ),
            other => panic!("unexpected outcome: {other:?}"),
        }

        let responses = client.join().expect("client");
        assert_eq!(responses[0].result, Some(ResponsePayload::SavedUrlIdle));
        assert_eq!(
            responses[1].result,
            Some(ResponsePayload::SavedUrlAction {
                action_id: 1,
                url: "https://example.com/saved".to_string(),
            })
        );
        assert_eq!(
            responses[2].result,
            Some(ResponsePayload::SavedUrlAcknowledged {
                action_id: 1,
                outcome: SavedUrlOutcome::Opened,
            })
        );
    }

    #[test]
    fn incompatible_protocols_close_the_connection_with_a_typed_reason() {
        let dir = TempDir::new();
        let socket = dir.path().join("bridge.sock");
        let bridge = BrowserBridge::start_at(&socket).expect("start bridge");

        let client_socket = socket.clone();
        let client = thread::spawn(move || {
            let mut stream = UnixStream::connect(client_socket).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            write_frame(
                &mut stream,
                br#"{"protocol":1,"id":1,"request":{"type":"saved_url_poll"}}"#,
                MAX_INBOUND_FRAME,
            )
            .unwrap();
            read_response(&mut stream)
        });

        let response = client.join().expect("client");
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, ErrorCode::InvalidRequest);
        let disconnect = bridge
            .recv_disconnect_timeout(Duration::from_secs(5))
            .expect("typed disconnect");
        assert_eq!(disconnect.reason, BridgeCloseReason::Incompatible);
        assert!(
            bridge.recv_timeout(Duration::from_millis(100)).is_none(),
            "an incompatible command never reaches the resident"
        );
    }

    fn wait_for_event<F>(worker: &CatalogWorker, mut matches: F) -> CatalogEvent
    where
        F: FnMut(&CatalogEvent) -> bool,
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match worker.poll_result() {
                Ok(Some(event)) if matches(&event) => return event,
                Ok(Some(_)) => continue,
                Ok(None) => {}
                Err(()) => panic!("the real catalog worker stopped"),
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the catalog worker",
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    struct RestoreRootMode(PathBuf);

    impl Drop for RestoreRootMode {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }

    /// Explicit gate: run after `cargo build --locked --release` with
    /// `TURBO_LAUNCHER_NATIVE_HOST` pointing at the compiled host binary.
    #[test]
    #[ignore = "requires the compiled release host; run explicitly after the release build"]
    fn release_host_frames_commit_and_fail_through_the_shared_writer_seam() {
        let host = std::env::var_os("TURBO_LAUNCHER_NATIVE_HOST").unwrap_or_else(|| {
            panic!("set TURBO_LAUNCHER_NATIVE_HOST to the compiled native host binary")
        });
        let host = fs::canonicalize(&host)
            .unwrap_or_else(|error| panic!("native host {host:?} is unavailable: {error}"));
        assert!(host.is_file(), "native host {host:?} is not a file");

        let dir = TempDir::new();
        let runtime = dir.path().join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        let socket = crate::browser_protocol::bridge_socket_path(Some(&runtime), None)
            .expect("private socket path");
        let bridge = BrowserBridge::start_at(&socket).expect("start bridge");
        let root = dir.path().join("data");
        let worker = CatalogWorker::spawn(root.clone());
        let mut catalog =
            match wait_for_event(&worker, |event| matches!(event, CatalogEvent::Loaded(_))) {
                CatalogEvent::Loaded(Ok(catalog)) => catalog,
                other => panic!("unexpected load event: {other:?}"),
            };
        let mut relay = BrowserMutationRelay::default();
        let mut live = LiveTabs::default();
        let mut saved_urls = SavedUrlCommands::default();

        // A committed writer event for a different request never answers a
        // browser mutation.
        let other_request = worker
            .submit(CatalogCommand::AddLinkWithoutIcon {
                name: "Other".to_string(),
                url: "https://example.com/other".to_string(),
            })
            .expect("submit unrelated write");
        let other = wait_for_event(
            &worker,
            |event| matches!(event, CatalogEvent::Committed { request, .. } if *request == other_request),
        );
        assert!(relay.complete(&other).is_none());
        if let CatalogEvent::Committed { catalog: next, .. } = &other {
            catalog = next.clone();
        }

        let mut child = std::process::Command::new(&host)
            .arg(ORIGIN)
            .env("XDG_RUNTIME_DIR", &runtime)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("start the release native host");
        let mut stdin = child.stdin.take().expect("host stdin");
        let stdout = child.stdout.take().expect("host stdout");
        let (response_tx, response_rx) = mpsc::channel();

        let reader = thread::spawn(move || {
            let mut stdout = stdout;
            while let Ok(Some(frame)) = read_frame(&mut stdout, MAX_OUTBOUND_FRAME) {
                let response = match serde_json::from_slice::<ResponseEnvelope>(&frame) {
                    Ok(response) => response,
                    Err(_) => break,
                };
                if response_tx.send(response).is_err() {
                    break;
                }
            }
        });

        let success_request = request(42, saved_request("https://example.com/release-commit"));
        let bytes = success_request.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("frame to host");

        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("host request on the private socket");
        assert_eq!(incoming.origin.as_deref(), Some(ORIGIN));
        assert_eq!(incoming.request_id, 42);
        let submitted = match relay.dispatch(Some(&catalog), None, None, incoming, |command| {
            worker.submit(command)
        }) {
            BrowserDispatchOutcome::Submitted { request } => request,
            other => panic!("unexpected dispatch outcome: {other:?}"),
        };

        assert!(
            response_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "the host reported success before the matching durable commit",
        );

        let committed = wait_for_event(
            &worker,
            |event| matches!(event, CatalogEvent::Committed { request, .. } if *request == submitted),
        );

        // A later real event still belongs to another request. It must not
        // release the waiting browser reply.
        let later_request = worker
            .submit(CatalogCommand::AddLinkWithoutIcon {
                name: "Later".to_string(),
                url: "https://example.com/later".to_string(),
            })
            .expect("submit later write");
        let later = wait_for_event(
            &worker,
            |event| matches!(event, CatalogEvent::Committed { request, .. } if *request == later_request),
        );
        assert!(relay.complete(&later).is_none());
        assert!(
            response_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "an unrelated committed event answered the browser request",
        );

        let completion = relay.complete(&committed).expect("matching completion");
        assert!(completion.committed);
        let success = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("correlated success reply");
        assert!(success.ok);
        assert_eq!(success.id, 42);
        match success.result.expect("success payload") {
            ResponsePayload::Saved { created, link } => {
                assert!(created);
                assert_eq!(link.url, "https://example.com/release-commit");
            }
            other => panic!("unexpected success payload: {other:?}"),
        }
        let mut reloaded = CatalogStore::new(root.clone());
        let persisted = reloaded.load().expect("reload committed catalog");
        assert!(persisted
            .links
            .iter()
            .any(|link| link.url == "https://example.com/release-commit"));

        // Failure framing: a durable write failure must return the honest
        // error and leave the persisted catalog byte-identical.
        if let CatalogEvent::Committed { catalog: next, .. } = &later {
            catalog = next.clone();
        }
        let catalog_file = crate::catalog_store::catalog_path(&root);
        let before = fs::read(&catalog_file).expect("catalog bytes");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).expect("make root readonly");
        let _guard = RestoreRootMode(root.clone());

        let failure_request = request(43, saved_request("https://example.com/release-failure"));
        let bytes = failure_request.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("failure frame to host");

        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("failure request on the private socket");
        assert_eq!(incoming.request_id, 43);
        let failed = match relay.dispatch(Some(&catalog), None, None, incoming, |command| {
            worker.submit(command)
        }) {
            BrowserDispatchOutcome::Submitted { request } => request,
            other => panic!("unexpected dispatch outcome: {other:?}"),
        };
        let failed_event = wait_for_event(
            &worker,
            |event| matches!(event, CatalogEvent::Failed { request, .. } if *request == failed),
        );
        let completion = relay.complete(&failed_event).expect("failed completion");
        assert!(!completion.committed);
        let failure = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("correlated failure reply");
        assert!(!failure.ok);
        assert_eq!(failure.id, 43);
        assert_eq!(
            failure.error.expect("failure body").code,
            ErrorCode::WriteFailed
        );
        assert_eq!(fs::read(&catalog_file).expect("catalog bytes"), before);

        // Live tabs over the same real host seam: a synthetic normal-profile
        // snapshot, a queued new-tab action, its confirmation, revocation, and
        // a fresh generation whose connection close must clear resident state.
        let snapshot = request(
            44,
            BrowserRequest::TabsSnapshot {
                generation: 11,
                sequence: 0,
                total: 2,
                final_page: true,
                tabs: vec![
                    TabView {
                        tab_id: 1,
                        window_id: 7,
                        title: "One".to_string(),
                        url: "https://example.com/tab/one".to_string(),
                    },
                    TabView {
                        tab_id: 2,
                        window_id: 7,
                        title: "Two".to_string(),
                        url: "https://example.com/tab/two".to_string(),
                    },
                ],
            },
        );
        let bytes = snapshot.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("snapshot frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("tab snapshot on the private socket");
        let snapshot_connection = incoming.connection;
        assert_eq!(incoming.request_id, 44);
        assert_eq!(incoming.origin.as_deref(), Some(ORIGIN));
        let outcome = relay.dispatch(Some(&catalog), Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        assert!(matches!(outcome, BrowserDispatchOutcome::LiveTabReplied));
        assert_eq!(live.status(), LiveTabsStatus::Active);
        assert_eq!(live.active_tabs().len(), 2);
        let snapshot_reply = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("snapshot reply");
        assert_eq!(snapshot_reply.id, 44);
        assert_eq!(
            snapshot_reply.result,
            Some(ResponsePayload::TabsAccepted {
                generation: 11,
                total: 2,
                revision: 1,
            })
        );

        let action = live
            .queue_action(
                TabActionKind::NewTab,
                TabTarget {
                    generation: 11,
                    tab_id: 2,
                    window_id: 7,
                    url: "https://example.com/tab/two".to_string(),
                },
            )
            .expect("queue an exact new-tab action");
        assert_eq!(action, 1);
        let poll = request(45, BrowserRequest::TabsPoll { generation: 11 });
        let bytes = poll.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("poll frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("tab poll on the private socket");
        assert_eq!(incoming.request_id, 45);
        let outcome = relay.dispatch(Some(&catalog), Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        assert!(matches!(outcome, BrowserDispatchOutcome::LiveTabReplied));
        let poll_reply = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("poll reply");
        assert_eq!(
            poll_reply.result,
            Some(ResponsePayload::TabAction {
                action_id: 1,
                action: TabActionKind::NewTab,
                tab_id: 2,
                window_id: 7,
                url: "https://example.com/tab/two".to_string(),
            })
        );

        let report = request(
            46,
            BrowserRequest::TabActionReport {
                generation: 11,
                action_id: 1,
                outcome: TabActionOutcome::Opened,
            },
        );
        let bytes = report.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("report frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("tab report on the private socket");
        assert_eq!(incoming.request_id, 46);
        let outcome = relay.dispatch(Some(&catalog), Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        match outcome {
            BrowserDispatchOutcome::TabActionCompleted {
                kind,
                outcome,
                target: _,
            } => {
                assert_eq!(kind, TabActionKind::NewTab);
                assert_eq!(outcome, TabActionOutcome::Opened);
            }
            other => panic!("unexpected tab report outcome: {other:?}"),
        }
        let report_reply = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("report reply");
        assert_eq!(
            report_reply.result,
            Some(ResponsePayload::TabActionAcknowledged {
                action_id: 1,
                outcome: TabActionOutcome::Opened,
            })
        );

        let clear = request(
            47,
            BrowserRequest::TabsClear {
                generation: 11,
                revoked: true,
            },
        );
        let bytes = clear.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("clear frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("tab clear on the private socket");
        assert_eq!(incoming.request_id, 47);
        let outcome = relay.dispatch(Some(&catalog), Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        assert!(matches!(outcome, BrowserDispatchOutcome::LiveTabReplied));
        assert_eq!(live.status(), LiveTabsStatus::Revoked);
        assert!(live.active_tabs().is_empty());
        let clear_reply = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("clear reply");
        assert_eq!(
            clear_reply.result,
            Some(ResponsePayload::TabsCleared {
                generation: 11,
                revoked: true,
            })
        );

        let reconnect = request(
            48,
            BrowserRequest::TabsSnapshot {
                generation: 12,
                sequence: 0,
                total: 1,
                final_page: true,
                tabs: vec![TabView {
                    tab_id: 3,
                    window_id: 7,
                    title: "Three".to_string(),
                    url: "https://example.com/tab/three".to_string(),
                }],
            },
        );
        let bytes = reconnect.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("reconnect frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("reconnected snapshot on the private socket");
        assert_eq!(incoming.request_id, 48);
        let outcome = relay.dispatch(Some(&catalog), Some(&mut live), None, incoming, |_| {
            panic!("live tabs never write the catalog")
        });
        assert!(matches!(outcome, BrowserDispatchOutcome::LiveTabReplied));
        assert_eq!(live.status(), LiveTabsStatus::Active);
        let reconnect_reply = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("reconnect reply");
        assert_eq!(
            reconnect_reply.result,
            Some(ResponsePayload::TabsAccepted {
                generation: 12,
                total: 1,
                revision: 2,
            })
        );

        // Optional browser-cached favicon batch over the same real host seam:
        // exact revision and identity are accepted once, and an older revision
        // can never change the row.
        let favicon_batch = request(
            52,
            BrowserRequest::TabsFavicons {
                generation: 12,
                revision: 2,
                favicons: vec![FaviconView {
                    tab_id: 3,
                    window_id: 7,
                    url: "https://example.com/tab/three".to_string(),
                    data: crate::browser_protocol::encode_base64(&[1, 2, 3]),
                }],
            },
        );
        let bytes = favicon_batch.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("favicon frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("favicon batch on the private socket");
        assert_eq!(incoming.request_id, 52);
        assert_eq!(incoming.origin.as_deref(), Some(ORIGIN));
        let outcome = relay.dispatch(Some(&catalog), Some(&mut live), None, incoming, |_| {
            panic!("live favicons never write the catalog")
        });
        match outcome {
            BrowserDispatchOutcome::FaviconsAccepted {
                generation,
                revision,
                jobs,
            } => {
                assert_eq!((generation, revision), (12, 2));
                assert_eq!(jobs.len(), 1);
                assert_eq!(jobs[0].bytes, vec![1, 2, 3]);
            }
            other => panic!("unexpected favicon outcome: {other:?}"),
        }
        assert!(live.favicon_target_current(12, 2, 3, 7, "https://example.com/tab/three"));
        let favicon_reply = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("favicon reply");
        assert_eq!(
            favicon_reply.result,
            Some(ResponsePayload::FaviconsAccepted { accepted: 1 })
        );

        let stale_batch = request(
            53,
            BrowserRequest::TabsFavicons {
                generation: 12,
                revision: 1,
                favicons: vec![FaviconView {
                    tab_id: 3,
                    window_id: 7,
                    url: "https://example.com/tab/three".to_string(),
                    data: crate::browser_protocol::encode_base64(&[4]),
                }],
            },
        );
        let bytes = stale_batch.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("stale favicon frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("stale favicon batch on the private socket");
        let outcome = relay.dispatch(Some(&catalog), Some(&mut live), None, incoming, |_| {
            panic!("live favicons never write the catalog")
        });
        assert!(matches!(outcome, BrowserDispatchOutcome::Rejected));
        let stale_reply = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("stale favicon reply");
        assert!(!stale_reply.ok);
        assert_eq!(
            stale_reply.error.expect("stale failure body").code,
            ErrorCode::InvalidRequest
        );

        // Command-only saved-URL opening over the same real host seam. It is
        // independent of the live-tab metadata permission and confirms the
        // exact URL without a metadata read.
        let command_poll = request(49, BrowserRequest::SavedUrlPoll {});
        let bytes = command_poll.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("command poll frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("saved-url poll on the private socket");
        let command_connection = incoming.connection;
        assert_eq!(command_connection, snapshot_connection);
        let outcome = relay.dispatch(
            Some(&catalog),
            Some(&mut live),
            Some(&mut saved_urls),
            incoming,
            |_| panic!("saved-url opens never write the catalog"),
        );
        assert!(matches!(outcome, BrowserDispatchOutcome::SavedUrlReplied));
        assert!(saved_urls.is_ready());
        let command_reply = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("command poll reply");
        assert_eq!(command_reply.result, Some(ResponsePayload::SavedUrlIdle));

        let action = saved_urls
            .queue("https://example.com/release-saved-command".to_string())
            .expect("queue from the palette path without metadata");
        assert_eq!(action, 1);
        let command_poll = request(50, BrowserRequest::SavedUrlPoll {});
        let bytes = command_poll.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("pending poll frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("pending saved-url poll on the private socket");
        let outcome = relay.dispatch(
            Some(&catalog),
            Some(&mut live),
            Some(&mut saved_urls),
            incoming,
            |_| panic!("saved-url opens never write the catalog"),
        );
        assert!(matches!(outcome, BrowserDispatchOutcome::SavedUrlReplied));
        let action_reply = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("saved-url action reply");
        assert_eq!(
            action_reply.result,
            Some(ResponsePayload::SavedUrlAction {
                action_id: action,
                url: "https://example.com/release-saved-command".to_string(),
            })
        );

        let report = request(
            51,
            BrowserRequest::SavedUrlReport {
                action_id: action,
                outcome: SavedUrlOutcome::Opened,
            },
        );
        let bytes = report.to_bytes().unwrap();
        write_frame(&mut stdin, &bytes, MAX_INBOUND_FRAME).expect("command report frame to host");
        let incoming = bridge
            .recv_timeout(Duration::from_secs(10))
            .expect("saved-url report on the private socket");
        let outcome = relay.dispatch(
            Some(&catalog),
            Some(&mut live),
            Some(&mut saved_urls),
            incoming,
            |_| panic!("saved-url opens never write the catalog"),
        );
        match outcome {
            BrowserDispatchOutcome::SavedUrlCompleted { completion } => assert_eq!(
                completion,
                SavedUrlCompletion::Opened {
                    url: "https://example.com/release-saved-command".to_string(),
                },
            ),
            other => panic!("unexpected saved-url report outcome: {other:?}"),
        }
        let command_report = response_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("saved-url report reply");
        assert_eq!(
            command_report.result,
            Some(ResponsePayload::SavedUrlAcknowledged {
                action_id: action,
                outcome: SavedUrlOutcome::Opened,
            })
        );

        drop(stdin);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait().expect("host status") {
                Some(status) => {
                    assert!(status.success(), "native host exited with {status}");
                    break;
                }
                None if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    panic!("the release native host did not exit after stdin closed");
                }
                None => thread::sleep(Duration::from_millis(5)),
            }
        }
        reader.join().expect("stdout reader");
        let disconnect = bridge
            .recv_disconnect_timeout(Duration::from_secs(10))
            .expect("the real host connection close");
        assert_eq!(disconnect.connection, snapshot_connection);
        assert_eq!(disconnect.reason, BridgeCloseReason::Closed);
        assert!(live.disconnected(disconnect.connection));
        assert_eq!(live.status(), LiveTabsStatus::Disconnected);
        assert!(live.active_tabs().is_empty());
        assert!(saved_urls
            .disconnected(disconnect.connection, false)
            .is_none());
        assert!(
            !saved_urls.is_ready(),
            "the command path is bound to the closed connection",
        );
        assert!(
            response_rx.try_recv().is_err(),
            "the host emitted an uncorrelated extra reply",
        );
    }
}
