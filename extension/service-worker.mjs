// Service worker: the extension's only bridge to the native host.
//
// Requests are serialized over one native port, correlated by id, and dropped
// with an honest result when the host is missing, disconnects, or times out.
// The module stays importable in Node for contract tests: browser APIs are
// touched only inside the guarded runtime adapter at the bottom.

import {
  LIVE_FAVICON_CAPTURE_TIMEOUT_MS,
  LIVE_FAVICON_SIZE,
  MAX_ICON_BYTES,
  MAX_LIVE_FAVICONS_PER_MESSAGE,
  MAX_LIVE_FAVICON_BYTES,
  MAX_TAB_TITLE_CHARS,
  MAX_TABS_PER_MESSAGE,
  NATIVE_HOST_NAME,
  PROTOCOL_VERSION,
  TAB_ACTION_KINDS,
  buildSaveRequest,
  buildSavedUrlPollRequest,
  buildSavedUrlReportRequest,
  buildTabActionReportRequest,
  buildTabsClearRequest,
  buildTabsFaviconsRequest,
  buildTabsPollRequest,
  buildTabsSnapshotRequest,
  encodeBase64,
  isHttpUrl,
  nextRequestId,
  parseResponse,
} from "./protocol.mjs";

function failure(code, message) {
  return { ok: false, error: { code, message } };
}

/**
 * Creates a serialized native-port client. `request` receives a complete
 * versioned envelope and resolves with a parsed response (never rejects).
 */
export function createNativeBridge({
  connectNative,
  nativeHostName = NATIVE_HOST_NAME,
  timeoutMs = 20000,
}) {
  let port = null;
  let inFlight = null;
  const queue = [];
  const disconnectListeners = [];

  function notifyDisconnect() {
    for (const listener of disconnectListeners) {
      try {
        listener();
      } catch {
        // A listener failure must not break the native queue.
      }
    }
  }

  function ensurePort() {
    if (port) {
      return port;
    }
    const created = connectNative(nativeHostName);
    created.onMessage.addListener((message) => {
      if (!inFlight) {
        return;
      }
      let response;
      try {
        response = parseResponse(message, inFlight.envelope.id);
      } catch {
        // A response from another protocol version or shape cannot be
        // correlated. Fail the request closed and drop the stale port rather
        // than waiting for the timeout and reusing an incompatible channel.
        const job = inFlight;
        inFlight = null;
        clearTimeout(job.timer);
        job.resolve(
          failure("incompatible", "The Turbo Launcher response is incompatible"),
        );
        const stale = port;
        port = null;
        if (stale) {
          try {
            stale.disconnect();
          } catch {
            // The port is already gone; the failure result still stands.
          }
        }
        pump();
        return;
      }
      const job = inFlight;
      inFlight = null;
      clearTimeout(job.timer);
      job.resolve(response);
      pump();
    });
    created.onDisconnect.addListener(() => {
      port = null;
      if (inFlight) {
        const job = inFlight;
        inFlight = null;
        clearTimeout(job.timer);
        job.resolve(
          failure("disconnected", "The Turbo Launcher connection closed"),
        );
      }
      notifyDisconnect();
      pump();
    });
    port = created;
    return created;
  }

  function pump() {
    if (inFlight) {
      return;
    }
    const job = queue.shift();
    if (!job) {
      return;
    }

    let activePort;
    try {
      activePort = ensurePort();
    } catch {
      job.resolve(
        failure("unavailable", "The Turbo Launcher native host is unavailable"),
      );
      pump();
      return;
    }

    inFlight = job;
    job.timer = setTimeout(() => {
      if (inFlight !== job) {
        return;
      }
      inFlight = null;
      job.resolve(failure("timeout", "The Turbo Launcher did not answer in time"));
      const stale = port;
      port = null;
      if (stale) {
        try {
          stale.disconnect();
        } catch {
          // The port is already gone; the timeout result is still honest.
        }
      }
      pump();
    }, timeoutMs);

    try {
      activePort.postMessage(job.envelope);
    } catch {
      clearTimeout(job.timer);
      inFlight = null;
      port = null;
      job.resolve(
        failure("unavailable", "The Turbo Launcher native host is unavailable"),
      );
      pump();
    }
  }

  return {
    request(envelope) {
      return new Promise((resolve) => {
        queue.push({ envelope, resolve, timer: null });
        pump();
      });
    },
    disconnect() {
      if (port) {
        try {
          port.disconnect();
        } catch {
          // Already disconnected.
        }
      }
      port = null;
    },
    onDisconnect(listener) {
      disconnectListeners.push(listener);
    },
  };
}

