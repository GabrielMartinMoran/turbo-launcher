//! Bounded direct image and declared-favicon fetching.
//!
//! A direct import fetches one explicit image. An automatic discovery fetches
//! one page, reads its declared icon links, and then tries at most two images.
//! Every request, whether the page or one candidate:
//!
//! - admits only an absolute HTTP(S) URL without credentials,
//! - resolves the destination once and rejects any non-public address,
//! - pins the actual connection to the validated addresses while keeping the
//!   URL host for TLS SNI and certificate verification,
//! - disables proxies, redirects, cookies, credentials, and referrers,
//! - stays inside one [`REQUEST_DEADLINE`], and
//! - feeds the verified bytes to the shared static decoder.
//!
//! The discovery page is capped at [`MAX_PAGE_BYTES`] and all candidate image
//! bodies together at [`MAX_IMAGE_BYTES`]; a failed candidate whose transferred
//! bytes cannot be measured stops the attempt instead of resetting the budget.
//! One dedicated worker thread owns a current-thread Tokio runtime, so network
//! work never reaches GTK or the serialized catalog writer. There is no
//! unchecked fallback request path.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use url::{Host, Url};

use crate::icons::{self, LiveFavicon, NormalizedIcon};

/// Maximum image bytes accepted from one response.
pub const MAX_IMAGE_BYTES: u64 = icons::MAX_INPUT_BYTES;
/// Maximum HTML bytes accepted for one declared-icon lookup.
pub const MAX_PAGE_BYTES: u64 = crate::icon_discovery::MAX_HTML_BYTES;
/// Maximum declared image candidates fetched for one lookup.
pub const MAX_DISCOVERY_IMAGES: usize = crate::icon_discovery::MAX_CANDIDATES;
/// One total network deadline for a direct image or discovery attempt.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(8);
/// Upper bound on addresses accepted from one resolution.
const MAX_RESOLVED_ADDRESSES: usize = 16;
/// Bounded queue depth for the single network worker.
const JOB_QUEUE: usize = 4;
/// Maximum accepted icon URL length.
const MAX_URL_BYTES: usize = 4096;
/// Exact opt-in flag for the favicon refresh trace.
const FAVICON_DEBUG_ENV: &str = "TURBO_LAUNCHER_FAVICON_DEBUG";
/// Fixed prefix that distinguishes favicon trace lines from other stderr.
pub(crate) const FAVICON_TRACE_PREFIX: &str = "turbo-launcher favicon:";

/// One fixed stage or outcome in the opt-in favicon refresh trace.
///
/// Every label is a static English string. Request data, errors, identifiers,
/// and image contents can never reach the trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FaviconTrace {
    SaveSubmitAdd,
    SaveSubmitEdit,
    SaveResultQueued,
    SaveResultRefused,
    SaveResultInvalid,
    SaveResultCommitted,
    SaveResultFailed,
    SaveResultIconFetchFailed,
    DiscoveryScheduled,
    DiscoveryNotScheduled,
    DiscoveryEnqueued,
    DiscoveryRefused,
    AttachQueued,
    AttachRefused,
    AttachCommitted,
    AttachFailed,
    AttachIgnored,
    PageFetch,
    PageFetchFailed,
    NoDeclaration,
    CandidateFetch,
    CandidateFetchFailed,
    DecodeFailed,
    Ready,
    Deadline,
}

impl FaviconTrace {
    /// Every allowlisted label, for the privacy test that exhausts the set.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 25] = [
        Self::SaveSubmitAdd,
        Self::SaveSubmitEdit,
        Self::SaveResultQueued,
        Self::SaveResultRefused,
        Self::SaveResultInvalid,
        Self::SaveResultCommitted,
        Self::SaveResultFailed,
        Self::SaveResultIconFetchFailed,
        Self::DiscoveryScheduled,
        Self::DiscoveryNotScheduled,
        Self::DiscoveryEnqueued,
        Self::DiscoveryRefused,
        Self::AttachQueued,
        Self::AttachRefused,
        Self::AttachCommitted,
        Self::AttachFailed,
        Self::AttachIgnored,
        Self::PageFetch,
        Self::PageFetchFailed,
        Self::NoDeclaration,
        Self::CandidateFetch,
        Self::CandidateFetchFailed,
        Self::DecodeFailed,
        Self::Ready,
        Self::Deadline,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::SaveSubmitAdd => "stage=save-submit mode=add",
            Self::SaveSubmitEdit => "stage=save-submit mode=edit",
            Self::SaveResultQueued => "stage=save-result outcome=queued",
            Self::SaveResultRefused => "stage=save-result outcome=refused",
            Self::SaveResultInvalid => "stage=save-result outcome=invalid",
            Self::SaveResultCommitted => "stage=save-result outcome=committed",
            Self::SaveResultFailed => "stage=save-result outcome=failed",
            Self::SaveResultIconFetchFailed => "stage=save-result outcome=icon-fetch-failed",
            Self::DiscoveryScheduled => "stage=discovery outcome=scheduled",
            Self::DiscoveryNotScheduled => "stage=discovery outcome=not-scheduled",
            Self::DiscoveryEnqueued => "stage=discovery outcome=enqueued",
            Self::DiscoveryRefused => "stage=discovery outcome=refused",
            Self::AttachQueued => "stage=attach outcome=queued",
            Self::AttachRefused => "stage=attach outcome=refused",
            Self::AttachCommitted => "stage=attach outcome=committed",
            Self::AttachFailed => "stage=attach outcome=failed",
            Self::AttachIgnored => "stage=attach outcome=ignored",
            Self::PageFetch => "stage=page-fetch",
            Self::PageFetchFailed => "stage=page-fetch outcome=failed",
            Self::NoDeclaration => "stage=declaration outcome=none",
            Self::CandidateFetch => "stage=candidate-fetch",
            Self::CandidateFetchFailed => "stage=candidate-fetch outcome=failed",
            Self::DecodeFailed => "stage=decode outcome=failed",
            Self::Ready => "stage=image outcome=ready",
            Self::Deadline => "stage=discovery outcome=deadline",
        }
    }
}

/// Opt-in, process-local favicon trace resolved once at resident startup.
///
/// The palette and the network worker share one instance, so enabling the
/// flag never changes scheduling, transport, or UI behavior.
#[derive(Clone, Default)]
pub(crate) struct FaviconDiagnostics {
    enabled: bool,
    #[cfg(test)]
    recording: Option<Arc<Mutex<Vec<String>>>>,
}

impl FaviconDiagnostics {
    /// Reads the opt-in exactly once for the resident process.
    pub(crate) fn from_environment() -> Self {
        Self::from_flag(std::env::var(FAVICON_DEBUG_ENV).ok().as_deref())
    }

    /// Only the exact value `1` opts in; unset or other values stay silent.
    fn from_flag(value: Option<&str>) -> Self {
        Self {
            enabled: value == Some("1"),
            #[cfg(test)]
            recording: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn recording() -> (Self, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                enabled: true,
                recording: Some(lines.clone()),
            },
            lines,
        )
    }

    #[cfg(test)]
    pub(crate) fn silent_recording() -> (Self, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                enabled: false,
                recording: Some(lines.clone()),
            },
            lines,
        )
    }

    /// Writes one fixed label to stderr when the resident opted in.
    pub(crate) fn record(&self, event: FaviconTrace) {
        if !self.enabled {
            return;
        }
        self.emit_line(format!("{} {}", FAVICON_TRACE_PREFIX, event.label()));
    }

    /// Writes the page-fetch failure line with one fixed reason.
    fn record_page_fetch_failure(&self, reason: PageFetchFailureReason) {
        if !self.enabled {
            return;
        }
        self.emit_line(format!(
            "{} {} reason={}",
            FAVICON_TRACE_PREFIX,
            FaviconTrace::PageFetchFailed.label(),
            reason.label(),
        ));
    }

    fn emit_line(&self, line: String) {
        #[cfg(test)]
        if let Some(lines) = &self.recording {
            lines.lock().expect("favicon trace").push(line);
            return;
        }
        eprintln!("{line}");
    }
}

/// The resident resolves the opt-in once and shares it with the worker.
static FAVICON_DIAGNOSTICS: OnceLock<FaviconDiagnostics> = OnceLock::new();

pub(crate) fn favicon_diagnostics() -> &'static FaviconDiagnostics {
    FAVICON_DIAGNOSTICS.get_or_init(FaviconDiagnostics::from_environment)
}

/// Why one direct image request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconFetchError {
    InvalidUrl,
    NotPublic,
    ResolveFailed,
    ResolverBusy,
    Deadline,
    TooLarge,
    Http(u16),
    Tls,
    Network,
    Icon(icons::IconError),
    NoIconDeclared,
    Busy,
    WorkerStopped,
}

impl fmt::Display for IconFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl => f.write_str("Enter a valid public HTTP or HTTPS image URL"),
            Self::NotPublic => f.write_str("That image URL isn't a public address"),
            Self::ResolveFailed => f.write_str("That image URL couldn't be resolved"),
            Self::ResolverBusy => {
                f.write_str("The image URL's address lookup is still busy; try again")
            }
            Self::Deadline => f.write_str("The image request took too long"),
            Self::TooLarge => f.write_str("The image is too large (2 MiB maximum)"),
            Self::Http(status) => write!(f, "The image server returned HTTP {status}"),
            Self::Tls => f.write_str("The image couldn't be downloaded securely"),
            Self::Network => f.write_str("The image couldn't be downloaded"),
            Self::Icon(error) => write!(f, "{error}"),
            Self::NoIconDeclared => f.write_str("The page doesn't declare a usable icon"),
            Self::Busy => f.write_str("The image downloader is busy; try again"),
            Self::WorkerStopped => f.write_str("The image downloader stopped"),
        }
    }
}

impl std::error::Error for IconFetchError {}

/// One fixed diagnostic reason for a failed favicon page fetch.
///
/// The reason comes only from the typed fetch error. Error text, HTTP status
/// numbers, request data, and response data never reach the trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageFetchFailureReason {
    InvalidUrl,
    AddressRefused,
    ResolutionFailed,
    ResolverBusy,
    SizeLimit,
    RequestFailed,
    Http3xx,
    Http4xx,
    Http5xx,
    HttpOther,
}

