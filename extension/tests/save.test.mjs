// Contract tests for the Turbo Launcher Brave companion.
//
// These tests stay local and benign: no browser is launched, no native host is
// installed, and no profile data is read. The native side of the same contract
// is exercised by the Rust tests.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const extensionDir = join(dirname(fileURLToPath(import.meta.url)), "..");

let protocol;
let worker;
let popup;
let options;

async function loadModules() {
  protocol ??= await import("../protocol.mjs");
  worker ??= await import("../service-worker.mjs");
  popup ??= await import("../popup.mjs");
  options ??= await import("../options.mjs");
}

function manifest() {
  return JSON.parse(readFileSync(join(extensionDir, "manifest.json"), "utf8"));
}

function hostTemplate() {
  return JSON.parse(
    readFileSync(join(extensionDir, "native-host-manifest.json.in"), "utf8"),
  );
}

function fakePortFactory() {
  const ports = [];
  function connectNative(name) {
    const listeners = [];
    const disconnectListeners = [];
    const port = {
      name,
      sent: [],
      closed: false,
      postMessage(message) {
        this.sent.push(message);
      },
      disconnect() {
        this.closed = true;
        for (const listener of disconnectListeners) listener();
      },
      onMessage: {
        addListener(listener) {
          listeners.push(listener);
        },
      },
      onDisconnect: {
        addListener(listener) {
          disconnectListeners.push(listener);
        },
      },
      reply(message) {
        for (const listener of listeners) listener(message);
      },
      failDisconnect() {
        this.disconnected = true;
        for (const listener of disconnectListeners) listener();
      },
    };
    ports.push(port);
    return port;
  }
  return { connectNative, ports };
}

const flush = () => new Promise((resolve) => setImmediate(resolve));

test("manifest keeps the companion to activeTab, favicon, and native messaging", () => {
  const value = manifest();
  assert.equal(value.manifest_version, 3);
  assert.equal(value.background.type, "module");
  assert.equal(value.background.service_worker, "service-worker.mjs");
  assert.equal(value.action.default_popup, "popup.html");
  assert.equal(value.options_ui.page, "options.html");
  assert.deepEqual(
    [...value.permissions].sort(),
    ["activeTab", "favicon", "nativeMessaging"],
  );
  assert.equal(value.permissions.includes("tabs"), false);
  assert.deepEqual(value.optional_permissions, ["tabs"]);
  assert.equal(value.permissions.includes("history"), false);
  assert.equal(value.permissions.includes("storage"), false);
  assert.equal(value.host_permissions, undefined);
  assert.equal(value.content_scripts, undefined);
  assert.equal(value.incognito, "not_allowed");
});

test("native host template names one exact origin and an absolute host", () => {
  const value = hostTemplate();
  assert.equal(value.type, "stdio");
  assert.match(value.name, /^[a-z0-9_.]+$/);
  assert.deepEqual(value.allowed_origins, [
    "chrome-extension://__EXTENSION_ID__/",
  ]);
  assert.equal(value.path, "__HOST_PATH__");
  assert.ok(value.description.length > 0);
});

test("protocol accepts checked wire offsets beyond the former ceiling", async () => {
  await loadModules();
  const page = protocol.buildListRequest(1, 100_001, protocol.DEFAULT_LIST_LIMIT);
  assert.equal(page.request.offset, 100_001);
  assert.equal(page.request.limit, protocol.DEFAULT_LIST_LIMIT);
  assert.equal(protocol.buildListRequest(1, 0xffff_ffff, 100).request.offset, 0xffff_ffff);

  for (const offset of [-1, 1.5, 0x1_0000_0000, Number.MAX_SAFE_INTEGER + 1, NaN, "1"]) {
    assert.throws(
      () => protocol.buildListRequest(1, offset),
      protocol.ProtocolError,
      `offset ${offset}`,
    );
  }
});