/**
 * Builds the save-page operation used by the popup. The resident still owns
 * exact-URL deduplication; the favicon is optional and never fetched from the
 * page itself.
 */
export function createSavePageHandler({ bridge, fetchFavicon }) {
  return {
    async savePage(tab) {
      const url = tab?.url;
      if (!isHttpUrl(url)) {
        return failure(
          "unsupported_page",
          "Only HTTP and HTTPS pages can be saved",
        );
      }
      let icon;
      try {
        const data = await fetchFavicon(url);
        if (typeof data === "string" && data.length > 0) {
          icon = { kind: "bytes", data };
        }
      } catch {
        // Falling back is intentional: no browser icon is required to save.
      }
      const envelope = buildSaveRequest(nextRequestId(), {
        name: tab.name?.trim() || tab.title?.trim() || url,
        url,
        ...(icon ? { icon } : {}),
      });
      return bridge.request(envelope);
    },
  };
}

/** Builds the local Brave favicon URL; this is a browser cache read only. */
export function faviconUrl(getUrl, pageUrl, size = 64) {
  return getUrl(
    `/_favicon/?pageUrl=${encodeURIComponent(pageUrl)}&size=${size}`,
  );
}

/** Reads bounded favicon bytes from Brave's cache, or returns null. */
export async function fetchFaviconBytes({
  fetchImpl,
  getUrl,
  pageUrl,
  size = 64,
}) {
  try {
    const response = await fetchImpl(faviconUrl(getUrl, pageUrl, size));
    if (!response.ok) {
      return null;
    }
    const bytes = new Uint8Array(await response.arrayBuffer());
    if (bytes.length === 0 || bytes.length > MAX_ICON_BYTES) {
      return null;
    }
    return encodeBase64(bytes);
  } catch {
    return null;
  }
}

/**
 * Reads one optional 32 px favicon from Brave's browser-local cache.
 *
 * This is a cache read only: redirects are refused, no page or remote favicon
 * URL is requested, and one oversized or failed image never leaves the icon.
 */
export async function fetchLiveFaviconBytes({
  fetchImpl,
  getUrl,
  pageUrl,
  signal,
}) {
  try {
    const response = await fetchImpl(
      faviconUrl(getUrl, pageUrl, LIVE_FAVICON_SIZE),
      { redirect: "error", signal },
    );
    if (!response.ok) {
      return null;
    }
    const bytes = new Uint8Array(await response.arrayBuffer());
    if (bytes.length === 0 || bytes.length > MAX_LIVE_FAVICON_BYTES) {
      return null;
    }
    return encodeBase64(bytes);
  } catch {
    return null;
  }
}

let generationCounter = 0;

/** Fresh in-memory generation; never stored or reused across connections. */
function nextGeneration() {
  generationCounter = (generationCounter + 1) % 1000;
  return Date.now() * 1000 + generationCounter;
}

/**
 * Tracks the newest activation attempt. Claims are opaque values compared by
 * identity, so a stale permission result can never be mistaken for the
 * current attempt, whether it was superseded or invalidated.
 */
export function createActivationGuard() {
  let current = null;

  return {
    /** Starts a newer attempt and supersedes any pending one. */
    begin() {
      const attempt = {};
      current = attempt;
      return attempt;
    },
    /** Cancels every attempt started so far. */
    invalidate() {
      current = null;
    },
    /** True only while `attempt` is the newest, uncancelled attempt. */
    isCurrent(attempt) {
      return attempt !== null && attempt === current;
    },
  };
}

function tabView(tab) {
  if (
    !tab ||
    !Number.isSafeInteger(tab.id) ||
    tab.id <= 0 ||
    !Number.isSafeInteger(tab.windowId) ||
    tab.windowId <= 0 ||
    tab.incognito === true ||
    !isHttpUrl(tab.url)
  ) {
    return null;
  }
  if (typeof tab.title !== "string") {
    return null;
  }
  return {
    tab_id: tab.id,
    window_id: tab.windowId,
    title: [...tab.title].slice(0, MAX_TAB_TITLE_CHARS).join(""),
    url: tab.url,
  };
}

