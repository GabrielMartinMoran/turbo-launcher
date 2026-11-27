// Contract tests for opt-in live tabs.
//
// These tests stay local and benign: no browser is launched, no profile is
// read, and no native host is installed. They pin permission and session
// lifecycle, bounded snapshots, and exact tab actions at the extension
// boundary. The native side of the same contract is exercised by Rust tests.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const extensionDir = join(dirname(fileURLToPath(import.meta.url)), "..");

let protocol;
let worker;
let options;

async function loadModules() {
  protocol ??= await import("../protocol.mjs");
  worker ??= await import("../service-worker.mjs");
  options ??= await import("../options.mjs");
}

function fakeBridge() {
  const sent = [];
  const responses = [];
  const disconnectListeners = [];
  let snapshotRevision = 0;
  function revisionFor(envelope) {
    if (
      envelope.request.type === "tabs_snapshot" &&
      envelope.request.sequence === 0
    ) {
      snapshotRevision += 1;
    }
    return snapshotRevision;
  }
  return {
    sent,
    responses,
    request(envelope) {
      sent.push(envelope);
      const next = responses.shift();
      if (typeof next === "function") {
        return next(envelope);
      }
      return Promise.resolve(
        next ?? {
          ok: true,
          result: {
            kind: "tabs_accepted",
            generation: envelope.request.generation,
            total: envelope.request.total,
            revision: revisionFor(envelope),
          },
        },
      );
    },
    onDisconnect(listener) {
      disconnectListeners.push(listener);
    },
    fireDisconnect() {
      for (const listener of disconnectListeners) listener();
    },
  };
}

function fakePermissions({ granted = false, requestResult = true } = {}) {
  const calls = { request: [], remove: [], contains: [] };
  return {
    calls,
    state: granted,
    requestResult,
    async contains(query) {
      calls.contains.push(query);
      return this.state;
    },
    async request(query) {
      calls.request.push(query);
      const result = this.requestResult;
      this.state = result;
      return result;
    },
    async remove(query) {
      calls.remove.push(query);
      this.state = false;
      return true;
    },
  };
}

function fakeTabs(tabs = []) {
  const calls = { query: [], get: [], update: [], create: [] };
  return {
    calls,
    async query(queryInfo) {
      calls.query.push(queryInfo);
      return tabs;
    },
    async get(tabId) {
      calls.get.push(tabId);
      return tabs.find((tab) => tab.id === tabId) ?? null;
    },
    async update(tabId, changes) {
      calls.update.push([tabId, changes]);
      return tabs.find((tab) => tab.id === tabId) ?? null;
    },
    async create(properties) {
      calls.create.push(properties);
      return { id: 900, windowId: properties.windowId, url: properties.url };
    },
  };
}

function fakeWindows() {
  const calls = { update: [] };
  return {
    calls,
    async update(windowId, changes) {
      calls.update.push([windowId, changes]);
      return { id: windowId, ...changes };
    },
  };
}

function fakeCommandWindows({ lastFocused = null, getLastFocused = null } = {}) {
  const calls = { getLastFocused: [], update: [], create: [] };
  return {
    calls,
    async getLastFocused(query) {
      calls.getLastFocused.push(query);
      if (getLastFocused) {
        return getLastFocused(query);
      }
      return lastFocused;
    },
    async update(windowId, changes) {
      calls.update.push([windowId, changes]);
      return { id: windowId, ...changes };
    },
    async create(properties) {
      calls.create.push(properties);
      return { id: 77, ...properties };
    },
  };
}

function fakeScheduler() {
  const tasks = [];
  return {
    tasks,
    schedule(callback, delay) {
      const task = { callback, delay, cancelled: false };
      tasks.push(task);
      return task;
    },
    cancel(task) {
      task.cancelled = true;
    },
  };
}

function fakeTabEvents() {
  const listeners = [];
  return {
    listeners,
    addListener(listener) {
      listeners.push(listener);
    },
    removeListener(listener) {
      const index = listeners.indexOf(listener);
      if (index >= 0) {
        listeners.splice(index, 1);
      }
    },
    fire(...args) {
      for (const listener of [...listeners]) {
        listener(...args);
      }
    },
  };
}

function fakeEventTabs(tabs = []) {
  const api = fakeTabs(tabs);
  api.onCreated = fakeTabEvents();
  api.onRemoved = fakeTabEvents();
  api.onActivated = fakeTabEvents();
  api.onUpdated = fakeTabEvents();
  return api;
}

function acceptedSnapshot(envelope) {
  return {
    ok: true,
    result: {
      kind: "tabs_accepted",
      generation: envelope.request.generation,
      total: envelope.request.total,
      revision: 7,
    },
  };
}

async function settle() {
  for (let index = 0; index < 4; index += 1) {
    await Promise.resolve();
  }
}

function lastSnapshot(bridge) {
  return bridge.sent
    .filter((message) => message.request.type === "tabs_snapshot")
    .at(-1).request;
}

function tabRows(count, { start = 1, windowId = 2 } = {}) {
  return Array.from({ length: count }, (_, index) => {
    const id = start + index;
    return {
      id,
      windowId,
      title: `Tab ${String(id).padStart(3, "0")}`,
      url: `https://example.com/tab/${String(id).padStart(3, "0")}`,
      incognito: false,
    };
  });
}

function actionResponse(action) {
  return {
    ok: true,
    result: {
      kind: "tab_action",
      action_id: 7,
      action: action.action,
      tab_id: action.tabId,
      window_id: action.windowId,
      url: action.url,
    },
  };
}

function ackResponse(outcome) {
  return {
    ok: true,
    result: { kind: "tab_action_acknowledged", action_id: 7, outcome },
  };
}

test("activation guard admits only the current attempt", async () => {
  await loadModules();
  const guard = worker.createActivationGuard();

  const first = guard.begin();
  assert.equal(guard.isCurrent(first), true, "a fresh attempt is current");

  const second = guard.begin();
  assert.equal(guard.isCurrent(first), false, "a newer attempt supersedes");
  assert.equal(guard.isCurrent(second), true, "the newer attempt is current");

  guard.invalidate();
  assert.equal(guard.isCurrent(second), false, "invalidation cancels the attempt");
  assert.equal(guard.isCurrent(first), false);

  const third = guard.begin();
  assert.equal(guard.isCurrent(third), true, "a later attempt can be current");
  assert.equal(guard.isCurrent(second), false);
  assert.equal(guard.isCurrent(null), false);
  assert.equal(guard.isCurrent(undefined), false);
});