impl PageFetchFailureReason {
    /// Every fixed reason, for the privacy test that exhausts the set.
    #[cfg(test)]
    const ALL: [Self; 10] = [
        Self::InvalidUrl,
        Self::AddressRefused,
        Self::ResolutionFailed,
        Self::ResolverBusy,
        Self::SizeLimit,
        Self::RequestFailed,
        Self::Http3xx,
        Self::Http4xx,
        Self::Http5xx,
        Self::HttpOther,
    ];

    /// Maps only the typed variant and HTTP class, never error text or status.
    fn from_error(error: &IconFetchError) -> Option<Self> {
        match error {
            IconFetchError::InvalidUrl => Some(Self::InvalidUrl),
            IconFetchError::NotPublic => Some(Self::AddressRefused),
            IconFetchError::ResolveFailed => Some(Self::ResolutionFailed),
            IconFetchError::ResolverBusy => Some(Self::ResolverBusy),
            IconFetchError::TooLarge => Some(Self::SizeLimit),
            // A generic HTTPS connect failure does not prove a TLS fault.
            IconFetchError::Tls | IconFetchError::Network => Some(Self::RequestFailed),
            IconFetchError::Http(status) => Some(Self::from_status(*status)),
            // A deadline keeps the existing discovery deadline line; the other
            // variants cannot come from fetch_bytes at the page boundary.
            IconFetchError::Deadline
            | IconFetchError::Icon(_)
            | IconFetchError::NoIconDeclared
            | IconFetchError::Busy
            | IconFetchError::WorkerStopped => None,
        }
    }

    fn from_status(status: u16) -> Self {
        match status {
            300..=399 => Self::Http3xx,
            400..=499 => Self::Http4xx,
            500..=599 => Self::Http5xx,
            _ => Self::HttpOther,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::InvalidUrl => "invalid-url",
            Self::AddressRefused => "address-refused",
            Self::ResolutionFailed => "resolution-failed",
            Self::ResolverBusy => "resolver-busy",
            Self::SizeLimit => "size-limit",
            Self::RequestFailed => "request-failed",
            Self::Http3xx => "http-3xx",
            Self::Http4xx => "http-4xx",
            Self::Http5xx => "http-5xx",
            Self::HttpOther => "http-other",
        }
    }
}

/// One direct-image worker event delivered to the GTK main context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconFetchEvent {
    Completed {
        ticket: u64,
        result: Result<NormalizedIcon, IconFetchError>,
    },
}

/// One automatic declaration-discovery event, kept separate from direct
/// imports so a ticket from either flow can never be mistaken for the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconDiscoveryEvent {
    Completed {
        ticket: u64,
        url: String,
        result: Result<NormalizedIcon, IconFetchError>,
    },
}

/// One queued unit of network work for the single bounded worker.
enum IconJob {
    Direct { ticket: u64, url: String },
    Discovery { ticket: u64, url: String },
}

/// Handle to the single bounded network worker thread.
pub struct IconHttpWorker {
    jobs: SyncSender<IconJob>,
    events: Receiver<IconFetchEvent>,
    discovery_events: Receiver<IconDiscoveryEvent>,
}

impl IconHttpWorker {
    /// Starts the production worker with the resident's single trace instance.
    pub fn spawn() -> Self {
        Self::spawn_with_policy_and_diagnostics(
            TransportPolicy::production(),
            favicon_diagnostics().clone(),
        )
    }

    /// Enqueues one direct image request without blocking the caller.
    pub fn submit(&self, ticket: u64, url: String) -> Result<(), IconFetchError> {
        self.enqueue(IconJob::Direct { ticket, url })
    }

    /// Enqueues one bounded page-and-declared-icon lookup.
    pub fn submit_discovery(&self, ticket: u64, url: String) -> Result<(), IconFetchError> {
        self.enqueue(IconJob::Discovery { ticket, url })
    }

    fn enqueue(&self, job: IconJob) -> Result<(), IconFetchError> {
        self.jobs.try_send(job).map_err(|error| match error {
            TrySendError::Full(_) => IconFetchError::Busy,
            TrySendError::Disconnected(_) => IconFetchError::WorkerStopped,
        })
    }

    /// Distinguishes an empty direct queue from a stopped worker.
    pub fn poll(&self) -> Result<Option<IconFetchEvent>, ()> {
        match self.events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(()),
        }
    }

    /// Distinguishes an empty discovery queue from a stopped worker.
    pub fn poll_discovery(&self) -> Result<Option<IconDiscoveryEvent>, ()> {
        match self.discovery_events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(()),
        }
    }

    fn spawn_with_policy_and_diagnostics(
        policy: TransportPolicy,
        diagnostics: FaviconDiagnostics,
    ) -> Self {
        let (jobs, job_receiver) = mpsc::sync_channel::<IconJob>(JOB_QUEUE);
        let (event_sender, events) = mpsc::channel();
        let (discovery_sender, discovery_events) = mpsc::channel();
        let resolver = ResolverHandle::spawn(policy.resolver());

        let spawned = thread::Builder::new()
            .name("turbo-launcher-icon-http".to_string())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                while let Ok(job) = job_receiver.recv() {
                    match job {
                        IconJob::Direct { ticket, url } => {
                            let result = runtime.block_on(bounded(
                                policy.deadline,
                                fetch_icon(&policy, &resolver, &url),
                            ));
                            if event_sender
                                .send(IconFetchEvent::Completed { ticket, result })
                                .is_err()
                            {
                                break;
                            }
                        }
                        IconJob::Discovery { ticket, url } => {
                            let result = runtime.block_on(bounded(
                                policy.deadline,
                                discover_favicon(&policy, &resolver, &url, &diagnostics),
                            ));
                            if matches!(result.as_ref(), Err(IconFetchError::Deadline)) {
                                diagnostics.record(FaviconTrace::Deadline);
                            }
                            if discovery_sender
                                .send(IconDiscoveryEvent::Completed {
                                    ticket,
                                    url,
                                    result,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            });

        if spawned.is_err() {
            // The receiver and event sender moved into the failed closure and
            // were dropped, so submit and poll report a stopped worker instead
            // of silently using an unchecked path.
        }

        Self {
            jobs,
            events,
            discovery_events,
        }
    }
}

/// Bounded queue depth for optional live-favicon decode jobs.
pub const LIVE_FAVICON_JOB_QUEUE: usize = 64;
/// Bounded queue depth for decoded live-favicon results.
pub const LIVE_FAVICON_RESULT_QUEUE: usize = 64;

/// One decoded-raster job for the optional live-favicon worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFaviconRequest {
    pub generation: u64,
    pub revision: u64,
    pub tab_id: i64,
    pub window_id: i64,
    pub url: String,
    pub bytes: Vec<u8>,
}

/// One completed optional decode, still carrying its exact snapshot identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFaviconResult {
    pub generation: u64,
    pub revision: u64,
    pub tab_id: i64,
    pub window_id: i64,
    pub url: String,
    pub icon: Result<LiveFavicon, icons::IconError>,
}

/// Why one optional favicon decode could not be queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveFaviconSubmitError {
    /// The bounded queue is full; only this optional image is lost.
    Busy,
    /// The decode worker is no longer running.
    WorkerStopped,
}

/// Handle to one bounded local decode worker, separate from network policy.
pub struct LiveFaviconWorker {
    jobs: SyncSender<LiveFaviconRequest>,
    results: Receiver<LiveFaviconResult>,
}

impl LiveFaviconWorker {
    /// Starts the one production decode thread. It never touches GTK or network.
    pub fn spawn() -> Self {
        let (jobs, job_receiver) = mpsc::sync_channel::<LiveFaviconRequest>(LIVE_FAVICON_JOB_QUEUE);
        let (result_sender, results) =
            mpsc::sync_channel::<LiveFaviconResult>(LIVE_FAVICON_RESULT_QUEUE);
        let _ = thread::Builder::new()
            .name("turbo-launcher-live-favicon".to_string())
            .spawn(move || {
                while let Ok(request) = job_receiver.recv() {
                    let LiveFaviconRequest {
                        generation,
                        revision,
                        tab_id,
                        window_id,
                        url,
                        bytes,
                    } = request;
                    let result = LiveFaviconResult {
                        generation,
                        revision,
                        tab_id,
                        window_id,
                        url,
                        icon: icons::decode_live_favicon(&bytes),
                    };
                    match result_sender.try_send(result) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            // A full optional result queue drops this image only.
                        }
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }
            });
        Self { jobs, results }
    }

    /// Enqueues one decode without blocking the caller.
    pub fn submit(&self, request: LiveFaviconRequest) -> Result<(), LiveFaviconSubmitError> {
        self.jobs.try_send(request).map_err(|error| match error {
            TrySendError::Full(_) => LiveFaviconSubmitError::Busy,
            TrySendError::Disconnected(_) => LiveFaviconSubmitError::WorkerStopped,
        })
    }

    /// Distinguishes an empty result queue from a stopped worker.
    pub fn poll(&self) -> Result<Option<LiveFaviconResult>, ()> {
        match self.results.try_recv() {
            Ok(result) => Ok(Some(result)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(()),
        }
    }
}

/// Applies the one shared wall-clock deadline to either kind of attempt.
async fn bounded<F, T>(deadline: Duration, future: F) -> Result<T, IconFetchError>
where
    F: std::future::Future<Output = Result<T, IconFetchError>>,
{
    match tokio::time::timeout(deadline, future).await {
        Ok(result) => result,
        Err(_) => Err(IconFetchError::Deadline),
    }
}

/// Private transport policy. The production constructor is the only one used
/// outside tests, and it never permits private destinations or extra roots.
#[derive(Clone)]
struct TransportPolicy {
    allow_private_addresses: bool,
    extra_roots: Vec<reqwest::Certificate>,
    deadline: Duration,
    max_bytes: u64,
    #[cfg(test)]
    resolver: Option<TestResolver>,
    #[cfg(test)]
    idle: Option<mpsc::Sender<()>>,
}