test("protocol builders produce versioned bounded typed requests", async () => {
  await loadModules();
  const status = protocol.buildStatusRequest(7, "https://example.com/a?q=1#f");
  assert.deepEqual(status, {
    protocol: protocol.PROTOCOL_VERSION,
    id: 7,
    request: { type: "status", url: "https://example.com/a?q=1#f" },
  });

  const save = protocol.buildSaveRequest(8, {
    name: "Café",
    url: "https://example.com/a",
    icon: { kind: "bytes", data: protocol.encodeBase64(new Uint8Array([1, 2, 3])) },
  });
  assert.equal(save.protocol, protocol.PROTOCOL_VERSION);
  assert.equal(save.request.type, "save");
  assert.equal(save.request.name, "Café");

  assert.throws(() => protocol.buildSaveRequest(0, { name: "a", url: "https://a.test" }));
  assert.throws(() =>
    protocol.buildSaveRequest(1, { name: "a".repeat(201), url: "https://a.test" }),
  );
  assert.throws(() =>
    protocol.buildSaveRequest(1, { name: "a", url: "https://a.test" + "x".repeat(4096) }),
  );
  assert.throws(() =>
    protocol.buildSaveRequest(1, {
      name: "a",
      url: "https://a.test",
      icon: { kind: "bytes", data: "x".repeat(protocol.MAX_ICON_BASE64_BYTES + 1) },
    }),
  );
  assert.throws(() => protocol.buildSaveRequest(1, { name: "a", url: "file:///tmp/x" }));
  assert.throws(() =>
    protocol.buildSaveRequest(1, {
      name: "a",
      url: "https://a.test",
      icon: { kind: "url", url: "javascript:alert(1)" },
    }),
  );
  assert.throws(() =>
    protocol.buildUpdateRequest(1, {
      originalUrl: "https://a.test",
      name: "a",
      url: "https://a.test",
      icon: { kind: "bytes", data: "abcd" },
      extra: true,
    }),
  );
  assert.throws(() => protocol.buildDeleteRequest(1, "not a url"));
});

test("protocol base64 is bounded and strict", async () => {
  await loadModules();
  for (const bytes of [
    new Uint8Array(0),
    new Uint8Array([0, 1, 2]),
    new Uint8Array([255, 254, 253, 252]),
  ]) {
    const encoded = protocol.encodeBase64(bytes);
    assert.deepEqual(protocol.decodeBase64(encoded, protocol.MAX_ICON_BYTES), bytes);
  }
  assert.throws(() => protocol.decodeBase64("!!!!", protocol.MAX_ICON_BYTES));
  assert.throws(() => protocol.decodeBase64("a", protocol.MAX_ICON_BYTES));
  assert.throws(() => protocol.decodeBase64("YQ==", 0));
  assert.throws(() =>
    protocol.decodeBase64("YQ==".repeat(protocol.MAX_ICON_BASE64_BYTES), protocol.MAX_ICON_BYTES),
  );
});

test("protocol parses only matching versioned responses", async () => {
  await loadModules();
  assert.deepEqual(
    protocol.parseResponse(
      {
        protocol: protocol.PROTOCOL_VERSION,
        id: 4,
        ok: true,
        result: { kind: "status", saved: true, link: { name: "A", url: "https://a.test", has_icon: false } },
      },
      4,
    ),
    {
      ok: true,
      result: { kind: "status", saved: true, link: { name: "A", url: "https://a.test", has_icon: false } },
    },
  );
  assert.throws(() =>
    protocol.parseResponse({ protocol: protocol.PROTOCOL_VERSION + 1, id: 4, ok: true, result: {} }, 4),
  );
  assert.throws(() => protocol.parseResponse({ protocol: protocol.PROTOCOL_VERSION, id: 5, ok: true, result: {} }, 4));
  const failure = protocol.parseResponse(
    { protocol: protocol.PROTOCOL_VERSION, id: 4, ok: false, error: { code: "write_failed", message: "disk full" } },
    4,
  );
  assert.equal(failure.ok, false);
  assert.equal(failure.error.code, "write_failed");
});