function deferredPermissions() {
  const pending = [];
  return {
    pending,
    contains(query) {
      return new Promise((resolve) => pending.push({ query, resolve }));
    },
  };
}

function snapshotCount(bridge) {
  return bridge.sent.filter(
    (message) => message.request.type === "tabs_snapshot",
  ).length;
}

test("stop cancels a pending permission activation before any tab read", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const permissions = deferredPermissions();
  const tabs = fakeTabs(tabRows(2));
  const controller = worker.createTabsController({
    bridge,
    permissions,
    tabs,
    makeGeneration: () => 17,
  });

  const pendingStart = controller.start();
  assert.equal(permissions.pending.length, 1, "permission is requested first");

  const stopped = controller.stop({ revoked: true });
  assert.equal(controller.state.status, "off", "stop applies synchronously");
  permissions.pending[0].resolve(true);
  const [startResult] = await Promise.all([pendingStart, stopped]);

  assert.equal(startResult.ok, false);
  assert.equal(startResult.error.code, "stale");
  assert.equal(controller.state.status, "off");
  assert.equal(controller.state.generation, 0);
  assert.equal(controller.state.tabCount, 0);
  assert.equal(tabs.calls.query.length, 0, "a cancelled attempt reads no tabs");
  assert.equal(snapshotCount(bridge), 0);
});

test("disconnect cancels a pending activation even without a session", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const permissions = deferredPermissions();
  const tabs = fakeTabs(tabRows(2));
  const controller = worker.createTabsController({
    bridge,
    permissions,
    tabs,
    makeGeneration: () => 18,
  });

  const pendingResume = controller.resume();
  assert.equal(permissions.pending.length, 1);

  bridge.fireDisconnect();
  assert.equal(controller.state.status, "off");
  permissions.pending[0].resolve(true);
  const result = await pendingResume;

  assert.equal(result.status, "off");
  assert.equal(controller.state.status, "off");
  assert.equal(controller.state.generation, 0);
  assert.equal(tabs.calls.query.length, 0);
  assert.equal(snapshotCount(bridge), 0);
});

test("a stale activation completion cannot replace a newer session", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const permissions = deferredPermissions();
  const tabs = fakeTabs(tabRows(2));
  let generation = 40;
  const controller = worker.createTabsController({
    bridge,
    permissions,
    tabs,
    makeGeneration: () => {
      generation += 1;
      return generation;
    },
  });

  const first = controller.start();
  const second = controller.start();
  assert.equal(permissions.pending.length, 2);

  permissions.pending[1].resolve(true);
  const secondResult = await second;
  assert.equal(secondResult.ok, true);
  assert.equal(controller.state.status, "active");
  assert.equal(controller.state.generation, 41);
  assert.equal(controller.state.tabCount, 2);
  assert.equal(snapshotCount(bridge), 1);

  permissions.pending[0].resolve(true);
  const firstResult = await first;
  assert.equal(firstResult.ok, false);
  assert.equal(firstResult.error.code, "stale");
  assert.equal(controller.state.status, "active");
  assert.equal(controller.state.generation, 41, "the newer session is intact");
  assert.equal(controller.state.tabCount, 2);
  assert.equal(tabs.calls.query.length, 1, "only the newer attempt reads tabs");
  assert.equal(snapshotCount(bridge), 1);
});

test("a denied activation stays off and a later granted start succeeds", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const permissions = fakePermissions({ granted: false });
  const tabs = fakeTabs(tabRows(2));
  const controller = worker.createTabsController({
    bridge,
    permissions,
    tabs,
    makeGeneration: () => 19,
  });

  const denied = await controller.start();
  assert.equal(denied.ok, false);
  assert.equal(denied.error.code, "permission_denied");
  assert.equal(controller.state.status, "off");
  assert.equal(controller.state.generation, 0);
  assert.equal(tabs.calls.query.length, 0);
  assert.equal(snapshotCount(bridge), 0);

  permissions.state = true;
  const started = await controller.start();
  assert.equal(started.ok, true);
  assert.equal(started.total, 2);
  assert.equal(controller.state.status, "active");
  assert.equal(controller.state.generation, 19);
  assert.equal(controller.state.tabCount, 2);
  assert.equal(tabs.calls.query.length, 1);
  assert.equal(snapshotCount(bridge), 1);
});

test("protocol builds only bounded versioned tab lifecycle messages", async () => {
  await loadModules();

  const snapshot = protocol.buildTabsSnapshotRequest(3, {
    generation: 9,
    sequence: 0,
    total: 2,
    final: false,
    tabs: [
      { tab_id: 11, window_id: 2, title: "A", url: "https://example.com/a" },
      { tab_id: 12, window_id: 2, title: "B", url: "https://example.com/b" },
    ],
  });
  assert.deepEqual(snapshot, {
    protocol: protocol.PROTOCOL_VERSION,
    id: 3,
    request: {
      type: "tabs_snapshot",
      generation: 9,
      sequence: 0,
      total: 2,
      final: false,
      tabs: [
        { tab_id: 11, window_id: 2, title: "A", url: "https://example.com/a" },
        { tab_id: 12, window_id: 2, title: "B", url: "https://example.com/b" },
      ],
    },
  });

  assert.deepEqual(
    protocol.buildTabsClearRequest(4, { generation: 9, revoked: true }).request,
    { type: "tabs_clear", generation: 9, revoked: true },
  );
  assert.deepEqual(protocol.buildTabsPollRequest(5, 9).request, {
    type: "tabs_poll",
    generation: 9,
  });
  assert.deepEqual(
    protocol.buildTabActionReportRequest(6, {
      generation: 9,
      actionId: 7,
      outcome: "switched",
    }).request,
    {
      type: "tab_action_report",
      generation: 9,
      action_id: 7,
      outcome: "switched",
    },
  );

  const overfull = tabRows(protocol.MAX_TABS_PER_MESSAGE + 1).map((tab) => ({
    tab_id: tab.id,
    window_id: tab.windowId,
    title: tab.title,
    url: tab.url,
  }));
  assert.throws(() =>
    protocol.buildTabsSnapshotRequest(1, {
      generation: 9,
      sequence: 0,
      total: overfull.length,
      final: true,
      tabs: overfull,
    }),
  );
  assert.throws(() =>
    protocol.buildTabsSnapshotRequest(1, {
      generation: 0,
      sequence: 0,
      total: 0,
      final: true,
      tabs: [],
    }),
  );
  assert.throws(() =>
    protocol.buildTabsSnapshotRequest(1, {
      generation: 9,
      sequence: 0,
      total: 1,
      final: true,
      tabs: [
        { tab_id: 1, window_id: 2, title: "A", url: "chrome://settings" },
      ],
    }),
  );
  assert.throws(() =>
    protocol.buildTabActionReportRequest(1, {
      generation: 9,
      actionId: 7,
      outcome: "navigated",
    }),
  );
});