#[cfg(test)]
type TestResolver = fn(&str, u16) -> Result<Vec<IpAddr>, IconFetchError>;

impl TransportPolicy {
    fn production() -> Self {
        Self {
            allow_private_addresses: false,
            extra_roots: Vec::new(),
            deadline: REQUEST_DEADLINE,
            max_bytes: MAX_IMAGE_BYTES,
            #[cfg(test)]
            resolver: None,
            #[cfg(test)]
            idle: None,
        }
    }

    #[cfg(test)]
    fn fixture(
        deadline: Duration,
        max_bytes: u64,
        root: Option<reqwest::Certificate>,
        resolver: Option<TestResolver>,
    ) -> Self {
        Self {
            allow_private_addresses: true,
            extra_roots: root.into_iter().collect(),
            deadline,
            max_bytes,
            resolver,
            idle: None,
        }
    }

    fn resolver(&self) -> Resolver {
        #[cfg(test)]
        {
            if let Some(resolver) = self.resolver {
                return Resolver::Fixture {
                    resolver,
                    idle: self.idle.clone(),
                };
            }
        }
        #[cfg(not(test))]
        let _ = self;
        Resolver::System
    }
}

/// One blocking resolver implementation owned by the dedicated resolver thread.
enum Resolver {
    System,
    #[cfg(test)]
    Fixture {
        resolver: TestResolver,
        idle: Option<mpsc::Sender<()>>,
    },
}

impl Resolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, IconFetchError> {
        match self {
            Self::System => system_lookup(host, port),
            #[cfg(test)]
            Self::Fixture { resolver, .. } => resolver(host, port),
        }
    }

    /// Signals the test-owned worker after its in-flight flag has cleared.
    #[cfg(test)]
    fn notify_idle(&self) {
        if let Self::Fixture {
            idle: Some(sender), ..
        } = self
        {
            let _ = sender.send(());
        }
    }
}

struct ResolveRequest {
    host: String,
    port: u16,
    response: tokio::sync::oneshot::Sender<Result<Vec<IpAddr>, IconFetchError>>,
}

/// One dedicated blocking resolver with an in-flight gate.
///
/// Only one OS lookup may run at a time. A lookup that outlives the job
/// deadline keeps the gate closed, so later domain jobs fail closed instead of
/// enqueueing more blocked resolver calls. IP-literal destinations never touch
/// this thread.
struct ResolverHandle {
    requests: SyncSender<ResolveRequest>,
    in_flight: Arc<AtomicBool>,
}

impl ResolverHandle {
    fn spawn(resolver: Resolver) -> Self {
        let (requests, receiver) = mpsc::sync_channel::<ResolveRequest>(1);
        let in_flight = Arc::new(AtomicBool::new(false));
        let in_flight_for_thread = in_flight.clone();

        let spawned = thread::Builder::new()
            .name("turbo-launcher-icon-resolve".to_string())
            .spawn(move || {
                while let Ok(request) = receiver.recv() {
                    let result = resolver.resolve(&request.host, request.port);
                    in_flight_for_thread.store(false, Ordering::SeqCst);
                    #[cfg(test)]
                    resolver.notify_idle();
                    let _ = request.response.send(result);
                }
            });

        if spawned.is_err() {
            // The receiver moved into the failed closure and was dropped, so
            // resolve requests fail closed without starting blocking work.
        }

        Self {
            requests,
            in_flight,
        }
    }

    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, IconFetchError> {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(IconFetchError::ResolverBusy);
        }
        let (response, receiver) = tokio::sync::oneshot::channel();
        let request = ResolveRequest {
            host: host.to_string(),
            port,
            response,
        };
        if self.requests.try_send(request).is_err() {
            self.in_flight.store(false, Ordering::SeqCst);
            return Err(IconFetchError::ResolveFailed);
        }
        receiver.await.map_err(|_| IconFetchError::ResolveFailed)?
    }
}

/// One parsed direct image destination.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    url: Url,
    host: String,
    port: u16,
    ip: Option<IpAddr>,
}

fn parse_target(raw: &str) -> Result<Target, IconFetchError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return Err(IconFetchError::InvalidUrl);
    }
    let mut url = Url::parse(trimmed).map_err(|_| IconFetchError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err(IconFetchError::InvalidUrl);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(IconFetchError::InvalidUrl);
    }
    let port = url
        .port_or_known_default()
        .ok_or(IconFetchError::InvalidUrl)?;
    if port == 0 {
        return Err(IconFetchError::InvalidUrl);
    }
    url.set_fragment(None);
    let (host, ip) = match url.host().ok_or(IconFetchError::InvalidUrl)? {
        Host::Domain(domain) => {
            if domain.is_empty() || domain.len() > 253 {
                return Err(IconFetchError::InvalidUrl);
            }
            (domain.to_string(), None)
        }
        Host::Ipv4(address) => (address.to_string(), Some(IpAddr::V4(address))),
        Host::Ipv6(address) => (address.to_string(), Some(IpAddr::V6(address))),
    };
    Ok(Target {
        url,
        host,
        port,
        ip,
    })
}

fn is_allowed_address(ip: IpAddr, allow_private: bool) -> bool {
    if ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    if allow_private {
        return true;
    }
    match ip {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.to_ipv4().is_some() {
        // IPv4-mapped and IPv4-compatible forms are rejected wholesale so a
        // private IPv4 address cannot be smuggled through an IPv6 literal.
        return false;
    }
    let segments = ip.segments();
    let first = segments[0];
    !((first & 0xfe00) == 0xfc00
        || (first & 0xffc0) == 0xfe80
        || first == 0x2002
        || (first == 0x2001 && segments[1] == 0x0db8)
        || (first == 0x2001 && segments[1] == 0x0000)
        || (first == 0x2001 && segments[1] == 0x0002)
        || (first == 0x0064 && segments[1] == 0xff9b)
        || (first == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0)
        || (first & 0xfff0) == 0x3ff0)
}

async fn resolve_addresses(
    target: &Target,
    policy: &TransportPolicy,
    resolver: &ResolverHandle,
) -> Result<Vec<IpAddr>, IconFetchError> {
    let addresses = if let Some(ip) = target.ip {
        vec![ip]
    } else {
        resolver.resolve(&target.host, target.port).await?
    };
    validate_resolved_addresses(addresses, policy.allow_private_addresses)
}

fn validate_resolved_addresses(
    addresses: Vec<IpAddr>,
    allow_private: bool,
) -> Result<Vec<IpAddr>, IconFetchError> {
    if addresses.is_empty() || addresses.len() > MAX_RESOLVED_ADDRESSES {
        return Err(IconFetchError::ResolveFailed);
    }
    let mut unique = Vec::new();
    for ip in addresses {
        if !is_allowed_address(ip, allow_private) {
            return Err(IconFetchError::NotPublic);
        }
        if !unique.contains(&ip) {
            unique.push(ip);
        }
    }
    Ok(unique)
}

fn system_lookup(host: &str, port: u16) -> Result<Vec<IpAddr>, IconFetchError> {
    let resolved = (host, port)
        .to_socket_addrs()
        .map_err(|_| IconFetchError::ResolveFailed)?;
    let mut addresses = Vec::new();
    for address in resolved {
        if addresses.len() >= MAX_RESOLVED_ADDRESSES {
            return Err(IconFetchError::ResolveFailed);
        }
        addresses.push(address.ip());
    }
    Ok(addresses)
}

fn build_client(
    target: &Target,
    addresses: &[IpAddr],
    policy: &TransportPolicy,
) -> Result<reqwest::Client, IconFetchError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(policy.deadline)
        .connect_timeout(policy.deadline)
        .user_agent("turbo-launcher/0.1 icon-import");
    if target.ip.is_none() {
        let pinned: Vec<SocketAddr> = addresses
            .iter()
            .map(|ip| SocketAddr::new(*ip, target.port))
            .collect();
        builder = builder.resolve_to_addrs(&target.host, &pinned);
    }
    for root in &policy.extra_roots {
        builder = builder.add_root_certificate(root.clone());
    }
    builder.build().map_err(|_| IconFetchError::Network)
}