function samePageUrl(left, right) {
  if (typeof left !== "string" || typeof right !== "string") {
    return false;
  }
  try {
    return new URL(left).href === new URL(right).href;
  } catch {
    return left === right;
  }
}

/**
 * Opt-in live-tab session. Reads normal-profile tabs only after the user has
 * granted `tabs`, sends bounded complete snapshots, polls for resident actions,
 * and revalidates every target before touching Chrome. All state is memory.
 */
export function createTabsController({
  bridge,
  permissions,
  tabs,
  windows = null,
  fetchFavicon = null,
  makeGeneration = nextGeneration,
  maxTabsPerMessage = MAX_TABS_PER_MESSAGE,
  iconBatchSize = MAX_LIVE_FAVICONS_PER_MESSAGE,
  iconCaptureTimeoutMs = LIVE_FAVICON_CAPTURE_TIMEOUT_MS,
  makeAbortController = () =>
    typeof AbortController === "function" ? new AbortController() : null,
  scheduleIconTimeout = setTimeout,
  cancelIconTimeout = clearTimeout,
  refreshDelayMs = 100,
  scheduleTask = setTimeout,
  cancelTask = clearTimeout,
}) {
  const state = {
    status: "off",
    generation: 0,
    revision: 0,
    tabCount: 0,
    message: "",
  };
  const activation = createActivationGuard();
  let active = false;
  let publishing = false;
  let polling = false;
  let refreshTimer = null;
  let refreshPending = false;
  let iconEpoch = 0;
  let iconWork = null;
  let captureAbort = null;
  let captureTimer = null;

  function failure(code, message) {
    return { ok: false, error: { code, message } };
  }

  function clearScheduledRefresh() {
    refreshPending = false;
    if (refreshTimer !== null) {
      cancelTask(refreshTimer);
      refreshTimer = null;
    }
  }

  function cancelFaviconWork() {
    iconEpoch += 1;
    if (captureTimer !== null) {
      cancelIconTimeout(captureTimer);
      captureTimer = null;
    }
    if (captureAbort !== null) {
      try {
        captureAbort.abort();
      } catch {
        // The capture is already gone; no metadata depends on it.
      }
      captureAbort = null;
    }
  }

  function faviconWorkCurrent(epoch, generation, revision) {
    return (
      epoch === iconEpoch &&
      active &&
      generation === state.generation &&
      revision === state.revision &&
      !publishing &&
      !refreshPending &&
      refreshTimer === null &&
      !polling
    );
  }

  async function captureFavicon(pageUrl, epoch) {
    const controller = makeAbortController();
    captureAbort = controller;
    const options = controller ? { signal: controller.signal } : {};
    let timer = null;
    try {
      const deadline = new Promise((resolve) => {
        timer = scheduleIconTimeout(() => {
          try {
            controller?.abort();
          } catch {
            // A capture that cannot be aborted still ends at this deadline.
          }
          resolve(null);
        }, iconCaptureTimeoutMs);
        captureTimer = timer;
      });
      const captured = await Promise.race([
        Promise.resolve(fetchFavicon(pageUrl, options)).catch(() => null),
        deadline,
      ]);
      if (epoch !== iconEpoch) {
        return null;
      }
      return typeof captured === "string" && captured.length > 0
        ? captured
        : null;
    } finally {
      if (timer !== null) {
        cancelIconTimeout(timer);
      }
      if (captureTimer === timer) {
        captureTimer = null;
      }
      if (captureAbort === controller) {
        captureAbort = null;
      }
    }
  }

  /**
   * Captures and sends optional browser-cached icons for one published
   * revision. One capture and one send run at a time; metadata refresh,
   * polling, revocation, and disconnect always take priority.
   */
  async function enrichFavicons(generation, revision, views, epoch) {
    for (let offset = 0; offset < views.length; offset += iconBatchSize) {
      if (!faviconWorkCurrent(epoch, generation, revision)) {
        return;
      }
      const batch = [];
      for (const view of views.slice(offset, offset + iconBatchSize)) {
        if (!faviconWorkCurrent(epoch, generation, revision)) {
          return;
        }
        const data = await captureFavicon(view.url, epoch);
        if (!faviconWorkCurrent(epoch, generation, revision)) {
          return;
        }
        if (data) {
          batch.push({
            tab_id: view.tab_id,
            window_id: view.window_id,
            url: view.url,
            data,
          });
        }
      }
      if (batch.length === 0) {
        continue;
      }
      if (!faviconWorkCurrent(epoch, generation, revision)) {
        return;
      }
      let response;
      try {
        response = await bridge.request(
          buildTabsFaviconsRequest(nextRequestId(), {
            generation,
            revision,
            favicons: batch,
          }),
        );
      } catch {
        return;
      }
      if (!faviconWorkCurrent(epoch, generation, revision)) {
        return;
      }
      if (!response?.ok) {
        return;
      }
    }
  }

  function beginFaviconEnrichment(generation, revision, views) {
    if (typeof fetchFavicon !== "function" || views.length === 0) {
      return;
    }
    iconEpoch += 1;
    const epoch = iconEpoch;
    const work = enrichFavicons(generation, revision, views, epoch)
      .catch(() => {})
      .finally(() => {
        if (iconWork === work) {
          iconWork = null;
        }
      });
    iconWork = work;
  }

  function faviconsSettled() {
    return iconWork ?? Promise.resolve();
  }

  function stopWithError(code, message) {
    active = false;
    clearScheduledRefresh();
    cancelFaviconWork();
    state.revision = 0;
    state.status = "error";
    state.message = message;
    state.tabCount = 0;
    return failure(code, message);
  }

  function clearSession(message = "") {
    active = false;
    clearScheduledRefresh();
    cancelFaviconWork();
    state.status = "off";
    state.generation = 0;
    state.revision = 0;
    state.tabCount = 0;
    state.message = message;
  }

  function isCurrent(generation) {
    return active && generation === state.generation;
  }

  /**
   * Coalesces relevant browser events into one refresh for this session.
   * A refresh requested while a snapshot is in flight becomes exactly one
   * trailing refresh after that publication settles.
   */
  function scheduleRefresh() {
    if (!active) {
      return;
    }
    if (publishing) {
      refreshPending = true;
      return;
    }
    if (refreshTimer !== null) {
      return;
    }
    refreshTimer = scheduleTask(() => {
      refreshTimer = null;
      if (!active) {
        return undefined;
      }
      if (publishing) {
        refreshPending = true;
        return undefined;
      }
      return publish();
    }, refreshDelayMs);
  }

  /**
   * Reads the only permission decision that can authorize activation.
   * "unavailable" stays distinct so a failed read never tears down a session.
   */
  async function permissionState() {
    try {
      return (await permissions.contains({ permissions: ["tabs"] })) === true
        ? "granted"
        : "denied";
    } catch {
      return "unavailable";
    }
  }

  /**
   * The single guarded permission-to-activation path for start and resume.
   * The attempt must still be current after the permission round-trip, so
   * stop, removal, or disconnect cancels it before any tab read or session.
   */
  async function activate(attempt, options = {}) {
    const permission = await permissionState();
    if (!activation.isCurrent(attempt)) {
      return { kind: "cancelled" };
    }
    if (permission !== "granted") {
      return { kind: permission };
    }
    if (active && !options.force) {
      return { kind: "already_active" };
    }
    const generation =
      Number.isSafeInteger(options.generation) && options.generation > 0
        ? options.generation
        : makeGeneration();
    active = true;
    state.status = "active";
    state.generation = generation;
    state.revision = 0;
    state.tabCount = 0;
    state.message = "";
    return { kind: "started", result: await publish() };
  }

  async function start(options = {}) {
    if (active && !options.force) {
      return state;
    }
    const outcome = await activate(activation.begin(), options);
    if (outcome.kind === "cancelled") {
      return failure("stale", "The live-tab activation was cancelled");
    }
    if (outcome.kind === "denied" || outcome.kind === "unavailable") {
      clearSession("Tab access is off.");
      activation.invalidate();
      return failure("permission_denied", "Tab access is off");
    }
    return outcome.kind === "started" ? outcome.result : state;
  }

  async function publish() {
    if (!active) {
      return failure("inactive", "Live tab access is off");
    }
    if (publishing) {
      return failure("busy", "A live-tab snapshot is already running");
    }
    cancelFaviconWork();
    publishing = true;
    let result;
    try {
      result = await publishSnapshot();
    } finally {
      publishing = false;
    }
    if (
      active &&
      !refreshPending &&
      result?.ok === true &&
      Number.isSafeInteger(result.revision) &&
      result.revision > 0
    ) {
      beginFaviconEnrichment(state.generation, result.revision, result.views);
    }
    if (refreshPending) {
      refreshPending = false;
      if (active) {
        scheduleRefresh();
      }
    }
    return result;
  }

  async function publishSnapshot() {
    const generation = state.generation;
    let rows;
    try {
      rows = await tabs.query({ windowType: "normal" });
    } catch {
      return stopWithError("unavailable", "Open tabs couldn't be read");
    }
    if (!isCurrent(generation)) {
      return failure("stale", "The live-tab session changed");
    }

    const views = [];
    const seen = new Set();
    for (const row of Array.isArray(rows) ? rows : []) {
      const view = tabView(row);
      if (view && !seen.has(view.tab_id)) {
        seen.add(view.tab_id);
        views.push(view);
      }
    }

    const total = views.length;
    let sequence = 0;
    let offset = 0;
    while (true) {
      if (!isCurrent(generation)) {
        return failure("stale", "The live-tab session changed");
      }
      const chunk = views.slice(offset, offset + maxTabsPerMessage);
      const finalPage = offset + chunk.length >= total;
      let response;
      try {
        response = await bridge.request(
          buildTabsSnapshotRequest(nextRequestId(), {
            generation,
            sequence,
            total,
            final: finalPage,
            tabs: chunk,
          }),
        );
      } catch {
        return stopWithError(
          "unavailable",
          "The Turbo Launcher is unavailable",
        );
      }
      if (!isCurrent(generation)) {
        return failure("stale", "The live-tab session changed");
      }
      if (!response?.ok) {
        return stopWithError(
          response?.error?.code || "unavailable",
          response?.error?.message || "The live-tab snapshot was refused",
        );
      }
      sequence += 1;
      if (finalPage) {
        const revision = response.result?.revision;
        if (Number.isSafeInteger(revision) && revision > 0) {
          state.revision = revision;
        }
        break;
      }
      offset += chunk.length;
    }

    state.status = "active";
    state.tabCount = total;
    return { ok: true, total, revision: state.revision, views };
  }

  async function pollNow() {
    if (!active || polling) {
      return failure("inactive", "Live tab access is off");
    }
    polling = true;
    const generation = state.generation;
    try {
      let response;
      try {
        response = await bridge.request(
          buildTabsPollRequest(nextRequestId(), generation),
        );
      } catch {
        return stopWithError(
          "unavailable",
          "The Turbo Launcher is unavailable",
        );
      }
      if (!isCurrent(generation)) {
        return failure("stale", "The live-tab session changed");
      }
      if (!response?.ok) {
        return stopWithError(
          response?.error?.code || "unavailable",
          response?.error?.message || "Live tabs are unavailable",
        );
      }

      const result = response.result;
      if (result?.kind === "tabs_idle") {
        if (result.active === false) {
          active = false;
          clearScheduledRefresh();
          state.status = "off";
          state.tabCount = 0;
          return start({ force: true });
        }
        return response;
      }
      if (result?.kind === "tab_action") {
        return executeAction(result, generation);
      }
      return response;
    } finally {
      polling = false;
    }
  }

  async function executeAction(action, expectedGeneration = state.generation) {
    if (
      !active ||
      expectedGeneration !== state.generation ||
      !action ||
      !Number.isSafeInteger(action.action_id) ||
      action.action_id <= 0 ||
      !TAB_ACTION_KINDS.includes(action.action) ||
      !Number.isSafeInteger(action.tab_id) ||
      action.tab_id <= 0 ||
      !Number.isSafeInteger(action.window_id) ||
      action.window_id <= 0 ||
      typeof action.url !== "string"
    ) {
      return failure("stale", "The live-tab action is no longer current");
    }

    const generation = expectedGeneration;
    const actionId = action.action_id;
    let tab;
    try {
      tab = await tabs.get(action.tab_id);
    } catch {
      if (!isCurrent(generation)) {
        return failure("stale", "The live-tab session changed");
      }
      return reportAction(generation, actionId, "failed");
    }
    if (!isCurrent(generation)) {
      return failure("stale", "The live-tab session changed");
    }
    if (
      !tab ||
      tab.id !== action.tab_id ||
      tab.windowId !== action.window_id ||
      !samePageUrl(tab.url, action.url)
    ) {
      return reportAction(generation, actionId, "stale");
    }

    try {
      if (action.action === "switch") {
        await tabs.update(action.tab_id, { active: true });
        if (!isCurrent(generation)) {
          return failure("stale", "The live-tab session changed");
        }
        if (windows?.update) {
          await windows.update(action.window_id, { focused: true });
        }
        return reportAction(generation, actionId, "switched");
      }

      await tabs.create({
        url: action.url,
        windowId: action.window_id,
        active: true,
      });
      if (!isCurrent(generation)) {
        return failure("stale", "The live-tab session changed");
      }
      return reportAction(generation, actionId, "opened");
    } catch {
      if (!isCurrent(generation)) {
        return failure("stale", "The live-tab session changed");
      }
      return reportAction(generation, actionId, "failed");
    }
  }

  async function reportAction(generation, actionId, outcome) {
    if (!isCurrent(generation)) {
      return failure("stale", "The live-tab session changed");
    }
    try {
      return await bridge.request(
        buildTabActionReportRequest(nextRequestId(), {
          generation,
          actionId,
          outcome,
        }),
      );
    } catch {
      return failure("unavailable", "The Turbo Launcher is unavailable");
    }
  }

  async function stop({ revoked = false } = {}) {
    activation.invalidate();
    const generation = state.generation;
    clearSession();
    if (generation <= 0) {
      return { ok: true };
    }
    try {
      return await bridge.request(
        buildTabsClearRequest(nextRequestId(), { generation, revoked }),
      );
    } catch {
      return failure("unavailable", "The Turbo Launcher is unavailable");
    }
  }

  function handleDisconnect() {
    activation.invalidate();
    clearScheduledRefresh();
    cancelFaviconWork();
    state.revision = 0;
    if (!active) {
      return;
    }
    active = false;
    state.status = "disconnected";
    state.tabCount = 0;
    state.message = "";
  }

  /** Reconciles permission with the session through the same guarded path. */
  async function resume() {
    const outcome = await activate(activation.begin());
    if (outcome.kind === "unavailable") {
      return failure("unavailable", "The Turbo Launcher is unavailable");
    }
    if (outcome.kind === "denied") {
      return stop({ revoked: false });
    }
    return outcome.kind === "started" ? outcome.result : state;
  }

  if (typeof bridge.onDisconnect === "function") {
    bridge.onDisconnect(handleDisconnect);
  }

  return {
    state,
    start,
    publish,
    scheduleRefresh,
    pollNow,
    executeAction,
    stop,
    handleDisconnect,
    resume,
    faviconsSettled,
  };
}