test("protocol builds only bounded v3 saved-url command messages", async () => {
  await loadModules();
  assert.equal(protocol.PROTOCOL_VERSION, 3);
  assert.deepEqual(protocol.buildSavedUrlPollRequest(21), {
    protocol: protocol.PROTOCOL_VERSION,
    id: 21,
    request: { type: "saved_url_poll" },
  });
  assert.deepEqual(
    protocol.buildSavedUrlReportRequest(22, { actionId: 9, outcome: "opened" }),
    {
      protocol: protocol.PROTOCOL_VERSION,
      id: 22,
      request: { type: "saved_url_report", action_id: 9, outcome: "opened" },
    },
  );
  assert.deepEqual(
    protocol.buildSavedUrlReportRequest(23, { actionId: 9, outcome: "failed" }).request,
    { type: "saved_url_report", action_id: 9, outcome: "failed" },
  );

  for (const actionId of [0, -1, 1.5, Number.MAX_SAFE_INTEGER + 1, "9"]) {
    assert.throws(
      () =>
        protocol.buildSavedUrlReportRequest(1, {
          actionId,
          outcome: "opened",
        }),
      protocol.ProtocolError,
      `action id ${actionId}`,
    );
  }
  assert.throws(() =>
    protocol.buildSavedUrlReportRequest(1, { actionId: 9, outcome: "switched" }),
  );
  assert.throws(() =>
    protocol.buildSavedUrlReportRequest(1, {
      actionId: 9,
      outcome: "opened",
      url: "https://example.com/extra",
    }),
  );
});

test("tabs controller publishes 200 tabs in one bounded opt-in snapshot", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const permissions = fakePermissions({ granted: true });
  const tabs = fakeTabs(tabRows(200));
  const controller = worker.createTabsController({
    bridge,
    permissions,
    tabs,
    makeGeneration: () => 42,
  });

  await controller.start();
  assert.equal(controller.state.status, "active");
  assert.equal(controller.state.generation, 42);
  assert.equal(controller.state.tabCount, 200);
  assert.equal(bridge.sent.length, 1);
  const snapshot = bridge.sent[0].request;
  assert.equal(snapshot.type, "tabs_snapshot");
  assert.equal(snapshot.generation, 42);
  assert.equal(snapshot.sequence, 0);
  assert.equal(snapshot.total, 200);
  assert.equal(snapshot.final, true);
  assert.equal(snapshot.tabs.length, 200);
  assert.equal(snapshot.tabs[199].tab_id, 200);
  assert.equal(tabs.calls.query.length, 1);
  assert.deepEqual(tabs.calls.query[0], { windowType: "normal" });
});

test("tabs controller chunks more than one snapshot page with no searchable cap", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const permissions = fakePermissions({ granted: true });
  const controller = worker.createTabsController({
    bridge,
    permissions,
    tabs: fakeTabs(tabRows(600)),
    makeGeneration: () => 8,
  });

  await controller.start();
  const pages = bridge.sent
    .filter((message) => message.request.type === "tabs_snapshot")
    .map((message) => message.request);
  assert.equal(pages.length, 3);
  assert.deepEqual(
    pages.map((page) => page.tabs.length),
    [protocol.MAX_TABS_PER_MESSAGE, protocol.MAX_TABS_PER_MESSAGE, 100],
  );
  assert.deepEqual(
    pages.map((page) => page.sequence),
    [0, 1, 2],
  );
  assert.ok(pages.every((page) => page.total === 600));
  assert.deepEqual(
    pages.map((page) => page.final),
    [false, false, true],
  );
  assert.equal(controller.state.tabCount, 600);
  assert.equal(controller.state.status, "active");
});

test("preference controller requests tab access before any tab query", async () => {
  await loadModules();
  const permissions = fakePermissions({ granted: false, requestResult: false });
  const sent = [];
  const rendered = [];
  const controller = options.createTabsPreferenceController({
    permissions,
    send: async (message) => sent.push(message),
    render: (state) => rendered.push(state),
  });

  await controller.init();
  assert.equal(controller.state.enabled, false);
  assert.equal(permissions.calls.contains.length, 1);
  assert.equal(permissions.calls.request.length, 0);
  assert.equal(
    sent.filter((message) => message.kind === "tabs-sync").length,
    0,
    "no tracker starts before consent",
  );

  permissions.requestResult = true;
  const enabled = await controller.enable();
  assert.equal(enabled, true);
  assert.deepEqual(permissions.calls.request, [{ permissions: ["tabs"] }]);
  assert.equal(permissions.state, true);
  assert.equal(controller.state.enabled, true);
  assert.deepEqual(sent.at(-1), { kind: "tabs-sync" });

  const disabled = await controller.disable();
  assert.equal(disabled, true);
  assert.deepEqual(sent.at(-1), { kind: "tabs-stop" });
  assert.deepEqual(permissions.calls.remove.at(-1), { permissions: ["tabs"] });
  assert.equal(controller.state.enabled, false);
});

test("switch revalidates identity, window, and URL without navigating", async () => {
  await loadModules();
  const open = {
    id: 11,
    windowId: 2,
    title: "Docs",
    url: "https://example.com/docs",
    incognito: false,
  };
  const bridge = fakeBridge();
  const tabs = fakeTabs([open]);
  const windows = fakeWindows();
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    windows,
    makeGeneration: () => 5,
  });
  await controller.start();

  bridge.responses.push(
    actionResponse({
      action: "switch",
      tabId: 11,
      windowId: 2,
      url: "https://example.com/docs",
    }),
    ackResponse("switched"),
  );
  await controller.pollNow();

  assert.deepEqual(tabs.calls.get, [11]);
  assert.deepEqual(tabs.calls.update, [[11, { active: true }]]);
  assert.deepEqual(windows.calls.update, [[2, { focused: true }]]);
  assert.equal(tabs.calls.create.length, 0, "switch never navigates or duplicates");
  const report = bridge.sent.at(-1).request;
  assert.equal(report.type, "tab_action_report");
  assert.equal(report.action_id, 7);
  assert.equal(report.outcome, "switched");
});