test("native bridge serializes requests, correlates replies, and reconnects", async () => {
  await loadModules();
  const { connectNative, ports } = fakePortFactory();
  const bridge = worker.createNativeBridge({
    connectNative,
    nativeHostName: protocol.NATIVE_HOST_NAME,
    timeoutMs: 500,
  });
  assert.equal(ports.length, 0);

  const first = bridge.request({ protocol: protocol.PROTOCOL_VERSION, id: 1, request: { type: "ping" } });
  const second = bridge.request({ protocol: protocol.PROTOCOL_VERSION, id: 2, request: { type: "ping" } });
  assert.equal(ports.length, 1);
  assert.equal(ports[0].name, protocol.NATIVE_HOST_NAME);
  assert.equal(ports[0].sent.length, 1, "requests are serialized");

  ports[0].reply({ protocol: protocol.PROTOCOL_VERSION, id: 1, ok: true, result: { kind: "pong" } });
  assert.deepEqual(await first, { ok: true, result: { kind: "pong" } });
  await flush();
  assert.equal(ports[0].sent.length, 2);

  ports[0].reply({
    protocol: protocol.PROTOCOL_VERSION,
    id: 2,
    ok: false,
    error: { code: "busy", message: "The saved links worker is busy; try again" },
  });
  const failed = await second;
  assert.equal(failed.ok, false);
  assert.equal(failed.error.code, "busy");

  const third = bridge.request({ protocol: protocol.PROTOCOL_VERSION, id: 3, request: { type: "ping" } });
  assert.equal(ports[0].sent.length, 3);
  ports[0].disconnect();
  const rejected = await third;
  assert.equal(rejected.ok, false);
  assert.equal(rejected.error.code, "disconnected");

  const fourth = bridge.request({ protocol: protocol.PROTOCOL_VERSION, id: 4, request: { type: "ping" } });
  assert.equal(ports.length, 2, "a later request reconnects");
  ports[1].reply({ protocol: protocol.PROTOCOL_VERSION, id: 4, ok: true, result: { kind: "pong" } });
  assert.equal((await fourth).ok, true);
});

test("native bridge reports unavailable hosts and timeouts honestly", async () => {
  await loadModules();
  const { connectNative, ports } = fakePortFactory();
  const bridge = worker.createNativeBridge({
    connectNative,
    nativeHostName: protocol.NATIVE_HOST_NAME,
    timeoutMs: 25,
  });
  const request = bridge.request({ protocol: protocol.PROTOCOL_VERSION, id: 1, request: { type: "ping" } });
  const result = await request;
  assert.equal(result.ok, false);
  assert.equal(result.error.code, "timeout");
  assert.equal(ports[0].closed, true, "a timeout drops the stale port");

  const throwing = worker.createNativeBridge({
    connectNative() {
      throw new Error("no host");
    },
    nativeHostName: protocol.NATIVE_HOST_NAME,
    timeoutMs: 25,
  });
  const unavailable = await throwing.request({
    protocol: protocol.PROTOCOL_VERSION,
    id: 1,
    request: { type: "ping" },
  });
  assert.equal(unavailable.ok, false);
  assert.equal(unavailable.error.code, "unavailable");
});

test("native bridge fails closed on a mismatched resident protocol", async () => {
  await loadModules();
  const { connectNative, ports } = fakePortFactory();
  const bridge = worker.createNativeBridge({
    connectNative,
    nativeHostName: protocol.NATIVE_HOST_NAME,
    timeoutMs: 500,
  });
  const pending = bridge.request({
    protocol: protocol.PROTOCOL_VERSION,
    id: 1,
    request: { type: "ping" },
  });

  ports[0].reply({
    protocol: protocol.PROTOCOL_VERSION + 1,
    id: 1,
    ok: true,
    result: { kind: "pong" },
  });
  const result = await pending;
  assert.equal(result.ok, false);
  assert.equal(result.error.code, "incompatible");
  assert.equal(ports[0].closed, true, "the stale port is dropped");
});

test("popup shows saved status and saves the active page exactly once", async () => {
  await loadModules();
  const results = [];
  const sent = [];
  const tab = { url: "https://example.com/a", title: "Example" };
  const controller = popup.createPopupController({
    getActiveTab: async () => tab,
    send: async (message) => {
      sent.push(message);
      if (message.kind === "request" && message.request.request.type === "status") {
        return {
          ok: true,
          result: { kind: "status", saved: false, link: null },
        };
      }
      return {
        ok: true,
        result: {
          kind: "saved",
          created: true,
          link: { name: "Example", url: tab.url, has_icon: true },
        },
      };
    },
    readFavicon: async () => null,
    render: (state) => results.push(state),
  });

  await controller.init();
  assert.equal(results.at(-1).kind, "unsaved");
  assert.equal(results.at(-1).name, "Example");

  await controller.save();
  assert.deepEqual(sent.at(-1), {
    kind: "save-page",
    tab: { url: tab.url, title: tab.title },
    name: "Example",
  });
  assert.equal(results.at(-1).kind, "saved");
  assert.equal(controller.state.current.kind, "saved");
});