/**
 * True only for updates that can change published tab metadata or available
 * favicon bytes. A favicon URL is a change signal only; the optional image
 * task always reads Brave's browser-local cache by the page URL.
 */
export function tabsUpdateNeedsRefresh(changeInfo) {
  if (!changeInfo || typeof changeInfo !== "object") {
    return false;
  }
  return (
    Object.prototype.hasOwnProperty.call(changeInfo, "url") ||
    Object.prototype.hasOwnProperty.call(changeInfo, "title") ||
    Object.prototype.hasOwnProperty.call(changeInfo, "favIconUrl")
  );
}

/**
 * Routes the documented Chrome tab lifecycle events into the controller's
 * one session-scoped coalescing scheduler. Calls after the returned
 * disconnect are ignored by the removed listeners.
 */
export function connectTabsRefreshEvents({ tabs, controller }) {
  const subscriptions = [];

  function subscribe(event, listener) {
    if (!event || typeof event.addListener !== "function") {
      return;
    }
    event.addListener(listener);
    subscriptions.push({ event, listener });
  }

  const requestRefresh = () => controller.scheduleRefresh();

  subscribe(tabs?.onCreated, requestRefresh);
  subscribe(tabs?.onRemoved, requestRefresh);
  subscribe(tabs?.onActivated, requestRefresh);
  subscribe(tabs?.onUpdated, (_tabId, changeInfo) => {
    if (tabsUpdateNeedsRefresh(changeInfo)) {
      requestRefresh();
    }
  });

  return {
    disconnect() {
      for (const { event, listener } of subscriptions.splice(0)) {
        if (typeof event.removeListener === "function") {
          event.removeListener(listener);
        }
      }
    },
  };
}