test("new tab creates a separate same-URL tab and never updates the old one", async () => {
  await loadModules();
  const open = {
    id: 11,
    windowId: 2,
    title: "Docs",
    url: "https://example.com/docs",
    incognito: false,
  };
  const bridge = fakeBridge();
  const tabs = fakeTabs([open]);
  const windows = fakeWindows();
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    windows,
    makeGeneration: () => 5,
  });
  await controller.start();

  bridge.responses.push(
    actionResponse({
      action: "new_tab",
      tabId: 11,
      windowId: 2,
      url: "https://example.com/docs",
    }),
    ackResponse("opened"),
  );
  await controller.pollNow();

  assert.deepEqual(tabs.calls.create, [
    {
      url: "https://example.com/docs",
      windowId: 2,
      active: true,
    },
  ]);
  assert.equal(tabs.calls.update.length, 0);
  assert.equal(windows.calls.update.length, 0);
  const report = bridge.sent.at(-1).request;
  assert.equal(report.outcome, "opened");
});

test("a stale target or old generation prevents the old action", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const tabs = fakeTabs([
    {
      id: 11,
      windowId: 2,
      title: "Moved",
      url: "https://example.com/moved",
      incognito: false,
    },
  ]);
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    windows: fakeWindows(),
    makeGeneration: () => 5,
  });
  await controller.start();

  bridge.responses.push(
    actionResponse({
      action: "switch",
      tabId: 11,
      windowId: 2,
      url: "https://example.com/docs",
    }),
    ackResponse("stale"),
  );
  await controller.pollNow();
  assert.equal(tabs.calls.update.length, 0);
  assert.equal(tabs.calls.create.length, 0);
  assert.equal(bridge.sent.at(-1).request.outcome, "stale");

  await controller.stop();
  const reports = bridge.sent.length;
  const result = await controller.executeAction({
    action_id: 9,
    action: "switch",
    tab_id: 11,
    window_id: 2,
    url: "https://example.com/docs",
  });
  assert.equal(result.ok, false);
  assert.equal(tabs.calls.update.length, 0);
  assert.equal(
    bridge.sent.length,
    reports,
    "an old generation never reaches the host",
  );
});

test("revocation clears the resident and drops the old generation", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const tabs = fakeTabs(tabRows(2));
  const permissions = fakePermissions({ granted: true });
  const controller = worker.createTabsController({
    bridge,
    permissions,
    tabs,
    makeGeneration: () => 6,
  });
  await controller.start();

  const sentBeforeStop = bridge.sent.length;
  await controller.stop({ revoked: true });
  assert.equal(controller.state.status, "off");
  assert.equal(controller.state.generation, 0);
  assert.equal(controller.state.tabCount, 0);
  const clear = bridge.sent[sentBeforeStop].request;
  assert.deepEqual(clear, { type: "tabs_clear", generation: 6, revoked: true });

  const sentBeforePoll = bridge.sent.length;
  await controller.pollNow();
  assert.equal(
    bridge.sent.length,
    sentBeforePoll,
    "the old generation is never polled after revocation",
  );
});

test("disconnect clears local metadata and reconnects with a fresh generation", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const tabs = fakeTabs(tabRows(2));
  const permissions = fakePermissions({ granted: true });
  let generation = 1;
  const controller = worker.createTabsController({
    bridge,
    permissions,
    tabs,
    makeGeneration: () => {
      generation += 1;
      return generation;
    },
  });
  await controller.start();
  assert.equal(controller.state.generation, 2);
  assert.equal(controller.state.tabCount, 2);

  bridge.fireDisconnect();
  assert.equal(controller.state.status, "disconnected");
  assert.equal(controller.state.tabCount, 0);

  await controller.resume();
  assert.equal(controller.state.status, "active");
  assert.ok(
    controller.state.generation > 2,
    "reconnect uses a fresh generation",
  );
  const snapshots = bridge.sent.filter(
    (message) => message.request.type === "tabs_snapshot",
  );
  assert.equal(snapshots.at(-1).request.generation, controller.state.generation);
  assert.notEqual(
    snapshots.at(-1).request.generation,
    snapshots[0].request.generation,
  );
});

test("saved-url commands open in the last focused normal window without reading tabs", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const tabs = fakeTabs([]);
  const windows = fakeCommandWindows({
    lastFocused: { id: 5, type: "normal", incognito: false },
  });
  const controller = worker.createSavedUrlController({ bridge, tabs, windows });

  bridge.responses.push({
    ok: true,
    result: {
      kind: "saved_url_action",
      action_id: 9,
      url: "https://example.com/saved",
    },
  });
  const result = await controller.pollNow();

  assert.equal(result.ok, true);
  assert.deepEqual(windows.calls.getLastFocused, [
    { windowTypes: ["normal"], populate: false },
  ]);
  assert.deepEqual(tabs.calls.create, [
    { url: "https://example.com/saved", windowId: 5, active: true },
  ]);
  assert.deepEqual(windows.calls.update, [[5, { focused: true }]]);
  assert.deepEqual(tabs.calls.query, [], "no permission-gated tab metadata read");
  assert.deepEqual(tabs.calls.get, [], "no permission-gated tab metadata read");
  assert.equal(tabs.calls.update.length, 0);

  const reports = bridge.sent
    .filter((message) => message.request.type === "saved_url_report")
    .map((message) => message.request);
  assert.deepEqual(reports, [
    { type: "saved_url_report", action_id: 9, outcome: "opened" },
  ]);
});

test("saved-url commands create one normal non-incognito window when none exists", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const tabs = fakeTabs([]);
  const windows = fakeCommandWindows({ lastFocused: null });
  const controller = worker.createSavedUrlController({ bridge, tabs, windows });

  bridge.responses.push({
    ok: true,
    result: {
      kind: "saved_url_action",
      action_id: 10,
      url: "https://example.com/fresh",
    },
  });
  await controller.pollNow();

  assert.deepEqual(windows.calls.create, [
    {
      url: "https://example.com/fresh",
      focused: true,
      type: "normal",
      incognito: false,
    },
  ]);
  assert.equal(tabs.calls.create.length, 0);
  assert.equal(windows.calls.update.length, 0);
  assert.equal(bridge.sent.at(-1).request.outcome, "opened");

  const rejecting = fakeCommandWindows({
    getLastFocused() {
      throw new Error("no normal window");
    },
  });
  const secondBridge = fakeBridge();
  const second = worker.createSavedUrlController({
    bridge: secondBridge,
    tabs: fakeTabs([]),
    windows: rejecting,
  });
  secondBridge.responses.push({
    ok: true,
    result: {
      kind: "saved_url_action",
      action_id: 11,
      url: "https://example.com/no-window",
    },
  });
  await second.pollNow();
  assert.deepEqual(rejecting.calls.create, [
    {
      url: "https://example.com/no-window",
      focused: true,
      type: "normal",
      incognito: false,
    },
  ]);
});