test("popup reports an already saved exact URL without a second write", async () => {
  await loadModules();
  const sent = [];
  const controller = popup.createPopupController({
    getActiveTab: async () => ({ url: "https://example.com/a", title: "Example" }),
    send: async (message) => {
      sent.push(message);
      return {
        ok: true,
        result: {
          kind: "saved",
          created: false,
          link: { name: "Saved name", url: "https://example.com/a", has_icon: false },
        },
      };
    },
    readFavicon: async () => null,
    render: () => {},
  });
  await controller.init();
  await controller.save();
  assert.equal(controller.state.current.kind, "already-saved");
  assert.equal(
    sent.filter((message) => message.kind === "save-page").length,
    1,
  );
});

test("popup keeps failures visible and never claims a save", async () => {
  await loadModules();
  const results = [];
  const controller = popup.createPopupController({
    getActiveTab: async () => ({ url: "https://example.com/a", title: "Example" }),
    send: async (message) => {
      if (message.kind === "request") {
        return { ok: true, result: { kind: "status", saved: false, link: null } };
      }
      return {
        ok: false,
        error: { code: "write_failed", message: "The saved links file couldn't be saved" },
      };
    },
    readFavicon: async () => null,
    render: (state) => results.push(state),
  });
  await controller.init();
  await controller.save();
  assert.equal(results.at(-1).kind, "error");
  assert.equal(results.at(-1).message, "The saved links file couldn't be saved");
  assert.equal(controller.state.current.kind, "unsaved");

  const unsupported = popup.createPopupController({
    getActiveTab: async () => ({ url: "chrome://settings", title: "Settings" }),
    send: async () => assert.fail("unsupported pages never reach the host"),
    readFavicon: async () => null,
    render: () => {},
  });
  await unsupported.init();
  assert.equal(unsupported.state.current.kind, "unsupported");
});

test("service worker attaches a Brave favicon when available and falls back otherwise", async () => {
  await loadModules();
  const replies = [];
  const bridge = {
    request: async (message) => {
      replies.push(message);
      return {
        ok: true,
        result: {
          kind: "saved",
          created: true,
          link: { name: "Example", url: "https://example.com/a", has_icon: true },
        },
      };
    },
  };
  const controller = worker.createSavePageHandler({
    bridge,
    fetchFavicon: async () => protocol.encodeBase64(new Uint8Array([9, 9, 9])),
  });
  const saved = await controller.savePage({
    url: "https://example.com/a",
    title: "Example",
  });
  assert.equal(saved.ok, true);
  assert.deepEqual(
    replies[0].request.icon,
    { kind: "bytes", data: protocol.encodeBase64(new Uint8Array([9, 9, 9])) },
  );

  const fallback = worker.createSavePageHandler({
    bridge,
    fetchFavicon: async () => null,
  });
  await fallback.savePage({ url: "https://example.com/b", title: "B" });
  assert.equal(replies[1].request.icon, undefined);

  await fallback.savePage({
    url: "https://example.com/c",
    title: "Title",
    name: "Edited name",
  });
  assert.equal(replies[2].request.name, "Edited name");

  const unsupported = await fallback.savePage({
    url: "chrome://settings",
    title: "Settings",
  });
  assert.equal(unsupported.ok, false);
  assert.equal(unsupported.error.code, "unsupported_page");
});