/**
 * Command-only saved-link opening. This controller never asks for or checks
 * the optional `tabs` permission and never calls `tabs.query`/`tabs.get`.
 * It keeps one bounded poll loop for the worker lifetime, reconnects through
 * the shared native bridge, and executes each delivered action at most once.
 */
export function createSavedUrlController({
  bridge,
  tabs,
  windows,
  pollIntervalMs = 750,
  retryIntervalMs = 2000,
  maxRetryIntervalMs = 10000,
  scheduleTask = setTimeout,
  cancelTask = clearTimeout,
}) {
  const state = {
    status: "idle",
    delayMs: pollIntervalMs,
    lastError: "",
  };
  let stopped = true;
  let timer = null;
  let inFlight = false;

  function schedule(delayMs) {
    if (stopped) {
      return;
    }
    state.delayMs = delayMs;
    timer = scheduleTask(() => {
      timer = null;
      return runOnce();
    }, delayMs);
  }

  function start() {
    if (!stopped) {
      return;
    }
    stopped = false;
    state.status = "idle";
    state.lastError = "";
    state.delayMs = pollIntervalMs;
    schedule(0);
  }

  function stop() {
    stopped = true;
    if (timer !== null) {
      cancelTask(timer);
      timer = null;
    }
  }

  async function runOnce() {
    if (stopped || inFlight) {
      return;
    }
    await pollNow();
    if (!stopped) {
      schedule(state.delayMs);
    }
  }

  async function pollNow() {
    if (inFlight) {
      return failure("busy", "A saved-link poll is already running");
    }
    inFlight = true;
    let response;
    try {
      response = await bridge.request(
        buildSavedUrlPollRequest(nextRequestId()),
      );
    } catch {
      response = failure("unavailable", "The Turbo Launcher is unavailable");
    } finally {
      inFlight = false;
    }

    if (response?.ok === true) {
      state.status = "ready";
      state.lastError = "";
      state.delayMs = pollIntervalMs;
      if (response.result?.kind === "saved_url_action") {
        const report = await executeAction(response.result);
        if (report?.error?.code === "incompatible") {
          state.status = "incompatible";
          stopped = true;
        }
        return report;
      }
      return response;
    }

    state.lastError =
      response?.error?.message || "The Turbo Launcher is unavailable";
    if (response?.error?.code === "incompatible") {
      state.status = "incompatible";
      stopped = true;
      return response;
    }
    state.status = "retrying";
    state.delayMs = Math.min(
      Math.max(state.delayMs, pollIntervalMs) * 2,
      maxRetryIntervalMs,
    );
    return response;
  }

  async function executeAction(action) {
    if (
      !action ||
      !Number.isSafeInteger(action.action_id) ||
      action.action_id <= 0 ||
      typeof action.url !== "string"
    ) {
      return failure("stale", "The saved-link action is malformed");
    }
    if (!isHttpUrl(action.url)) {
      return reportAction(action.action_id, "failed");
    }
    try {
      await openInNewBraveTab(action.url);
    } catch {
      return reportAction(action.action_id, "failed");
    }
    return reportAction(action.action_id, "opened");
  }

  async function openInNewBraveTab(url) {
    if (!tabs || typeof tabs.create !== "function" || !windows) {
      throw new Error("Brave window APIs are unavailable");
    }
    let target = null;
    try {
      target = await windows.getLastFocused({
        windowTypes: ["normal"],
        populate: false,
      });
    } catch {
      target = null;
    }
    if (
      target &&
      Number.isSafeInteger(target.id) &&
      target.id > 0 &&
      target.incognito !== true
    ) {
      await tabs.create({ url, windowId: target.id, active: true });
      try {
        if (typeof windows.update === "function") {
          await windows.update(target.id, { focused: true });
        }
      } catch {
        // The tab was accepted; focus is best-effort and never changes it.
      }
      return;
    }
    await windows.create({
      url,
      focused: true,
      type: "normal",
      incognito: false,
    });
  }

  async function reportAction(actionId, outcome) {
    try {
      return await bridge.request(
        buildSavedUrlReportRequest(nextRequestId(), { actionId, outcome }),
      );
    } catch {
      return failure("unavailable", "The Turbo Launcher is unavailable");
    }
  }

  if (typeof bridge.onDisconnect === "function") {
    bridge.onDisconnect(() => {
      if (state.status !== "incompatible") {
        state.status = "disconnected";
      }
    });
  }

  return {
    state,
    start,
    stop,
    pollNow,
    executeAction,
  };
}