test("saved-url commands never replay or fall back after an uncertain report", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const tabs = fakeTabs([]);
  const windows = fakeCommandWindows({
    lastFocused: { id: 5, type: "normal", incognito: false },
  });
  const controller = worker.createSavedUrlController({ bridge, tabs, windows });

  bridge.responses.push({
    ok: true,
    result: {
      kind: "saved_url_action",
      action_id: 12,
      url: "https://example.com/uncertain",
    },
  });
  bridge.responses.push({
    ok: false,
    error: { code: "timeout", message: "The Turbo Launcher did not answer in time" },
  });
  await controller.pollNow();
  assert.equal(tabs.calls.create.length, 1);

  bridge.responses.push({ ok: true, result: { kind: "saved_url_idle" } });
  await controller.pollNow();
  assert.equal(tabs.calls.create.length, 1, "the opening is never replayed");
  assert.equal(
    bridge.sent.filter((message) => message.request.type === "saved_url_report")
      .length,
    1,
    "the report is never retried",
  );
  assert.equal(windows.calls.create.length, 0, "no fallback opening is attempted");
});

test("a refused tab creation reports failed without a fallback", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const tabs = fakeTabs([]);
  tabs.create = async (properties) => {
    tabs.calls.create.push(properties);
    throw new Error("tab creation was refused");
  };
  const windows = fakeCommandWindows({
    lastFocused: { id: 5, type: "normal", incognito: false },
  });
  const controller = worker.createSavedUrlController({ bridge, tabs, windows });

  bridge.responses.push({
    ok: true,
    result: {
      kind: "saved_url_action",
      action_id: 13,
      url: "https://example.com/refused",
    },
  });
  await controller.pollNow();

  assert.equal(tabs.calls.create.length, 1);
  assert.equal(windows.calls.update.length, 0, "focus follows only an accepted tab");
  assert.equal(windows.calls.create.length, 0, "no fallback window is opened");
  const reports = bridge.sent
    .filter((message) => message.request.type === "saved_url_report")
    .map((message) => message.request);
  assert.deepEqual(reports, [
    { type: "saved_url_report", action_id: 13, outcome: "failed" },
  ]);
});

test("saved-url commands fail closed on malformed received actions", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const tabs = fakeTabs([]);
  const windows = fakeCommandWindows();
  const controller = worker.createSavedUrlController({ bridge, tabs, windows });

  bridge.responses.push({
    ok: true,
    result: {
      kind: "saved_url_action",
      action_id: 0,
      url: "https://example.com/bad-id",
    },
  });
  const malformedId = await controller.pollNow();
  assert.equal(malformedId.ok, false);
  assert.equal(tabs.calls.create.length, 0);
  assert.equal(windows.calls.getLastFocused.length, 0);

  bridge.responses.push({
    ok: true,
    result: {
      kind: "saved_url_action",
      action_id: 14,
      url: "file:///tmp/not-http",
    },
  });
  await controller.pollNow();
  assert.equal(tabs.calls.create.length, 0);
  assert.equal(windows.calls.getLastFocused.length, 0);
  assert.deepEqual(bridge.sent.at(-1).request, {
    type: "saved_url_report",
    action_id: 14,
    outcome: "failed",
  });
});

test("saved-url polling starts immediately, backs off, and reconnects", async () => {
  await loadModules();
  const scheduler = fakeScheduler();
  const bridge = fakeBridge();
  const controller = worker.createSavedUrlController({
    bridge,
    tabs: fakeTabs([]),
    windows: fakeCommandWindows(),
    pollIntervalMs: 700,
    retryIntervalMs: 1400,
    maxRetryIntervalMs: 5000,
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });

  controller.start();
  assert.equal(scheduler.tasks.length, 1);
  assert.equal(scheduler.tasks[0].delay, 0, "startup polls without waiting");

  bridge.responses.push({
    ok: false,
    error: { code: "disconnected", message: "The Turbo Launcher connection closed" },
  });
  await scheduler.tasks[0].callback();
  assert.equal(controller.state.status, "retrying");
  assert.equal(scheduler.tasks[1].delay, 1400);

  bridge.responses.push({
    ok: false,
    error: { code: "disconnected", message: "The Turbo Launcher connection closed" },
  });
  await scheduler.tasks[1].callback();
  assert.equal(scheduler.tasks[2].delay, 2800);

  bridge.responses.push({
    ok: false,
    error: { code: "unavailable", message: "The native host is unavailable" },
  });
  await scheduler.tasks[2].callback();
  assert.equal(scheduler.tasks[3].delay, 5000, "backoff is bounded");

  bridge.responses.push({ ok: true, result: { kind: "saved_url_idle" } });
  await scheduler.tasks[3].callback();
  assert.equal(controller.state.status, "ready");
  assert.equal(scheduler.tasks[4].delay, 700, "success restores the base cadence");

  bridge.fireDisconnect();
  assert.equal(controller.state.status, "disconnected");

  bridge.responses.push({ ok: true, result: { kind: "saved_url_idle" } });
  await controller.pollNow();
  assert.equal(controller.state.status, "ready", "a later poll reconnects");

  controller.stop();
  assert.equal(scheduler.tasks[4].cancelled, true);
});

test("saved-url polling fails closed on an incompatible resident", async () => {
  await loadModules();
  const scheduler = fakeScheduler();
  const bridge = fakeBridge();
  const controller = worker.createSavedUrlController({
    bridge,
    tabs: fakeTabs([]),
    windows: fakeCommandWindows(),
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });

  controller.start();
  bridge.responses.push({
    ok: false,
    error: { code: "incompatible", message: "The launcher response version is unsupported" },
  });
  await scheduler.tasks[0].callback();

  assert.equal(controller.state.status, "incompatible");
  assert.equal(scheduler.tasks.length, 1, "no retry loop after a version mismatch");
});

test("live tab code never persists metadata or reads history", async () => {
  await loadModules();
  for (const file of ["service-worker.mjs", "options.mjs", "protocol.mjs"]) {
    const source = readFileSync(join(extensionDir, file), "utf8");
    assert.equal(source.includes("chrome.storage"), false, file);
    assert.equal(source.includes("chrome.history"), false, file);
    assert.equal(source.includes("downloads"), false, file);
  }
});