/// One shared request path for pages and images: parse, resolve, public-only
/// validate, pin, connect without redirects or ambient credentials, and read
/// at most `max_bytes` from the body.
async fn fetch_bytes(
    policy: &TransportPolicy,
    resolver: &ResolverHandle,
    raw_url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, IconFetchError> {
    let target = parse_target(raw_url)?;
    let addresses = resolve_addresses(&target, policy, resolver).await?;
    let client = build_client(&target, &addresses, policy)?;
    let response = client
        .get(target.url.clone())
        .send()
        .await
        .map_err(|error| map_request_error(error, target.url.scheme() == "https"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(IconFetchError::Http(status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        return Err(IconFetchError::TooLarge);
    }
    read_body(response, max_bytes).await
}

fn normalize_icon(bytes: &[u8]) -> Result<NormalizedIcon, IconFetchError> {
    let icon = icons::validate_and_normalize(bytes).map_err(IconFetchError::Icon)?;
    if icon.bytes.len() as u64 > icons::MAX_NORMALIZED_BYTES {
        return Err(IconFetchError::TooLarge);
    }
    Ok(icon)
}

async fn fetch_icon(
    policy: &TransportPolicy,
    resolver: &ResolverHandle,
    raw_url: &str,
) -> Result<NormalizedIcon, IconFetchError> {
    let bytes = fetch_bytes(policy, resolver, raw_url, policy.max_bytes).await?;
    normalize_icon(&bytes)
}

/// One candidate image result, with the body bytes the attempt transferred.
///
/// `consumed: None` means the read failed in a way that leaves the remaining
/// aggregate budget unverifiable, so discovery must stop instead of assuming
/// the failed candidate was free.
enum CandidateOutcome {
    Icon(NormalizedIcon),
    Failed {
        error: IconFetchError,
        consumed: Option<u64>,
    },
}

async fn fetch_candidate(
    policy: &TransportPolicy,
    resolver: &ResolverHandle,
    raw_url: &str,
    budget: u64,
) -> CandidateOutcome {
    let target = match parse_target(raw_url) {
        Ok(target) => target,
        Err(error) => {
            return CandidateOutcome::Failed {
                error,
                consumed: Some(0),
            }
        }
    };
    let addresses = match resolve_addresses(&target, policy, resolver).await {
        Ok(addresses) => addresses,
        Err(error) => {
            return CandidateOutcome::Failed {
                error,
                consumed: Some(0),
            }
        }
    };
    let client = match build_client(&target, &addresses, policy) {
        Ok(client) => client,
        Err(error) => {
            return CandidateOutcome::Failed {
                error,
                consumed: Some(0),
            }
        }
    };
    let response = match client.get(target.url.clone()).send().await {
        Ok(response) => response,
        Err(error) => {
            return CandidateOutcome::Failed {
                error: map_request_error(error, target.url.scheme() == "https"),
                consumed: Some(0),
            }
        }
    };
    let status = response.status();
    if !status.is_success() {
        return CandidateOutcome::Failed {
            error: IconFetchError::Http(status.as_u16()),
            consumed: Some(0),
        };
    }
    if response
        .content_length()
        .is_some_and(|length| length > budget)
    {
        return CandidateOutcome::Failed {
            error: IconFetchError::TooLarge,
            consumed: Some(0),
        };
    }
    let bytes = match read_body(response, budget).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return CandidateOutcome::Failed {
                error,
                consumed: None,
            }
        }
    };
    let consumed = bytes.len() as u64;
    match normalize_icon(&bytes) {
        Ok(icon) => CandidateOutcome::Icon(icon),
        Err(error) => CandidateOutcome::Failed {
            error,
            consumed: Some(consumed),
        },
    }
}

async fn discover_favicon(
    policy: &TransportPolicy,
    resolver: &ResolverHandle,
    raw_url: &str,
    diagnostics: &FaviconDiagnostics,
) -> Result<NormalizedIcon, IconFetchError> {
    // One page request, then at most two declared candidates under one
    // already-running deadline. The page body is not part of the image budget.
    diagnostics.record(FaviconTrace::PageFetch);
    let page = match fetch_bytes(policy, resolver, raw_url, MAX_PAGE_BYTES).await {
        Ok(page) => page,
        Err(error) => {
            report_page_fetch_error(diagnostics, &error);
            return Err(error);
        }
    };
    let candidates = crate::icon_discovery::declared_icon_urls(&page, raw_url);
    if candidates.is_empty() {
        diagnostics.record(FaviconTrace::NoDeclaration);
        return Err(IconFetchError::NoIconDeclared);
    }

    let mut remaining = policy.max_bytes;
    let mut last_error = IconFetchError::NoIconDeclared;
    for candidate in candidates.into_iter().take(MAX_DISCOVERY_IMAGES) {
        if remaining == 0 {
            diagnostics.record(FaviconTrace::CandidateFetchFailed);
            return Err(IconFetchError::TooLarge);
        }
        diagnostics.record(FaviconTrace::CandidateFetch);
        match fetch_candidate(policy, resolver, &candidate, remaining).await {
            CandidateOutcome::Icon(icon) => {
                diagnostics.record(FaviconTrace::Ready);
                return Ok(icon);
            }
            CandidateOutcome::Failed {
                error,
                consumed: Some(consumed),
            } => {
                remaining = remaining.saturating_sub(consumed);
                report_candidate_error(diagnostics, &error);
                last_error = error;
            }
            CandidateOutcome::Failed {
                error,
                consumed: None,
            } => {
                // A partial or over-budget body cannot be charged accurately.
                report_candidate_error(diagnostics, &error);
                return Err(error);
            }
        }
    }
    Err(last_error)
}

/// Reports the existing page-fetch failure line with one fixed reason.
///
/// A deadline terminal is reported once by the worker that owns the shared
/// bound; a stage already emitted above identifies where it stopped. Any
/// non-deadline error that cannot come from the page request keeps the
/// existing reason-free line.
fn report_page_fetch_error(diagnostics: &FaviconDiagnostics, error: &IconFetchError) {
    if *error == IconFetchError::Deadline {
        return;
    }
    match PageFetchFailureReason::from_error(error) {
        Some(reason) => diagnostics.record_page_fetch_failure(reason),
        None => diagnostics.record(FaviconTrace::PageFetchFailed),
    }
}

fn report_candidate_error(diagnostics: &FaviconDiagnostics, error: &IconFetchError) {
    if *error == IconFetchError::Deadline {
        return;
    }
    let stage = match error {
        IconFetchError::Icon(_) => FaviconTrace::DecodeFailed,
        _ => FaviconTrace::CandidateFetchFailed,
    };
    diagnostics.record(stage);
}

async fn read_body(
    mut response: reqwest::Response,
    max_bytes: u64,
) -> Result<Vec<u8>, IconFetchError> {
    let capacity = response.content_length().unwrap_or(0).min(max_bytes) as usize;
    let mut bytes = Vec::with_capacity(capacity);
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            IconFetchError::Deadline
        } else {
            IconFetchError::Network
        }
    })? {
        let next_len = bytes.len() as u64 + chunk.len() as u64;
        if next_len > max_bytes {
            return Err(IconFetchError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn map_request_error(error: reqwest::Error, https: bool) -> IconFetchError {
    if error.is_timeout() {
        IconFetchError::Deadline
    } else if error.is_connect() && https {
        IconFetchError::Tls
    } else {
        IconFetchError::Network
    }
}

#[cfg(test)]
pub(crate) use tests::PageFixture;

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use image::ImageEncoder;
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
        KeyUsagePurpose,
    };
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    use super::*;

    const TEST_DEADLINE: Duration = Duration::from_millis(400);
    const TEST_HOST: &str = "pinned.test";

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(
                pixels.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .expect("encode png");
        bytes
    }

    fn http_response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n",
            body.len(),
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    fn redirect_response(location: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .into_bytes()
    }

    fn declared_oversize_response() -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_IMAGE_BYTES + 1,
        )
        .into_bytes()
    }

    struct TestCertificate {
        ca: reqwest::Certificate,
        server_cert: CertificateDer<'static>,
        server_key: PrivateKeyDer<'static>,
    }

    fn test_certificate(san: &str) -> TestCertificate {
        test_certificate_names(&[san])
    }

    fn test_certificate_names(names: &[&str]) -> TestCertificate {
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("ca params");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "turbo-launcher test CA");
        let ca_key = KeyPair::generate().expect("ca key");
        let ca_certificate = ca_params.self_signed(&ca_key).expect("ca certificate");

        let names: Vec<String> = names.iter().map(|name| (*name).to_string()).collect();
        let mut server_params = CertificateParams::new(names).expect("server params");
        server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        server_params
            .distinguished_name
            .push(DnType::CommonName, "turbo-launcher test server");
        let server_key = KeyPair::generate().expect("server key");
        let server_certificate = server_params
            .signed_by(&server_key, &ca_certificate, &ca_key)
            .expect("server certificate");

        TestCertificate {
            ca: reqwest::Certificate::from_der(ca_certificate.der().as_ref()).expect("reqwest ca"),
            server_cert: server_certificate.der().clone(),
            server_key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server_key.serialize_der())),
        }
    }

    fn tls_config(certificate: &TestCertificate) -> Arc<rustls::ServerConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.server_cert.clone()],
                certificate.server_key.clone_key(),
            )
            .expect("server certificate");
        Arc::new(config)
    }

    enum Reply {
        Raw(Vec<u8>),
        Sequence(Vec<Vec<u8>>),
        PageThenStall(Vec<u8>, Duration),
        ChunkedOversize,
        Stall(Duration),
        StallBody(Duration),
    }

    struct FixtureServer {
        address: SocketAddr,
        requests: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl FixtureServer {
        fn spawn_tls(reply: Reply, certificate: &TestCertificate) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
            Self::spawn(listener, reply, Some(tls_config(certificate)))
        }

        fn spawn_plain(reply: Reply) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
            Self::spawn(listener, reply, None)
        }

        fn spawn(
            listener: TcpListener,
            reply: Reply,
            tls: Option<Arc<rustls::ServerConfig>>,
        ) -> Self {
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let address = listener.local_addr().expect("fixture address");
            let requests = Arc::new(AtomicUsize::new(0));
            let served = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let requests_for_thread = requests.clone();
            let served_for_thread = served.clone();
            let stop_for_thread = stop.clone();

            let handle = thread::spawn(move || {
                while !stop_for_thread.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            requests_for_thread.fetch_add(1, Ordering::SeqCst);
                            let index = served_for_thread.fetch_add(1, Ordering::SeqCst);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                            match &tls {
                                Some(config) => {
                                    let Ok(connection) =
                                        rustls::ServerConnection::new(config.clone())
                                    else {
                                        continue;
                                    };
                                    let mut stream = rustls::StreamOwned::new(connection, stream);
                                    serve_one(&mut stream, &reply, index);
                                }
                                None => {
                                    let mut stream = stream;
                                    serve_one(&mut stream, &reply, index);
                                }
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                address,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn url(&self, scheme: &str, path: &str) -> String {
            format!("{scheme}://{TEST_HOST}:{}{path}", self.address.port())
        }
    }

    impl Drop for FixtureServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn serve_one(stream: &mut (impl Read + Write), reply: &Reply, index: usize) {
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n")
                        || request.len() > 8192
                    {
                        break;
                    }
                }
                Err(_) => return,
            }
        }

        match reply {
            Reply::Raw(bytes) => {
                let _ = stream.write_all(bytes);
            }
            Reply::Sequence(replies) => {
                if let Some(bytes) = replies.get(index).or_else(|| replies.last()) {
                    let _ = stream.write_all(bytes);
                }
            }
            Reply::PageThenStall(page, duration) => {
                if index == 0 {
                    let _ = stream.write_all(page);
                } else {
                    thread::sleep(*duration);
                }
            }
            Reply::ChunkedOversize => {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                );
                let chunk = vec![b'a'; 16 * 1024];
                let mut sent = 0u64;
                while sent <= MAX_IMAGE_BYTES {
                    let size = chunk.len() as u64;
                    if write!(stream, "{size:x}\r\n").is_err()
                        || stream.write_all(&chunk).is_err()
                        || stream.write_all(b"\r\n").is_err()
                    {
                        return;
                    }
                    sent += size;
                }
                let _ = stream.write_all(b"0\r\n\r\n");
            }
            Reply::Stall(duration) => {
                thread::sleep(*duration);
            }
            Reply::StallBody(duration) => {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
                thread::sleep(*duration);
            }
        }
        let _ = stream.flush();
    }

    const CDN_HOST: &str = "cdn.test";

    fn fixture_resolver(host: &str, _port: u16) -> Result<Vec<IpAddr>, IconFetchError> {
        match host {
            TEST_HOST | CDN_HOST => Ok(vec![IpAddr::from([127, 0, 0, 1])]),
            _ => Err(IconFetchError::ResolveFailed),
        }
    }

    static BLOCKING_ACTIVE: AtomicUsize = AtomicUsize::new(0);
    static BLOCKING_MAX: AtomicUsize = AtomicUsize::new(0);
    static BLOCKING_RELEASE: Mutex<bool> = Mutex::new(false);
    static BLOCKING_RELEASED: Condvar = Condvar::new();

    fn blocking_resolver(host: &str, _port: u16) -> Result<Vec<IpAddr>, IconFetchError> {
        if host != TEST_HOST {
            return Err(IconFetchError::ResolveFailed);
        }
        let active = BLOCKING_ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
        BLOCKING_MAX.fetch_max(active, Ordering::SeqCst);
        let mut released = BLOCKING_RELEASE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !*released {
            released = BLOCKING_RELEASED
                .wait(released)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        drop(released);
        BLOCKING_ACTIVE.fetch_sub(1, Ordering::SeqCst);
        Ok(vec![IpAddr::from([127, 0, 0, 1])])
    }

    struct ResolverRelease;

    impl Drop for ResolverRelease {
        fn drop(&mut self) {
            let mut released = BLOCKING_RELEASE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *released = true;
            drop(released);
            BLOCKING_RELEASED.notify_all();
        }
    }

    fn test_worker(policy: TransportPolicy) -> IconHttpWorker {
        IconHttpWorker::spawn_with_policy_and_diagnostics(policy, FaviconDiagnostics::default())
    }

    fn fetch_with_policy(
        policy: TransportPolicy,
        url: String,
    ) -> Result<NormalizedIcon, IconFetchError> {
        let worker = test_worker(policy);
        worker.submit(1, url).expect("submit");
        match worker
            .events
            .recv_timeout(Duration::from_secs(5))
            .expect("worker event")
        {
            IconFetchEvent::Completed { ticket, result } => {
                assert_eq!(ticket, 1);
                result
            }
        }
    }

    fn fetch(
        server: &FixtureServer,
        certificate: Option<&TestCertificate>,
        scheme: &str,
        path: &str,
    ) -> Result<NormalizedIcon, IconFetchError> {
        fetch_with_policy(
            TransportPolicy::fixture(
                TEST_DEADLINE,
                MAX_IMAGE_BYTES,
                certificate.map(|certificate| certificate.ca.clone()),
                Some(fixture_resolver),
            ),
            server.url(scheme, path),
        )
    }

    fn discover_with_policy(
        policy: TransportPolicy,
        url: String,
    ) -> Result<NormalizedIcon, IconFetchError> {
        let worker = test_worker(policy);
        worker.submit_discovery(1, url.clone()).expect("submit");
        match worker
            .discovery_events
            .recv_timeout(Duration::from_secs(5))
            .expect("worker event")
        {
            IconDiscoveryEvent::Completed {
                ticket,
                url: event_url,
                result,
            } => {
                assert_eq!(ticket, 1);
                assert_eq!(event_url, url);
                result
            }
        }
    }

    fn discover(
        server: &FixtureServer,
        certificate: Option<&TestCertificate>,
        scheme: &str,
        path: &str,
    ) -> Result<NormalizedIcon, IconFetchError> {
        discover_with_policy(
            TransportPolicy::fixture(
                TEST_DEADLINE,
                MAX_IMAGE_BYTES,
                certificate.map(|certificate| certificate.ca.clone()),
                Some(fixture_resolver),
            ),
            server.url(scheme, path),
        )
    }

    fn html_page(head: &str) -> Vec<u8> {
        format!("<!doctype html><html><head>{head}</head><body></body></html>").into_bytes()
    }

    fn bind_fixture() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
        let address = listener.local_addr().expect("fixture address");
        (listener, address)
    }

    #[test]
    fn production_policy_keeps_the_approved_bounds() {
        let policy = TransportPolicy::production();
        assert!(!policy.allow_private_addresses);
        assert_eq!(policy.deadline, REQUEST_DEADLINE);
        assert_eq!(policy.max_bytes, MAX_IMAGE_BYTES);
        assert!(policy.extra_roots.is_empty());
        assert_eq!(MAX_IMAGE_BYTES, 2 * 1024 * 1024);
        assert_eq!(MAX_PAGE_BYTES, 256 * 1024);
        assert_eq!(MAX_DISCOVERY_IMAGES, 2);
        assert_eq!(REQUEST_DEADLINE, Duration::from_secs(8));
    }

    #[test]
    fn rejects_non_http_credentialed_and_portless_destinations() {
        for raw in [
            "file:///tmp/a.png",
            "javascript:alert(1)",
            "https://user:pass@example.com/a.png",
            "https://example.com:0/a.png",
            "ftp://example.com/a.png",
            "https://",
            "not a url",
        ] {
            assert_eq!(
                parse_target(raw),
                Err(IconFetchError::InvalidUrl),
                "input: {raw}",
            );
        }

        let target = parse_target(" HTTPS://Example.COM/a.png#frag ").expect("valid target");
        assert_eq!(target.url.as_str(), "https://example.com/a.png");
        assert_eq!(target.host, "example.com");
        assert_eq!(target.port, 443);
        assert!(target.ip.is_none());
    }

    #[test]
    fn admits_only_globally_routable_addresses() {
        for private in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            let address: IpAddr = private.parse().expect("address");
            assert!(!is_allowed_address(address, false), "address: {private}",);
        }

        for public in ["1.1.1.1", "8.8.8.8", "93.184.216.34"] {
            let address: IpAddr = public.parse().expect("address");
            assert!(is_allowed_address(address, false), "address: {public}");
        }

        for private_v6 in [
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "2001:db8::1",
            "2002::1",
            "2001::1",
            "2001:2::1",
            "64:ff9b::1",
            "100::1",
            "3fff::1",
            "ff02::1",
            "::ffff:127.0.0.1",
        ] {
            let address: IpAddr = private_v6.parse().expect("address");
            assert!(!is_allowed_address(address, false), "address: {private_v6}",);
        }

        assert!(is_allowed_address(
            "2606:4700:4700::1111".parse().expect("address"),
            false,
        ));
        assert!(
            is_allowed_address("127.0.0.1".parse().expect("address"), true),
            "the test-only fixture policy may use loopback",
        );
    }

    #[test]
    fn resolution_fails_closed_when_any_address_is_not_public() {
        assert_eq!(
            validate_resolved_addresses(vec!["127.0.0.1".parse().expect("address")], false),
            Err(IconFetchError::NotPublic),
        );
        assert_eq!(
            validate_resolved_addresses(
                vec![
                    "1.1.1.1".parse().expect("public address"),
                    "127.0.0.1".parse().expect("private address"),
                ],
                false,
            ),
            Err(IconFetchError::NotPublic),
        );
        assert_eq!(
            validate_resolved_addresses(Vec::new(), false),
            Err(IconFetchError::ResolveFailed),
        );
        assert!(validate_resolved_addresses(
            vec!["1.1.1.1".parse().expect("public address")],
            false,
        )
        .is_ok());
    }

    #[test]
    fn production_worker_refuses_loopback_before_connecting() {
        let result = fetch_with_policy(
            TransportPolicy::production(),
            "http://127.0.0.1:9/icon.png".to_string(),
        );
        assert_eq!(result, Err(IconFetchError::NotPublic));
    }

    #[test]
    fn resolver_lifetime_is_bounded_to_one_in_flight_lookup() {
        {
            let mut released = BLOCKING_RELEASE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *released = false;
        }
        BLOCKING_ACTIVE.store(0, Ordering::SeqCst);
        BLOCKING_MAX.store(0, Ordering::SeqCst);
        let release = ResolverRelease;

        let certificate = test_certificate(TEST_HOST);
        let server = FixtureServer::spawn_tls(
            Reply::Raw(http_response("200 OK", "image/png", &png_bytes(2, 2))),
            &certificate,
        );
        let (idle_sender, idle_receiver) = mpsc::channel();
        let mut policy = TransportPolicy::fixture(
            Duration::from_millis(100),
            MAX_IMAGE_BYTES,
            Some(certificate.ca.clone()),
            Some(blocking_resolver),
        );
        policy.idle = Some(idle_sender);
        let worker = test_worker(policy);

        worker
            .submit(1, server.url("https", "/one.png"))
            .expect("first submit");
        match worker
            .events
            .recv_timeout(Duration::from_secs(2))
            .expect("first event")
        {
            IconFetchEvent::Completed { ticket, result } => {
                assert_eq!(ticket, 1);
                assert_eq!(result, Err(IconFetchError::Deadline));
            }
        }

        worker
            .submit(2, server.url("https", "/two.png"))
            .expect("second submit");
        match worker
            .events
            .recv_timeout(Duration::from_secs(2))
            .expect("second event")
        {
            IconFetchEvent::Completed { ticket, result } => {
                assert_eq!(ticket, 2);
                assert_eq!(result, Err(IconFetchError::ResolverBusy));
            }
        }
        assert_eq!(
            BLOCKING_MAX.load(Ordering::SeqCst),
            1,
            "only one blocking resolver call may be in flight",
        );

        drop(release);
        idle_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("resolver idle signal after the in-flight flag clears");
        worker
            .submit(3, server.url("https", "/three.png"))
            .expect("third submit");
        match worker
            .events
            .recv_timeout(Duration::from_secs(2))
            .expect("third event")
        {
            IconFetchEvent::Completed { ticket, result } => {
                assert_eq!(ticket, 3);
                assert!(result.is_ok(), "resolver should recover: {result:?}");
            }
        }
        assert_eq!(BLOCKING_ACTIVE.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn positive_tls_route_uses_the_pinned_address_and_normalizes_png() {
        let certificate = test_certificate(TEST_HOST);
        let server = FixtureServer::spawn_tls(
            Reply::Raw(http_response("200 OK", "image/png", &png_bytes(8, 6))),
            &certificate,
        );

        let icon = fetch(&server, Some(&certificate), "https", "/icon.png").expect("fetched icon");
        assert_eq!((icon.width, icon.height), (8, 6));
        assert_eq!(&icon.bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn plain_http_route_is_bounded_and_normalized() {
        let server = FixtureServer::spawn_plain(Reply::Raw(http_response(
            "200 OK",
            "image/png",
            &png_bytes(3, 4),
        )));

        let icon = fetch(&server, None, "http", "/icon.png").expect("fetched icon");
        assert_eq!((icon.width, icon.height), (3, 4));
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn tls_name_mismatch_is_refused() {
        let certificate = test_certificate("other.test");
        let server = FixtureServer::spawn_tls(
            Reply::Raw(http_response("200 OK", "image/png", &png_bytes(2, 2))),
            &certificate,
        );

        assert_eq!(
            fetch(&server, Some(&certificate), "https", "/icon.png"),
            Err(IconFetchError::Tls),
        );
    }

    #[test]
    fn untrusted_certificate_is_refused() {
        let certificate = test_certificate(TEST_HOST);
        let server = FixtureServer::spawn_tls(
            Reply::Raw(http_response("200 OK", "image/png", &png_bytes(2, 2))),
            &certificate,
        );

        assert_eq!(
            fetch(&server, None, "https", "/icon.png"),
            Err(IconFetchError::Tls),
        );
    }

    #[test]
    fn redirect_is_refused_without_following() {
        let certificate = test_certificate(TEST_HOST);
        let server =
            FixtureServer::spawn_tls(Reply::Raw(redirect_response("/other.png")), &certificate);

        assert_eq!(
            fetch(&server, Some(&certificate), "https", "/icon.png"),
            Err(IconFetchError::Http(302)),
        );
        assert_eq!(
            server.requests.load(Ordering::SeqCst),
            1,
            "the redirect target must never be requested",
        );
    }

    #[test]
    fn declared_oversize_body_is_refused_before_reading() {
        let certificate = test_certificate(TEST_HOST);
        let server =
            FixtureServer::spawn_tls(Reply::Raw(declared_oversize_response()), &certificate);

        assert_eq!(
            fetch(&server, Some(&certificate), "https", "/icon.png"),
            Err(IconFetchError::TooLarge),
        );
    }

    #[test]
    fn streamed_oversize_body_is_refused() {
        let certificate = test_certificate(TEST_HOST);
        let server = FixtureServer::spawn_tls(Reply::ChunkedOversize, &certificate);

        assert_eq!(
            fetch_with_policy(
                TransportPolicy::fixture(
                    TEST_DEADLINE,
                    64 * 1024,
                    Some(certificate.ca.clone()),
                    Some(fixture_resolver),
                ),
                server.url("https", "/icon.png"),
            ),
            Err(IconFetchError::TooLarge),
        );
    }

    #[test]
    fn deadline_stops_a_stalled_response() {
        let certificate = test_certificate(TEST_HOST);
        let server =
            FixtureServer::spawn_tls(Reply::Stall(Duration::from_millis(600)), &certificate);

        let result = fetch_with_policy(
            TransportPolicy::fixture(
                Duration::from_millis(100),
                MAX_IMAGE_BYTES,
                Some(certificate.ca.clone()),
                Some(fixture_resolver),
            ),
            server.url("https", "/icon.png"),
        );
        assert_eq!(result, Err(IconFetchError::Deadline));
    }

    #[test]
    fn deadline_stops_a_stalled_body() {
        let certificate = test_certificate(TEST_HOST);
        let server =
            FixtureServer::spawn_tls(Reply::StallBody(Duration::from_millis(600)), &certificate);

        let result = fetch_with_policy(
            TransportPolicy::fixture(
                Duration::from_millis(100),
                MAX_IMAGE_BYTES,
                Some(certificate.ca.clone()),
                Some(fixture_resolver),
            ),
            server.url("https", "/icon.png"),
        );
        assert_eq!(result, Err(IconFetchError::Deadline));
    }

    #[test]
    fn non_image_and_http_error_responses_are_refused() {
        let certificate = test_certificate(TEST_HOST);
        let invalid = FixtureServer::spawn_tls(
            Reply::Raw(http_response("200 OK", "image/png", b"not an image")),
            &certificate,
        );
        assert_eq!(
            fetch(&invalid, Some(&certificate), "https", "/icon.png"),
            Err(IconFetchError::Icon(icons::IconError::DecodeFailed)),
        );

        let failed = FixtureServer::spawn_tls(
            Reply::Raw(http_response(
                "500 Internal Server Error",
                "text/plain",
                b"nope",
            )),
            &certificate,
        );
        assert_eq!(
            fetch(&failed, Some(&certificate), "https", "/icon.png"),
            Err(IconFetchError::Http(500)),
        );
    }

    static PROXY_LOCK: Mutex<()> = Mutex::new(());

    struct EnvRestore(Vec<(String, Option<String>)>);

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn proxy_environment_is_ignored() {
        let _guard = PROXY_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keys = [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ];
        let saved = keys
            .iter()
            .map(|key| (key.to_string(), std::env::var(key).ok()))
            .collect();
        let _restore = EnvRestore(saved);
        for key in keys {
            std::env::set_var(key, "http://127.0.0.1:1");
        }

        let certificate = test_certificate(TEST_HOST);
        let server = FixtureServer::spawn_tls(
            Reply::Raw(http_response("200 OK", "image/png", &png_bytes(3, 3))),
            &certificate,
        );
        let result = fetch(&server, Some(&certificate), "https", "/icon.png");
        assert!(
            result.is_ok(),
            "the explicit no-proxy client must ignore proxy variables: {result:?}",
        );
    }

    #[test]
    fn declared_lookup_fetches_one_page_then_the_first_icon() {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="icon" href="https://{TEST_HOST}:{}/icon.png">"#,
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![
                http_response("200 OK", "text/html", &page),
                http_response("200 OK", "image/png", &png_bytes(8, 6)),
            ]),
            Some(tls_config(&certificate)),
        );

        let icon = discover(&server, Some(&certificate), "https", "/page").expect("icon");
        assert_eq!((icon.width, icon.height), (8, 6));
        assert_eq!(&icon.bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn declared_lookup_stops_after_the_page_when_nothing_is_declared() {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="stylesheet" href="https://{TEST_HOST}:{}/style.css">"#,
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![http_response("200 OK", "text/html", &page)]),
            Some(tls_config(&certificate)),
        );

        assert_eq!(
            discover(&server, Some(&certificate), "https", "/page"),
            Err(IconFetchError::NoIconDeclared),
        );
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn declared_lookup_tries_the_second_candidate_after_a_decode_failure() {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="icon" href="https://{TEST_HOST}:{}/bad.png">
               <link rel="icon" href="https://{TEST_HOST}:{}/good.png">"#,
            address.port(),
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![
                http_response("200 OK", "text/html", &page),
                http_response("200 OK", "image/png", b"not an image"),
                http_response("200 OK", "image/png", &png_bytes(4, 5)),
            ]),
            Some(tls_config(&certificate)),
        );

        let icon = discover(&server, Some(&certificate), "https", "/page").expect("second icon");
        assert_eq!((icon.width, icon.height), (4, 5));
        assert_eq!(server.requests.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn declared_lookup_refuses_a_page_redirect_without_following_it() {
        let certificate = test_certificate(TEST_HOST);
        let server = FixtureServer::spawn_tls(
            Reply::Sequence(vec![redirect_response("/elsewhere")]),
            &certificate,
        );

        assert_eq!(
            discover(&server, Some(&certificate), "https", "/page"),
            Err(IconFetchError::Http(302)),
        );
        assert_eq!(
            server.requests.load(Ordering::SeqCst),
            1,
            "the redirect target must never be requested",
        );
    }

    #[test]
    fn declared_lookup_refuses_an_image_redirect_and_uses_the_next_candidate() {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="icon" href="https://{TEST_HOST}:{}/redirected.png">
               <link rel="icon" href="https://{TEST_HOST}:{}/good.png">"#,
            address.port(),
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![
                http_response("200 OK", "text/html", &page),
                redirect_response("/other.png"),
                http_response("200 OK", "image/png", &png_bytes(3, 3)),
            ]),
            Some(tls_config(&certificate)),
        );

        let icon = discover(&server, Some(&certificate), "https", "/page").expect("second icon");
        assert_eq!((icon.width, icon.height), (3, 3));
        assert_eq!(
            server.requests.load(Ordering::SeqCst),
            3,
            "the page and both candidates only; no redirect follow",
        );
    }

    #[test]
    fn declared_lookup_honors_one_total_deadline() {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="icon" href="https://{TEST_HOST}:{}/icon.png">"#,
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::PageThenStall(
                http_response("200 OK", "text/html", &page),
                Duration::from_millis(600),
            ),
            Some(tls_config(&certificate)),
        );

        let result = discover_with_policy(
            TransportPolicy::fixture(
                Duration::from_millis(150),
                MAX_IMAGE_BYTES,
                Some(certificate.ca.clone()),
                Some(fixture_resolver),
            ),
            server.url("https", "/page"),
        );
        assert_eq!(result, Err(IconFetchError::Deadline));
        assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn declared_page_body_is_bounded_before_parsing() {
        let certificate = test_certificate(TEST_HOST);
        let oversized = vec![b' '; MAX_PAGE_BYTES as usize + 1];
        let server = FixtureServer::spawn_tls(
            Reply::Sequence(vec![http_response("200 OK", "text/html", &oversized)]),
            &certificate,
        );

        assert_eq!(
            discover(&server, Some(&certificate), "https", "/page"),
            Err(IconFetchError::TooLarge),
        );
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn declared_image_budget_is_aggregate_and_never_reset() {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="icon" href="https://{TEST_HOST}:{}/one.png">
               <link rel="icon" href="https://{TEST_HOST}:{}/two.png">"#,
            address.port(),
            address.port(),
        ));
        let first = vec![b'a'; 20 * 1024];
        let second = vec![b'b'; 20 * 1024];
        let server = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![
                http_response("200 OK", "text/html", &page),
                http_response("200 OK", "image/png", &first),
                http_response("200 OK", "image/png", &second),
            ]),
            Some(tls_config(&certificate)),
        );

        let result = discover_with_policy(
            TransportPolicy::fixture(
                TEST_DEADLINE,
                32 * 1024,
                Some(certificate.ca.clone()),
                Some(fixture_resolver),
            ),
            server.url("https", "/page"),
        );
        assert_eq!(result, Err(IconFetchError::TooLarge));
        assert_eq!(
            server.requests.load(Ordering::SeqCst),
            3,
            "the page and at most two candidates",
        );
    }

    #[test]
    fn declared_lookup_stops_when_a_failed_body_cannot_be_charged() {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="icon" href="https://{TEST_HOST}:{}/truncated.png">
               <link rel="icon" href="https://{TEST_HOST}:{}/never.png">"#,
            address.port(),
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![
                http_response("200 OK", "text/html", &page),
                // A body that ends before its declared length cannot be
                // charged accurately, so no later candidate may run.
                [
                    b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n".to_vec(),
                    vec![b'x'; 100],
                ]
                .concat(),
                http_response("200 OK", "image/png", &png_bytes(2, 2)),
            ]),
            Some(tls_config(&certificate)),
        );

        assert_eq!(
            discover(&server, Some(&certificate), "https", "/page"),
            Err(IconFetchError::Network),
        );
        assert_eq!(
            server.requests.load(Ordering::SeqCst),
            2,
            "only the page and the unverifiable candidate may be requested",
        );
    }

    #[test]
    fn declared_lookup_admits_an_independently_validated_cross_origin_icon() {
        let certificate = test_certificate_names(&[TEST_HOST, CDN_HOST]);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<base href="https://{CDN_HOST}:{}/assets/">
               <link rel="icon" href="icon.png">"#,
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![
                http_response("200 OK", "text/html", &page),
                http_response("200 OK", "image/png", &png_bytes(7, 7)),
            ]),
            Some(tls_config(&certificate)),
        );

        let icon = discover_with_policy(
            TransportPolicy::fixture(
                TEST_DEADLINE,
                MAX_IMAGE_BYTES,
                Some(certificate.ca.clone()),
                Some(fixture_resolver),
            ),
            server.url("https", "/page"),
        )
        .expect("cross-origin icon");
        assert_eq!((icon.width, icon.height), (7, 7));
        assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn direct_and_discovery_jobs_keep_distinct_event_streams() {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="icon" href="https://{TEST_HOST}:{}/declared.png">"#,
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![
                http_response("200 OK", "image/png", &png_bytes(2, 2)),
                http_response("200 OK", "text/html", &page),
                http_response("200 OK", "image/png", &png_bytes(6, 6)),
            ]),
            Some(tls_config(&certificate)),
        );
        let worker = test_worker(TransportPolicy::fixture(
            TEST_DEADLINE,
            MAX_IMAGE_BYTES,
            Some(certificate.ca.clone()),
            Some(fixture_resolver),
        ));

        worker
            .submit(7, server.url("https", "/direct.png"))
            .expect("direct submit");
        worker
            .submit_discovery(7, server.url("https", "/page"))
            .expect("discovery submit");

        match worker
            .events
            .recv_timeout(Duration::from_secs(5))
            .expect("direct event")
        {
            IconFetchEvent::Completed { ticket, result } => {
                assert_eq!(ticket, 7);
                assert!(result.is_ok());
            }
        }
        match worker
            .discovery_events
            .recv_timeout(Duration::from_secs(5))
            .expect("discovery event")
        {
            IconDiscoveryEvent::Completed {
                ticket,
                url,
                result,
            } => {
                assert_eq!(ticket, 7);
                assert_eq!(url, server.url("https", "/page"));
                let icon = result.expect("declared icon");
                assert_eq!((icon.width, icon.height), (6, 6));
            }
        }
        assert_eq!(server.requests.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn declared_lookup_refuses_a_non_public_page_before_connecting() {
        assert_eq!(
            discover_with_policy(
                TransportPolicy::production(),
                "http://127.0.0.1:9/".to_string(),
            ),
            Err(IconFetchError::NotPublic),
        );
    }

    #[test]
    fn a_declared_candidate_uses_the_same_public_only_check() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let policy = TransportPolicy::production();
        let resolver = ResolverHandle::spawn(policy.resolver());
        let outcome = runtime.block_on(fetch_candidate(
            &policy,
            &resolver,
            "http://127.0.0.1:9/icon.png",
            MAX_IMAGE_BYTES,
        ));
        assert!(
            matches!(
                outcome,
                CandidateOutcome::Failed {
                    error: IconFetchError::NotPublic,
                    consumed: Some(0),
                }
            ),
            "a candidate must be validated like the page",
        );
    }

    fn discover_with_diagnostics(
        policy: TransportPolicy,
        url: String,
        diagnostics: FaviconDiagnostics,
    ) -> Result<NormalizedIcon, IconFetchError> {
        let worker = IconHttpWorker::spawn_with_policy_and_diagnostics(policy, diagnostics);
        worker.submit_discovery(1, url).expect("submit");
        match worker
            .discovery_events
            .recv_timeout(Duration::from_secs(5))
            .expect("worker event")
        {
            IconDiscoveryEvent::Completed { result, .. } => result,
        }
    }

    fn bad_then_good_candidate_server() -> (TestCertificate, FixtureServer) {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="icon" href="https://{TEST_HOST}:{}/bad.png">
               <link rel="icon" href="https://{TEST_HOST}:{}/good.png">"#,
            address.port(),
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![
                http_response("200 OK", "text/html", &page),
                http_response("200 OK", "image/png", b"not an image"),
                http_response("200 OK", "image/png", &png_bytes(4, 5)),
            ]),
            Some(tls_config(&certificate)),
        );
        (certificate, server)
    }

    fn fixture_lookup_policy(certificate: &TestCertificate) -> TransportPolicy {
        TransportPolicy::fixture(
            TEST_DEADLINE,
            MAX_IMAGE_BYTES,
            Some(certificate.ca.clone()),
            Some(fixture_resolver),
        )
    }

    fn page_error_server(certificate: &TestCertificate) -> FixtureServer {
        FixtureServer::spawn_tls(
            Reply::Sequence(vec![http_response(
                "500 Internal Server Error",
                "text/html",
                b"",
            )]),
            certificate,
        )
    }

    pub(crate) struct PageFixture {
        server: FixtureServer,
        certificate: TestCertificate,
    }

    impl PageFixture {
        pub(crate) fn two_ready_flows() -> Self {
            let certificate = test_certificate(TEST_HOST);
            let (listener, address) = bind_fixture();
            let page = html_page(&format!(
                r#"<link rel="icon" href="https://{TEST_HOST}:{}/icon.png">"#,
                address.port(),
            ));
            let replies = vec![
                http_response("200 OK", "text/html", &page),
                http_response("200 OK", "image/png", &png_bytes(8, 6)),
                http_response("200 OK", "text/html", &page),
                http_response("200 OK", "image/png", &png_bytes(8, 6)),
            ];
            let server = FixtureServer::spawn(
                listener,
                Reply::Sequence(replies),
                Some(tls_config(&certificate)),
            );
            Self {
                server,
                certificate,
            }
        }

        pub(crate) fn url(&self) -> String {
            self.server.url("https", "/page")
        }

        pub(crate) fn worker(&self, diagnostics: FaviconDiagnostics) -> IconHttpWorker {
            IconHttpWorker::spawn_with_policy_and_diagnostics(
                fixture_lookup_policy(&self.certificate),
                diagnostics,
            )
        }
    }

    #[test]
    fn the_favicon_trace_requires_the_exact_opt_in_value() {
        assert!(FaviconDiagnostics::from_flag(Some("1")).enabled);

        for value in [
            None,
            Some(""),
            Some("0"),
            Some("true"),
            Some("01"),
            Some(" 1"),
        ] {
            assert!(
                !FaviconDiagnostics::from_flag(value).enabled,
                "value: {value:?}",
            );
        }
    }

    #[test]
    fn the_favicon_trace_is_silent_when_disabled() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let diagnostics = FaviconDiagnostics {
            enabled: false,
            recording: Some(lines.clone()),
        };

        for event in FaviconTrace::ALL {
            diagnostics.record(event);
        }
        for reason in PageFetchFailureReason::ALL {
            diagnostics.record_page_fetch_failure(reason);
        }

        assert!(lines.lock().expect("trace lines").is_empty());
    }

    #[test]
    fn the_favicon_trace_prints_only_allowlisted_fixed_labels() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let diagnostics = FaviconDiagnostics {
            enabled: true,
            recording: Some(lines.clone()),
        };

        for event in FaviconTrace::ALL {
            diagnostics.record(event);
        }
        for reason in PageFetchFailureReason::ALL {
            diagnostics.record_page_fetch_failure(reason);
        }

        let lines = lines.lock().expect("trace lines");
        assert_eq!(
            lines.len(),
            FaviconTrace::ALL.len() + PageFetchFailureReason::ALL.len(),
        );
        for line in lines.iter() {
            let body = line
                .strip_prefix(FAVICON_TRACE_PREFIX)
                .unwrap_or_else(|| panic!("prefix must be fixed: {line}"));
            assert!(body.starts_with(' '), "line: {line}");
            assert!(
                body.chars().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, ' ' | '=' | '-')
                }),
                "line: {line}",
            );
        }
        assert_eq!(
            lines[0],
            "turbo-launcher favicon: stage=save-submit mode=add",
        );
    }

    #[test]
    fn declared_lookup_reports_fixed_stages_and_keeps_its_outcome() {
        let (certificate, server) = bad_then_good_candidate_server();
        let (diagnostics, trace) = FaviconDiagnostics::recording();
        let enabled = discover_with_diagnostics(
            fixture_lookup_policy(&certificate),
            server.url("https", "/page"),
            diagnostics,
        );
        assert_eq!(
            trace.lock().expect("trace lines").as_slice(),
            [
                "turbo-launcher favicon: stage=page-fetch",
                "turbo-launcher favicon: stage=candidate-fetch",
                "turbo-launcher favicon: stage=decode outcome=failed",
                "turbo-launcher favicon: stage=candidate-fetch",
                "turbo-launcher favicon: stage=image outcome=ready",
            ],
        );
        let icon = enabled.expect("second candidate");
        assert_eq!((icon.width, icon.height), (4, 5));

        let (certificate, server) = bad_then_good_candidate_server();
        let disabled = discover_with_diagnostics(
            fixture_lookup_policy(&certificate),
            server.url("https", "/page"),
            FaviconDiagnostics::default(),
        );
        assert_eq!(disabled, Ok(icon));
    }

    #[test]
    fn page_and_declaration_failures_report_their_terminal_stage() {
        let certificate = test_certificate(TEST_HOST);
        let page_error = page_error_server(&certificate);
        let (diagnostics, trace) = FaviconDiagnostics::recording();
        let enabled = discover_with_diagnostics(
            fixture_lookup_policy(&certificate),
            page_error.url("https", "/page"),
            diagnostics,
        );
        assert_eq!(enabled, Err(IconFetchError::Http(500)));
        assert_eq!(
            trace.lock().expect("trace lines").as_slice(),
            [
                "turbo-launcher favicon: stage=page-fetch",
                "turbo-launcher favicon: stage=page-fetch outcome=failed reason=http-5xx",
            ],
        );
        assert_eq!(
            page_error.requests.load(Ordering::SeqCst),
            1,
            "only the page request; no icon request",
        );

        let page_error = page_error_server(&certificate);
        let (diagnostics, trace) = FaviconDiagnostics::silent_recording();
        let disabled = discover_with_diagnostics(
            fixture_lookup_policy(&certificate),
            page_error.url("https", "/page"),
            diagnostics,
        );
        assert_eq!(disabled, enabled);
        assert!(trace.lock().expect("trace lines").is_empty());
        assert_eq!(
            page_error.requests.load(Ordering::SeqCst),
            1,
            "only the page request; no icon request",
        );

        let (listener, _) = bind_fixture();
        let page = html_page(r#"<link rel="stylesheet" href="/style.css">"#);
        let no_declaration = FixtureServer::spawn(
            listener,
            Reply::Sequence(vec![http_response("200 OK", "text/html", &page)]),
            Some(tls_config(&certificate)),
        );
        let (diagnostics, trace) = FaviconDiagnostics::recording();
        assert_eq!(
            discover_with_diagnostics(
                fixture_lookup_policy(&certificate),
                no_declaration.url("https", "/page"),
                diagnostics,
            ),
            Err(IconFetchError::NoIconDeclared),
        );
        assert_eq!(
            trace.lock().expect("trace lines").as_slice(),
            [
                "turbo-launcher favicon: stage=page-fetch",
                "turbo-launcher favicon: stage=declaration outcome=none",
            ],
        );
    }

    #[test]
    fn page_fetch_failure_reasons_are_typed_and_fixed() {
        for (error, expected) in [
            (IconFetchError::InvalidUrl, Some("invalid-url")),
            (IconFetchError::NotPublic, Some("address-refused")),
            (IconFetchError::ResolveFailed, Some("resolution-failed")),
            (IconFetchError::ResolverBusy, Some("resolver-busy")),
            (IconFetchError::TooLarge, Some("size-limit")),
            (IconFetchError::Tls, Some("request-failed")),
            (IconFetchError::Network, Some("request-failed")),
            (IconFetchError::Http(301), Some("http-3xx")),
            (IconFetchError::Http(399), Some("http-3xx")),
            (IconFetchError::Http(400), Some("http-4xx")),
            (IconFetchError::Http(404), Some("http-4xx")),
            (IconFetchError::Http(500), Some("http-5xx")),
            (IconFetchError::Http(599), Some("http-5xx")),
            (IconFetchError::Http(199), Some("http-other")),
            (IconFetchError::Http(299), Some("http-other")),
            (IconFetchError::Http(600), Some("http-other")),
            (IconFetchError::Deadline, None),
            (IconFetchError::Icon(icons::IconError::DecodeFailed), None),
            (IconFetchError::NoIconDeclared, None),
            (IconFetchError::Busy, None),
            (IconFetchError::WorkerStopped, None),
        ] {
            assert_eq!(
                PageFetchFailureReason::from_error(&error).map(PageFetchFailureReason::label),
                expected,
                "{error:?}",
            );
        }
    }

    #[test]
    fn page_fetch_failure_trace_uses_only_a_fixed_reason() {
        let reason = PageFetchFailureReason::from_error(&IconFetchError::Http(404))
            .expect("HTTP failure has a fixed reason");
        let (diagnostics, lines) = FaviconDiagnostics::recording();
        diagnostics.record_page_fetch_failure(reason);
        let lines = lines.lock().expect("trace lines");
        assert_eq!(
            lines.as_slice(),
            ["turbo-launcher favicon: stage=page-fetch outcome=failed reason=http-4xx"],
        );
        assert!(
            !lines[0].contains("404"),
            "the numeric HTTP status must not be logged",
        );
    }

    #[test]
    fn page_failure_reporting_keeps_deadline_silent_and_preserves_the_fallback_line() {
        let (diagnostics, lines) = FaviconDiagnostics::recording();
        report_page_fetch_error(&diagnostics, &IconFetchError::Deadline);
        report_page_fetch_error(&diagnostics, &IconFetchError::NoIconDeclared);
        assert_eq!(
            lines.lock().expect("trace lines").as_slice(),
            ["turbo-launcher favicon: stage=page-fetch outcome=failed"],
        );
    }

    #[test]
    fn a_timed_out_lookup_reports_a_discovery_deadline_after_the_running_stage() {
        let certificate = test_certificate(TEST_HOST);
        let (listener, address) = bind_fixture();
        let page = html_page(&format!(
            r#"<link rel="icon" href="https://{TEST_HOST}:{}/icon.png">"#,
            address.port(),
        ));
        let server = FixtureServer::spawn(
            listener,
            Reply::PageThenStall(
                http_response("200 OK", "text/html", &page),
                Duration::from_millis(600),
            ),
            Some(tls_config(&certificate)),
        );
        let (diagnostics, trace) = FaviconDiagnostics::recording();
        let result = discover_with_diagnostics(
            TransportPolicy::fixture(
                Duration::from_millis(150),
                MAX_IMAGE_BYTES,
                Some(certificate.ca.clone()),
                Some(fixture_resolver),
            ),
            server.url("https", "/page"),
            diagnostics,
        );

        assert_eq!(result, Err(IconFetchError::Deadline));
        assert_eq!(
            trace.lock().expect("trace lines").as_slice(),
            [
                "turbo-launcher favicon: stage=page-fetch",
                "turbo-launcher favicon: stage=candidate-fetch",
                "turbo-launcher favicon: stage=discovery outcome=deadline",
            ],
        );
    }

    #[test]
    fn worker_queue_is_bounded_and_reports_a_stopped_worker() {
        let (jobs, receiver) = mpsc::sync_channel(JOB_QUEUE);
        let (_sender, events) = mpsc::channel();
        let (_discovery_sender, discovery_events) = mpsc::channel();
        let worker = IconHttpWorker {
            jobs,
            events,
            discovery_events,
        };
        for index in 0..JOB_QUEUE {
            worker
                .jobs
                .try_send(IconJob::Direct {
                    ticket: index as u64,
                    url: "https://example.com/a.png".to_string(),
                })
                .expect("queue slot");
        }
        assert_eq!(
            worker.submit(99, "https://example.com/b.png".to_string()),
            Err(IconFetchError::Busy),
        );
        assert_eq!(
            worker.submit_discovery(99, "https://example.com/page".to_string()),
            Err(IconFetchError::Busy),
        );
        drop(receiver);

        let (jobs, receiver) = mpsc::sync_channel(JOB_QUEUE);
        drop(receiver);
        let (_sender, events) = mpsc::channel();
        let (_discovery_sender, discovery_events) = mpsc::channel();
        let stopped = IconHttpWorker {
            jobs,
            events,
            discovery_events,
        };
        assert_eq!(
            stopped.submit(1, "https://example.com/a.png".to_string()),
            Err(IconFetchError::WorkerStopped),
        );
        assert_eq!(
            stopped.submit_discovery(1, "https://example.com/page".to_string()),
            Err(IconFetchError::WorkerStopped),
        );
    }

    fn next_live_result(worker: &LiveFaviconWorker) -> LiveFaviconResult {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(result) = worker.poll().expect("worker is running") {
                return result;
            }
            assert!(
                Instant::now() < deadline,
                "the bounded decode worker did not answer",
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn live_favicon_worker_decodes_static_rasters_with_exact_identity() {
        let worker = LiveFaviconWorker::spawn();
        worker
            .submit(LiveFaviconRequest {
                generation: 5,
                revision: 2,
                tab_id: 11,
                window_id: 7,
                url: "https://example.com/a".to_string(),
                bytes: png_bytes(24, 24),
            })
            .expect("queued decode");
        let result = next_live_result(&worker);
        assert_eq!(
            (
                result.generation,
                result.revision,
                result.tab_id,
                result.window_id,
                result.url.as_str()
            ),
            (5, 2, 11, 7, "https://example.com/a"),
        );
        let icon = result.icon.expect("static png decodes");
        assert_eq!((icon.width, icon.height), (24, 24));
        assert_eq!(icon.rgba.len(), 24 * 24 * 4);

        worker
            .submit(LiveFaviconRequest {
                generation: 5,
                revision: 2,
                tab_id: 12,
                window_id: 7,
                url: "https://example.com/b".to_string(),
                bytes: b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec(),
            })
            .expect("queued reject");
        let result = next_live_result(&worker);
        assert!(result.icon.is_err(), "markup never reaches GTK pixels");
    }
}