test("options lists and mutates the same committed catalog with explicit icons", async () => {
  await loadModules();
  const requests = [];
  const rendered = [];
  let commitSucceeds = true;
  const controller = options.createOptionsController({
    send: async (message) => {
      requests.push(message);
      if (!commitSucceeds && message.kind === "request") {
        return {
          ok: false,
          error: { code: "write_failed", message: "The saved links file couldn't be saved" },
        };
      }
      const request = message.request;
      if (request.type === "list") {
        return {
          ok: true,
          result: {
            kind: "links",
            links: [{ name: "A", url: "https://a.test/", has_icon: false }],
            total: 1,
            next_offset: null,
          },
        };
      }
      return {
        ok: true,
        result: {
          kind: request.type === "delete" ? "deleted" : request.type === "save" ? "saved" : "updated",
          created: true,
          link: { name: "A", url: request.url ?? request.original_url, has_icon: true },
        },
      };
    },
    readFileBytes: async () => new Uint8Array([1, 2, 3]),
    render: (state) => rendered.push(state),
  });

  await controller.load();
  assert.equal(rendered.at(-1).links.length, 1);

  await controller.add({
    name: "A",
    url: "https://a.test/",
    iconFile: { name: "a.png", size: 3 },
    iconUrl: "",
  });
  const save = requests.at(-1).request;
  assert.equal(save.type, "save");
  assert.equal(save.icon.kind, "bytes");
  assert.equal(rendered.at(-1).kind, "saved");

  await controller.add({
    name: "A",
    url: "https://a.test/",
    iconFile: null,
    iconUrl: "https://a.test/icon.png",
  });
  assert.deepEqual(requests.at(-1).request.icon, {
    kind: "url",
    url: "https://a.test/icon.png",
  });

  await assert.rejects(() =>
    controller.add({
      name: "A",
      url: "https://a.test/",
      iconFile: { name: "a.png", size: 3 },
      iconUrl: "https://a.test/icon.png",
    }),
  );
  assert.equal(
    requests.filter((message) => message.request.type === "save").length,
    2,
    "invalid explicit icon choices never reach the host",
  );

  await controller.saveEdit({
    originalUrl: "https://a.test/",
    name: "A2",
    url: "https://a.test/2",
    iconFile: null,
    iconUrl: "",
  });
  assert.equal(requests.at(-1).request.type, "update");
  assert.equal(requests.at(-1).request.original_url, "https://a.test/");

  await controller.remove("https://a.test/");
  assert.equal(requests.at(-1).request.type, "delete");

  commitSucceeds = false;
  await controller.remove("https://a.test/");
  assert.equal(rendered.at(-1).kind, "error");
  assert.match(rendered.at(-1).message, /couldn't be saved/);
});

test("options pages through the whole committed catalog", async () => {
  await loadModules();
  const offsets = [];
  const controller = options.createOptionsController({
    send: async (message) => {
      const request = message.request;
      offsets.push(request.offset);
      const offset = request.offset;
      return {
        ok: true,
        result: {
          kind: "links",
          links: [
            {
              name: `Link ${offset}`,
              url: `https://example.com/${offset}`,
              has_icon: false,
            },
          ],
          total: 2,
          next_offset: offset === 0 ? 1 : null,
        },
      };
    },
    readFileBytes: async () => new Uint8Array(0),
    render: () => {},
  });
  await controller.loadAll();
  assert.deepEqual(offsets, [0, 1]);
  assert.equal(controller.state.links.length, 2);
});

test("options loads more than 5,000 entries with bounded pages", async () => {
  await loadModules();
  const total = 5_001;
  const offsets = [];
  const controller = options.createOptionsController({
    send: async (message) => {
      const request = message.request;
      assert.equal(request.type, "list");
      assert.ok(request.limit <= protocol.MAX_LIST_LIMIT);
      offsets.push(request.offset);
      const links = [];
      const end = Math.min(request.offset + request.limit, total);
      for (let index = request.offset; index < end; index += 1) {
        links.push({
          name: `Link ${index}`,
          url: `https://example.com/${index}`,
          has_icon: false,
        });
      }
      return {
        ok: true,
        result: {
          kind: "links",
          links,
          total,
          next_offset: end < total ? end : null,
        },
      };
    },
    readFileBytes: async () => new Uint8Array(0),
    render: () => {},
  });

  await controller.loadAll();
  assert.equal(controller.state.kind, "loaded");
  assert.equal(controller.state.links.length, total);
  assert.equal(offsets.length, Math.ceil(total / protocol.DEFAULT_LIST_LIMIT));
  assert.equal(offsets.at(-1), 5_000);
  assert.equal(controller.state.links.at(-1).url, "https://example.com/5000");
});

test("options refuses nonprogressing, malformed, and incomplete pages", async () => {
  await loadModules();
  const link = { name: "A", url: "https://a.test/", has_icon: false };
  const cases = [
    {
      name: "nonprogressing continuation",
      pages: [{ kind: "links", links: [link], total: 2, next_offset: 0 }],
      message: /progress/i,
    },
    {
      name: "malformed page shape",
      pages: [{ kind: "links", links: "not-a-list", total: 2, next_offset: 1 }],
      message: /unexpected/i,
    },
    {
      name: "incomplete completion count",
      pages: [{ kind: "links", links: [link], total: 2, next_offset: null }],
      message: /incomplete/i,
    },
    {
      name: "changed total mid-load",
      pages: [
        { kind: "links", links: [link], total: 2, next_offset: 1 },
        {
          kind: "links",
          links: [{ name: "B", url: "https://b.test/", has_icon: false }],
          total: 3,
          next_offset: null,
        },
      ],
      message: /incomplete|changed/i,
    },
  ];

  for (const item of cases) {
    const pages = [...item.pages];
    const controller = options.createOptionsController({
      send: async () => ({ ok: true, result: pages.shift() }),
      readFileBytes: async () => new Uint8Array(0),
      render: () => {},
    });
    await controller.loadAll();
    assert.equal(controller.state.kind, "error", item.name);
    assert.equal(controller.state.links.length, 0, item.name);
    assert.equal(controller.state.retry, true, item.name);
    assert.match(controller.state.message, item.message, item.name);
  }
});

test("options ignores a stale load after a newer refresh", async () => {
  await loadModules();
  let releaseFirst;
  let calls = 0;
  const controller = options.createOptionsController({
    send: () => {
      calls += 1;
      if (calls === 1) {
        return new Promise((resolve) => {
          releaseFirst = () =>
            resolve({
              ok: true,
              result: {
                kind: "links",
                links: [{ name: "Old", url: "https://old.test/", has_icon: false }],
                total: 1,
                next_offset: null,
              },
            });
        });
      }
      return Promise.resolve({
        ok: true,
        result: {
          kind: "links",
          links: [{ name: "New", url: "https://new.test/", has_icon: false }],
          total: 1,
          next_offset: null,
        },
      });
    },
    readFileBytes: async () => new Uint8Array(0),
    render: () => {},
  });

  const first = controller.loadAll();
  const second = controller.loadAll();
  await second;
  assert.deepEqual(
    controller.state.links.map((link) => link.name),
    ["New"],
  );

  releaseFirst();
  await first;
  assert.deepEqual(
    controller.state.links.map((link) => link.name),
    ["New"],
  );
  assert.equal(controller.state.kind, "loaded");
});

test("options does not query tabs or fetch pages on its own", async () => {
  await loadModules();
  const source = readFileSync(join(extensionDir, "options.mjs"), "utf8");
  assert.equal(source.includes("chrome.tabs"), false);
  assert.equal(source.includes("fetch("), false);
  const popupSource = readFileSync(join(extensionDir, "popup.mjs"), "utf8");
  assert.equal(popupSource.includes("chrome.tabs.query"), true);
  assert.equal(popupSource.includes("chrome.tabs.create"), false);
});

test("live favicon capture reads only the browser-local 32px cache without redirects", async () => {
  await loadModules();
  const requests = [];
  const bytes = new Uint8Array([137, 80, 78, 71]);
  const captured = await worker.fetchLiveFaviconBytes({
    fetchImpl: async (url, options) => {
      requests.push({ url, options });
      return {
        ok: true,
        async arrayBuffer() {
          return bytes.buffer;
        },
      };
    },
    getUrl: (path) => `brave-extension://local${path}`,
    pageUrl: "https://example.com/a?q=1",
    signal: new AbortController().signal,
  });
  assert.equal(captured, protocol.encodeBase64(bytes));
  assert.equal(requests.length, 1);
  assert.equal(
    requests[0].url,
    "brave-extension://local/_favicon/?pageUrl=https%3A%2F%2Fexample.com%2Fa%3Fq%3D1&size=32",
  );
  assert.deepEqual(requests[0].options, {
    redirect: "error",
    signal: requests[0].options.signal,
  });
  assert.equal(requests[0].options.signal.aborted, false);

  const oversized = await worker.fetchLiveFaviconBytes({
    fetchImpl: async () => ({
      ok: true,
      async arrayBuffer() {
        return new Uint8Array(protocol.MAX_LIVE_FAVICON_BYTES + 1).buffer;
      },
    }),
    getUrl: (path) => path,
    pageUrl: "https://example.com/oversized",
  });
  assert.equal(oversized, null);

  const failed = await worker.fetchLiveFaviconBytes({
    fetchImpl: async () => {
      throw new Error("browser cache is unavailable");
    },
    getUrl: (path) => path,
    pageUrl: "https://example.com/failed",
  });
  assert.equal(failed, null);
});