test("URL, title, and favicon availability changes are relevant tab updates", async () => {
  await loadModules();
  assert.equal(
    worker.tabsUpdateNeedsRefresh({ url: "https://example.com/a" }),
    true,
  );
  assert.equal(worker.tabsUpdateNeedsRefresh({ title: "A" }), true);
  assert.equal(worker.tabsUpdateNeedsRefresh({ title: "", url: "" }), true);
  assert.equal(
    worker.tabsUpdateNeedsRefresh({
      favIconUrl: "https://example.com/favicon.ico",
    }),
    true,
  );
  for (const changeInfo of [
    {},
    null,
    undefined,
    { status: "complete" },
    { audible: true },
    { pinned: true },
    { mutedInfo: { muted: true } },
  ]) {
    assert.equal(
      worker.tabsUpdateNeedsRefresh(changeInfo),
      false,
      JSON.stringify(changeInfo),
    );
  }
});

test("tab lifecycle events coalesce into one complete snapshot refresh", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(2);
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    makeGeneration: () => 21,
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });
  worker.connectTabsRefreshEvents({ tabs, controller });
  await controller.start();
  assert.equal(snapshotCount(bridge), 1);
  assert.equal(tabs.calls.query.length, 1);

  rows[0].title = "Renamed";
  rows.splice(1, 1);
  const created = {
    id: 3,
    windowId: 2,
    title: "Tab 003",
    url: "https://example.com/tab/003",
    incognito: false,
  };
  rows.push(created);

  tabs.onCreated.fire(created);
  tabs.onUpdated.fire(1, { title: "Renamed" });
  tabs.onActivated.fire({ tabId: 3, windowId: 2 });
  tabs.onRemoved.fire(2, { windowId: 2, isWindowClosing: false });

  assert.equal(scheduler.tasks.length, 1, "a burst shares one scheduled refresh");
  await scheduler.tasks[0].callback();
  assert.equal(tabs.calls.query.length, 2);
  assert.equal(snapshotCount(bridge), 2);
  const refreshed = lastSnapshot(bridge);
  assert.equal(refreshed.generation, 21);
  assert.deepEqual(
    refreshed.tabs.map((tab) => tab.tab_id),
    [1, 3],
  );
  assert.equal(refreshed.tabs[0].title, "Renamed");

  tabs.onUpdated.fire(1, { status: "complete" });
  tabs.onUpdated.fire(1, { pinned: true });
  tabs.onUpdated.fire(1, { audible: false });
  assert.equal(scheduler.tasks.length, 1, "irrelevant updates never schedule");
  assert.equal(tabs.calls.query.length, 2);
});

test("a URL that arrives after creation is reflected by a later update", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = [{ id: 9, windowId: 2, title: "Pending", incognito: false }];
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    makeGeneration: () => 22,
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });
  worker.connectTabsRefreshEvents({ tabs, controller });
  await controller.start();
  assert.equal(lastSnapshot(bridge).total, 0, "a tab without a URL is not listed");

  tabs.onCreated.fire(rows[0]);
  assert.equal(scheduler.tasks.length, 1);
  await scheduler.tasks[0].callback();
  assert.equal(lastSnapshot(bridge).total, 0);

  rows[0].url = "https://example.com/late";
  tabs.onUpdated.fire(9, { url: rows[0].url });
  assert.equal(scheduler.tasks.length, 2);
  await scheduler.tasks[1].callback();

  const refreshed = lastSnapshot(bridge);
  assert.equal(refreshed.total, 1);
  assert.equal(refreshed.tabs[0].tab_id, 9);
  assert.equal(refreshed.tabs[0].url, "https://example.com/late");
});

test("a change during publication schedules one trailing snapshot", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(4);
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    makeGeneration: () => 23,
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });
  worker.connectTabsRefreshEvents({ tabs, controller });
  await controller.start();
  assert.equal(snapshotCount(bridge), 1);

  tabs.onActivated.fire({ tabId: 1, windowId: 2 });
  assert.equal(scheduler.tasks.length, 1);
  let release;
  bridge.responses.push(
    (envelope) =>
      new Promise((resolve) => {
        release = () => resolve(acceptedSnapshot(envelope));
      }),
  );
  const inFlight = scheduler.tasks[0].callback();
  await settle();
  assert.equal(tabs.calls.query.length, 2, "the refresh query is in flight");
  assert.equal(typeof release, "function");

  rows.splice(2, 1);
  rows[2].url = "https://example.com/tab/004?moved=1";
  const created = {
    id: 5,
    windowId: 2,
    title: "Tab 005",
    url: "https://example.com/tab/005",
    incognito: false,
  };
  rows.push(created);
  tabs.onRemoved.fire(3, { windowId: 2, isWindowClosing: false });
  tabs.onUpdated.fire(4, { url: rows[2].url });
  tabs.onCreated.fire(created);
  assert.equal(
    scheduler.tasks.length,
    1,
    "events during publication wait for one trailing update",
  );

  release();
  await inFlight;
  assert.equal(snapshotCount(bridge), 2);
  assert.equal(scheduler.tasks.length, 2, "exactly one trailing refresh is queued");
  await scheduler.tasks[1].callback();
  assert.equal(snapshotCount(bridge), 3);
  const final = lastSnapshot(bridge);
  assert.deepEqual(
    final.tabs.map((tab) => tab.tab_id),
    [1, 2, 4, 5],
  );
  assert.equal(final.tabs[2].url, "https://example.com/tab/004?moved=1");
});

test("a closing window bursts removals into one refresh", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(3);
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    makeGeneration: () => 27,
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });
  worker.connectTabsRefreshEvents({ tabs, controller });
  await controller.start();
  assert.equal(snapshotCount(bridge), 1);

  rows.length = 0;
  for (const tabId of [1, 2, 3]) {
    tabs.onRemoved.fire(tabId, { windowId: 2, isWindowClosing: true });
  }
  assert.equal(scheduler.tasks.length, 1, "the close burst shares one refresh");
  await scheduler.tasks[0].callback();

  assert.equal(tabs.calls.query.length, 2);
  const refreshed = lastSnapshot(bridge);
  assert.equal(refreshed.total, 0);
  assert.deepEqual(refreshed.tabs, []);
});