// ---------------------------------------------------------------------------
// Browser runtime adapter (not exercised by the Node contract tests).

const runtime = globalThis.chrome;

if (runtime?.runtime?.onMessage?.addListener) {
  const bridge = createNativeBridge({
    connectNative: (name) => runtime.runtime.connectNative(name),
    nativeHostName: NATIVE_HOST_NAME,
  });

  const saver = createSavePageHandler({
    bridge,
    fetchFavicon: (pageUrl) =>
      fetchFaviconBytes({
        fetchImpl: fetch,
        getUrl: (path) => runtime.runtime.getURL(path),
        pageUrl,
      }),
  });

  const tabsController = createTabsController({
    bridge,
    permissions: runtime.permissions,
    tabs: runtime.tabs,
    windows: runtime.windows,
    fetchFavicon: (pageUrl, options = {}) =>
      fetchLiveFaviconBytes({
        fetchImpl: fetch,
        getUrl: (path) => runtime.runtime.getURL(path),
        pageUrl,
        signal: options.signal,
      }),
  });
  connectTabsRefreshEvents({ tabs: runtime.tabs, controller: tabsController });

  // Command-only saved-link opening starts with the worker, even while tab
  // metadata access is off. It never reads tab metadata.
  const savedUrlController = createSavedUrlController({
    bridge,
    tabs: runtime.tabs,
    windows: runtime.windows,
  });
  savedUrlController.start();

  runtime.permissions?.onRemoved?.addListener((removed) => {
    if (removed?.permissions?.includes("tabs")) {
      tabsController.stop({ revoked: true });
    }
  });
  runtime.permissions?.onAdded?.addListener((added) => {
    if (added?.permissions?.includes("tabs")) {
      tabsController.resume();
    }
  });
  tabsController.resume().catch(() => {});
  setInterval(() => {
    tabsController.pollNow();
  }, 750);

  function asEnvelope(message) {
    if (message.request && message.request.protocol === PROTOCOL_VERSION) {
      return message.request;
    }
    return {
      protocol: PROTOCOL_VERSION,
      id: nextRequestId(),
      request: message.request,
    };
  }

  runtime.runtime.onMessage.addListener((message, _sender, sendResponse) => {
    if (message?.kind === "request") {
      bridge.request(asEnvelope(message)).then(sendResponse);
      return true;
    }
    if (message?.kind === "save-page") {
      saver
        .savePage({ ...message.tab, name: message.name })
        .then(sendResponse);
      return true;
    }
    if (message?.kind === "tabs-sync") {
      tabsController
        .resume()
        .then(sendResponse)
        .catch(() =>
          sendResponse(
            failure("unavailable", "The Turbo Launcher is unavailable"),
          ),
        );
      return true;
    }
    if (message?.kind === "tabs-stop") {
      tabsController.stop({ revoked: true }).then(sendResponse);
      return true;
    }
    if (message?.kind === "tabs-state") {
      runtime.permissions
        .contains({ permissions: ["tabs"] })
        .then((enabled) =>
          sendResponse({
            ok: true,
            enabled,
            status: tabsController.state.status,
            generation: tabsController.state.generation,
            tabCount: tabsController.state.tabCount,
          }),
        )
        .catch(() => sendResponse({ ok: false, enabled: false }));
      return true;
    }
    return false;
  });
}