test("an ordinary opt-out also cancels queued refresh work", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(2);
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  let generation = 27;
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    makeGeneration: () => {
      generation += 1;
      return generation;
    },
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });
  worker.connectTabsRefreshEvents({ tabs, controller });
  await controller.start();

  tabs.onCreated.fire({
    id: 3,
    windowId: 2,
    title: "Tab 003",
    url: "https://example.com/tab/003",
  });
  const queued = scheduler.tasks.at(-1);
  await controller.stop();
  assert.equal(queued.cancelled, true);

  await queued.callback();
  assert.equal(tabs.calls.query.length, 1, "an opt-out never queries again");
  assert.equal(snapshotCount(bridge), 1);
});

test("revocation cancels queued refresh work and blocks later queries", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(2);
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    makeGeneration: () => 24,
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });
  worker.connectTabsRefreshEvents({ tabs, controller });
  await controller.start();
  assert.equal(tabs.calls.query.length, 1);

  tabs.onCreated.fire({
    id: 3,
    windowId: 2,
    title: "Tab 003",
    url: "https://example.com/tab/003",
  });
  assert.equal(scheduler.tasks.length, 1);
  await controller.stop({ revoked: true });
  assert.equal(scheduler.tasks[0].cancelled, true);

  await scheduler.tasks[0].callback();
  assert.equal(tabs.calls.query.length, 1, "a revoked session never queries again");
  assert.equal(snapshotCount(bridge), 1);

  tabs.onActivated.fire({ tabId: 1, windowId: 2 });
  assert.equal(scheduler.tasks.length, 1, "revoked events schedule nothing");
});

test("disconnect cancels queued refresh work and blocks later queries", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(2);
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    makeGeneration: () => 25,
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });
  worker.connectTabsRefreshEvents({ tabs, controller });
  await controller.start();
  assert.equal(tabs.calls.query.length, 1);

  tabs.onRemoved.fire(1, { windowId: 2, isWindowClosing: true });
  assert.equal(scheduler.tasks.length, 1);
  bridge.fireDisconnect();
  assert.equal(controller.state.status, "disconnected");
  assert.equal(scheduler.tasks[0].cancelled, true);

  await scheduler.tasks[0].callback();
  assert.equal(tabs.calls.query.length, 1, "a disconnected session never queries again");
  assert.equal(snapshotCount(bridge), 1);

  tabs.onCreated.fire({
    id: 4,
    windowId: 2,
    title: "Tab 004",
    url: "https://example.com/tab/004",
  });
  assert.equal(scheduler.tasks.length, 1, "disconnected events schedule nothing");
});

test("refresh events are inert before a session and detach cleanly", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(2);
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  const controller = worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    makeGeneration: () => 26,
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
  });
  const wiring = worker.connectTabsRefreshEvents({ tabs, controller });

  tabs.onCreated.fire(rows[0]);
  tabs.onActivated.fire({ tabId: 1, windowId: 2 });
  tabs.onUpdated.fire(1, { url: "https://example.com/tab/001" });
  assert.equal(scheduler.tasks.length, 0);
  assert.equal(tabs.calls.query.length, 0);

  await controller.start();
  tabs.onUpdated.fire(1, { title: "Renamed" });
  assert.equal(scheduler.tasks.length, 1);

  wiring.disconnect();
  tabs.onUpdated.fire(1, { title: "Renamed again" });
  assert.equal(scheduler.tasks.length, 1, "a detached wiring schedules nothing");
});

test("protocol builds only bounded v3 favicon batches", async () => {
  await loadModules();
  const data = protocol.encodeBase64(new Uint8Array([1, 2, 3]));
  const batch = protocol.buildTabsFaviconsRequest(9, {
    generation: 4,
    revision: 2,
    favicons: [
      {
        tab_id: 1,
        window_id: 2,
        url: "https://example.com/a",
        data,
      },
    ],
  });
  assert.deepEqual(batch, {
    protocol: protocol.PROTOCOL_VERSION,
    id: 9,
    request: {
      type: "tabs_favicons",
      generation: 4,
      revision: 2,
      favicons: [
        {
          tab_id: 1,
          window_id: 2,
          url: "https://example.com/a",
          data,
        },
      ],
    },
  });

  const favicon = (index) => ({
    tab_id: index + 1,
    window_id: 2,
    url: `https://example.com/${index}`,
    data,
  });
  assert.throws(() =>
    protocol.buildTabsFaviconsRequest(1, {
      generation: 4,
      revision: 2,
      favicons: Array.from(
        { length: protocol.MAX_LIVE_FAVICONS_PER_MESSAGE + 1 },
        (_, index) => favicon(index),
      ),
    }),
  );
  for (const fields of [
    { generation: 0, revision: 2, favicons: [favicon(1)] },
    { generation: 4, revision: 0, favicons: [favicon(1)] },
    {
      generation: 4,
      revision: 2,
      favicons: [{ ...favicon(1), url: "chrome://settings" }],
    },
    {
      generation: 4,
      revision: 2,
      favicons: [{ ...favicon(1), tab_id: 0 }],
    },
    {
      generation: 4,
      revision: 2,
      favicons: [{ ...favicon(1), data: "" }],
    },
    {
      generation: 4,
      revision: 2,
      favicons: [{ ...favicon(1), data: "A".repeat(protocol.MAX_LIVE_FAVICON_BASE64_BYTES + 4) }],
    },
    {
      generation: 4,
      revision: 2,
      favicons: [{ ...favicon(1), extra: true }],
    },
  ]) {
    assert.throws(() => protocol.buildTabsFaviconsRequest(1, fields));
  }
});

function faviconController(bridge, tabs, options = {}) {
  return worker.createTabsController({
    bridge,
    permissions: fakePermissions({ granted: true }),
    tabs,
    makeGeneration: () => 41,
    ...options,
  });
}

test("live metadata is published before deferred browser-cached icons", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(2);
  const tabs = fakeEventTabs(rows);
  const pending = [];
  const controller = faviconController(bridge, tabs, {
    fetchFavicon: (pageUrl, options) =>
      new Promise((resolve) => pending.push({ pageUrl, options, resolve })),
  });
  await controller.start();

  assert.equal(
    bridge.sent.filter((message) => message.request.type === "tabs_snapshot").length,
    1,
    "metadata was published without waiting for any capture",
  );
  assert.equal(
    bridge.sent.filter((message) => message.request.type === "tabs_favicons").length,
    0,
  );
  assert.equal(pending.length, 1, "only one capture is in flight");

  const data = protocol.encodeBase64(new Uint8Array([4, 5, 6]));
  pending[0].resolve(data);
  await settle();
  assert.equal(pending.length, 2);
  assert.deepEqual(pending.map((call) => call.pageUrl), rows.map((row) => row.url));
  pending[1].resolve(data);
  await controller.faviconsSettled();

  const batches = bridge.sent.filter(
    (message) => message.request.type === "tabs_favicons",
  );
  assert.equal(batches.length, 1);
  assert.equal(batches[0].request.generation, 41);
  assert.ok(batches[0].request.revision > 0);
  assert.deepEqual(
    batches[0].request.favicons.map((favicon) => ({
      tab_id: favicon.tab_id,
      window_id: favicon.window_id,
      url: favicon.url,
      data: favicon.data,
    })),
    rows.map((row) => ({
      tab_id: row.id,
      window_id: row.windowId,
      url: row.url,
      data,
    })),
  );
});

test("favicon capture sends at most sixteen images per batch", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(17);
  const tabs = fakeEventTabs(rows);
  const data = protocol.encodeBase64(new Uint8Array([8, 9]));
  const controller = faviconController(bridge, tabs, {
    fetchFavicon: async () => data,
  });
  await controller.start();
  await controller.faviconsSettled();

  const batches = bridge.sent.filter(
    (message) => message.request.type === "tabs_favicons",
  );
  assert.equal(batches.length, 2);
  assert.deepEqual(
    batches.map((batch) => batch.request.favicons.length),
    [16, 1],
  );
  assert.deepEqual(
    batches.map((batch) => batch.request.revision),
    [batches[0].request.revision, batches[0].request.revision],
  );
});

test("a capture deadline drops one unavailable image and never retries it", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(1);
  const tabs = fakeEventTabs(rows);
  const timers = [];
  let captureOptions;
  const controller = faviconController(bridge, tabs, {
    fetchFavicon: (_pageUrl, options) => {
      captureOptions = options;
      return new Promise(() => {});
    },
    scheduleIconTimeout(callback, delay) {
      const task = { callback, delay, cancelled: false };
      timers.push(task);
      return task;
    },
    cancelIconTimeout(task) {
      task.cancelled = true;
    },
  });
  await controller.start();
  assert.equal(timers.length, 1);
  assert.equal(timers[0].delay, 1000);
  timers[0].callback();
  await controller.faviconsSettled();

  assert.equal(captureOptions.signal.aborted, true);
  assert.equal(
    bridge.sent.filter((message) => message.request.type === "tabs_favicons").length,
    0,
  );
  assert.equal(controller.state.status, "active");
});

test("a favicon-only update refreshes metadata and captures from the page URL", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(2);
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  const captured = [];
  const data = protocol.encodeBase64(new Uint8Array([3, 1, 4]));
  const controller = faviconController(bridge, tabs, {
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
    fetchFavicon: async (pageUrl) => {
      captured.push(pageUrl);
      return data;
    },
  });
  worker.connectTabsRefreshEvents({ tabs, controller });
  await controller.start();
  await controller.faviconsSettled();
  const before = bridge.sent.filter(
    (message) => message.request.type === "tabs_favicons",
  ).length;

  tabs.onUpdated.fire(1, {
    favIconUrl: "https://cache.example/favicon.ico",
  });
  assert.equal(scheduler.tasks.length, 1);
  await scheduler.tasks[0].callback();
  await controller.faviconsSettled();

  assert.equal(
    bridge.sent.filter((message) => message.request.type === "tabs_snapshot")
      .length,
    2,
    "the favicon arrival triggers one complete metadata refresh",
  );
  assert.equal(
    bridge.sent.filter((message) => message.request.type === "tabs_favicons")
      .length,
    before + 1,
  );
  assert.deepEqual(captured, [
    ...rows.map((row) => row.url),
    ...rows.map((row) => row.url),
  ]);
  assert.equal(
    bridge.sent.some((message) =>
      JSON.stringify(message).includes("cache.example"),
    ),
    false,
    "the browser-provided favicon URL is never a download destination",
  );
});

test("stop aborts an in-flight capture and sends no superseded batch", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(2);
  const tabs = fakeEventTabs(rows);
  const pending = [];
  const controller = faviconController(bridge, tabs, {
    fetchFavicon: (_pageUrl, options) =>
      new Promise((resolve) => pending.push({ options, resolve })),
  });
  await controller.start();
  assert.equal(pending.length, 1);
  assert.equal(pending[0].options.signal.aborted, false);

  await controller.stop();
  assert.equal(pending[0].options.signal.aborted, true);
  pending[0].resolve(protocol.encodeBase64(new Uint8Array([1])));
  await controller.faviconsSettled();

  assert.equal(
    bridge.sent.filter((message) => message.request.type === "tabs_favicons").length,
    0,
  );
});

test("a newer publication aborts the previous capture before its batch", async () => {
  await loadModules();
  const bridge = fakeBridge();
  const rows = tabRows(2);
  const tabs = fakeEventTabs(rows);
  const scheduler = fakeScheduler();
  const pending = [];
  const iconTimers = [];
  const data = protocol.encodeBase64(new Uint8Array([6]));
  const controller = faviconController(bridge, tabs, {
    scheduleTask: scheduler.schedule,
    cancelTask: scheduler.cancel,
    scheduleIconTimeout(callback, delay) {
      const task = { callback, delay, cancelled: false };
      iconTimers.push(task);
      return task;
    },
    cancelIconTimeout(task) {
      task.cancelled = true;
    },
    fetchFavicon: (_pageUrl, options) =>
      new Promise((resolve) => pending.push({ options, resolve })),
  });
  worker.connectTabsRefreshEvents({ tabs, controller });
  await controller.start();
  assert.equal(pending.length, 1);

  tabs.onActivated.fire({ tabId: 1, windowId: 2 });
  assert.equal(scheduler.tasks.length, 1);
  await scheduler.tasks[0].callback();
  assert.equal(pending[0].options.signal.aborted, true);

  pending[0].resolve(data);
  await settle();
  assert.equal(
    bridge.sent.filter((message) => message.request.type === "tabs_favicons").length,
    0,
    "a batch from the replaced capture never reaches the resident",
  );
  assert.equal(pending.length, 2, "the current publication captures again");
  pending[1].resolve(data);
  await settle();
  assert.equal(pending.length, 3, "the batch captures each exact tab in turn");
  pending[2].resolve(data);
  await controller.faviconsSettled();
  assert.equal(
    bridge.sent.filter((message) => message.request.type === "tabs_favicons").length,
    1,
  );
  assert.ok(iconTimers.every((task) => task.cancelled), "no capture timer leaks");
});
