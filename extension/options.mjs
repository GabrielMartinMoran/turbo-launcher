// Options controller: manage the same committed catalog as the launcher.
//
// Every mutation goes through the service worker and the resident writer. Icon
// choices are explicit: selected file bytes are sent as bounded base64, and a
// direct image URL is sent for the existing importer. No tab metadata is read
// and no page is fetched from this surface.

import {
  MAX_ICON_BYTES,
  MAX_LIST_LIMIT,
  MAX_WIRE_OFFSET,
  ProtocolError,
  buildDeleteRequest,
  buildListRequest,
  buildSaveRequest,
  buildUpdateRequest,
  encodeBase64,
  isHttpUrl,
  nextRequestId,
} from "./protocol.mjs";

const UNEXPECTED = "The Turbo Launcher returned an unexpected response";
const INCOMPLETE = "The saved-link load is incomplete. Try again.";
const NONPROGRESSING = "The saved-link list stopped making progress";

function isLinkView(link) {
  return (
    link !== null &&
    typeof link === "object" &&
    typeof link.name === "string" &&
    typeof link.url === "string" &&
    typeof link.has_icon === "boolean"
  );
}

/** Returns a visible problem for one list page, or null when it is valid. */
function validatePage(result, expectedTotal, offset) {
  if (result === null || typeof result !== "object" || result.kind !== "links") {
    return UNEXPECTED;
  }
  if (!Array.isArray(result.links) || result.links.length > MAX_LIST_LIMIT) {
    return UNEXPECTED;
  }
  if (!result.links.every(isLinkView)) {
    return UNEXPECTED;
  }
  if (
    !Number.isSafeInteger(result.total) ||
    result.total < 0 ||
    result.total > MAX_WIRE_OFFSET
  ) {
    return UNEXPECTED;
  }
  const next = result.next_offset;
  if (
    next !== null &&
    next !== undefined &&
    (!Number.isSafeInteger(next) || next < 0 || next > MAX_WIRE_OFFSET)
  ) {
    return UNEXPECTED;
  }
  if (expectedTotal !== null && result.total !== expectedTotal) {
    return INCOMPLETE;
  }
  if (next !== null && next !== undefined) {
    if (next <= offset) {
      return NONPROGRESSING;
    }
    if (next > result.total || next !== offset + result.links.length) {
      return INCOMPLETE;
    }
  }
  return null;
}

export function createOptionsController({ send, readFileBytes, render }) {
  const state = {
    links: [],
    total: 0,
    nextOffset: null,
    kind: "loading",
    retry: false,
  };
  let generation = 0;

  function invalidateLoads() {
    generation += 1;
    return generation;
  }

  function isCurrent(token) {
    return token === generation;
  }

  function show(next) {
    Object.assign(state, { retry: false }, next);
    render(state);
    return state;
  }

  function showLoadError(message, token) {
    if (!isCurrent(token)) {
      return state;
    }
    return show({
      kind: "error",
      message,
      links: [],
      total: 0,
      nextOffset: null,
      retry: true,
    });
  }

  async function request(envelope) {
    const response = await send({ kind: "request", request: envelope.request });
    return response;
  }

  async function fetchPage(offset, token) {
    let response;
    try {
      response = await request(buildListRequest(nextRequestId(), offset));
    } catch {
      return { error: "The Turbo Launcher is unavailable" };
    }
    if (!isCurrent(token)) {
      return { stale: true };
    }
    if (!response?.ok) {
      return {
        error: response?.error?.message || "Saved links couldn't be loaded",
      };
    }
    return { result: response.result };
  }

  async function load(offset = 0) {
    const token = invalidateLoads();
    const page = await fetchPage(offset, token);
    if (page.stale) {
      return state;
    }
    if (page.error) {
      return showLoadError(page.error, token);
    }
    const problem = validatePage(page.result, null, offset);
    if (problem) {
      return showLoadError(problem, token);
    }
    const links =
      offset === 0
        ? page.result.links
        : [...state.links, ...page.result.links];
    return show({
      kind: "loaded",
      links,
      total: page.result.total,
      nextOffset: page.result.next_offset ?? null,
    });
  }

  async function loadAll() {
    const token = invalidateLoads();
    const links = [];
    let offset = 0;
    let total = null;

    while (true) {
      const page = await fetchPage(offset, token);
      if (page.stale) {
        return state;
      }
      if (page.error) {
        return showLoadError(page.error, token);
      }
      const result = page.result;
      const problem = validatePage(result, total, offset);
      if (problem) {
        return showLoadError(problem, token);
      }
      total ??= result.total;
      links.push(...result.links);
      if (links.length > total) {
        return showLoadError(INCOMPLETE, token);
      }

      const nextOffset = result.next_offset ?? null;
      if (nextOffset === null) {
        if (links.length !== total) {
          return showLoadError(INCOMPLETE, token);
        }
        return show({
          kind: "loaded",
          links,
          total,
          nextOffset: null,
        });
      }
      if (result.links.length === 0) {
        return showLoadError(NONPROGRESSING, token);
      }
      offset = nextOffset;
      if (!isCurrent(token)) {
        return state;
      }
    }
  }

  async function buildIcon(iconFile, iconUrl) {
    const file = iconFile || null;
    const url = (iconUrl || "").trim();
    if (file && url) {
      throw new ProtocolError("Choose either an image file or an image URL");
    }
    if (file) {
      if (file.size > MAX_ICON_BYTES) {
        throw new ProtocolError("The image file is too large (2 MiB maximum)");
      }
      const bytes = await readFileBytes(file);
      if (!bytes || bytes.length === 0) {
        throw new ProtocolError("Choose a non-empty image file");
      }
      if (bytes.length > MAX_ICON_BYTES) {
        throw new ProtocolError("The image file is too large (2 MiB maximum)");
      }
      return { kind: "bytes", data: encodeBase64(bytes) };
    }
    if (url) {
      if (!isHttpUrl(url)) {
        throw new ProtocolError("Enter a valid HTTP or HTTPS image URL");
      }
      return { kind: "url", url };
    }
    return undefined;
  }

  async function add({ name, url, iconFile, iconUrl }) {
    invalidateLoads();
    const icon = await buildIcon(iconFile, iconUrl);
    const envelope = buildSaveRequest(nextRequestId(), {
      name,
      url,
      ...(icon ? { icon } : {}),
    });
    const response = await request(envelope);
    if (!response?.ok) {
      show({
        kind: "error",
        message: response?.error?.message || "The link couldn't be saved",
      });
      return response;
    }
    if (response.result?.kind !== "saved") {
      show({ kind: "error", message: UNEXPECTED });
      return response;
    }
    show({
      kind: "saved",
      links: state.links,
      message: response.result.created ? "Saved" : "Already saved",
    });
    return response;
  }

  async function saveEdit({
    originalUrl,
    name,
    url,
    iconFile,
    iconUrl,
  }) {
    invalidateLoads();
    const icon = await buildIcon(iconFile, iconUrl);
    const envelope = buildUpdateRequest(nextRequestId(), {
      originalUrl,
      name,
      url,
      ...(icon ? { icon } : {}),
    });
    const response = await request(envelope);
    if (!response?.ok) {
      show({
        kind: "error",
        message: response?.error?.message || "The link couldn't be updated",
      });
      return response;
    }
    if (response.result?.kind !== "updated") {
      show({ kind: "error", message: UNEXPECTED });
      return response;
    }
    show({ kind: "updated", links: state.links, message: "Updated" });
    return response;
  }

  async function remove(url) {
    invalidateLoads();
    const response = await request(buildDeleteRequest(nextRequestId(), url));
    if (!response?.ok) {
      show({
        kind: "error",
        message: response?.error?.message || "The link couldn't be removed",
      });
      return response;
    }
    show({ kind: "deleted", links: state.links, message: "Removed" });
    return response;
  }

  return { state, load, loadAll, add, saveEdit, remove };
}

/**
 * Explicit consent for optional live-tab access. No tab is read here; the
 * service worker starts only after the user grants `tabs` and receives sync.
 */
export function createTabsPreferenceController({ permissions, send, render }) {
  const state = {
    kind: "loading",
    enabled: false,
    message: "",
  };

  async function init() {
    let enabled = false;
    try {
      enabled = await permissions.contains({ permissions: ["tabs"] });
    } catch {
      enabled = false;
    }
    state.kind = "ready";
    state.enabled = enabled;
    state.message = "";
    render(state);
    if (enabled) {
      try {
        await send({ kind: "tabs-sync" });
      } catch {
        state.message = "Tab access will sync when the launcher reconnects.";
        render(state);
      }
    }
    return state;
  }

  async function enable() {
    let granted = false;
    try {
      granted = await permissions.request({ permissions: ["tabs"] });
    } catch {
      granted = false;
    }
    if (!granted) {
      state.kind = "error";
      state.enabled = false;
      state.message = "Tab access was not granted.";
      render(state);
      return false;
    }
    state.kind = "ready";
    state.enabled = true;
    state.message = "";
    render(state);
    try {
      await send({ kind: "tabs-sync" });
    } catch {
      state.message = "Tab access will start when the launcher reconnects.";
      render(state);
    }
    return true;
  }

  async function disable() {
    state.kind = "ready";
    state.enabled = false;
    state.message = "";
    render(state);
    try {
      await send({ kind: "tabs-stop" });
    } catch {
      // Permission removal below still triggers the worker's revoke path.
    }
    try {
      await permissions.remove({ permissions: ["tabs"] });
    } catch {
      // The resident was already asked to clear; Brave still shows it as off.
    }
    return true;
  }

  return { state, init, enable, disable };
}

// ---------------------------------------------------------------------------
// Browser runtime adapter (not exercised by the Node contract tests).

if (typeof document !== "undefined" && globalThis.chrome?.runtime?.sendMessage) {
  const status = document.getElementById("status");
  const list = document.getElementById("links");
  const form = document.getElementById("link-form");
  const title = document.getElementById("form-title");
  const nameInput = document.getElementById("name");
  const urlInput = document.getElementById("url");
  const fileInput = document.getElementById("icon-file");
  const iconUrlInput = document.getElementById("icon-url");
  const submitButton = document.getElementById("submit");
  const cancelButton = document.getElementById("cancel");

  let editing = null;

  function renderOptions(state) {
    if (state.kind === "error") {
      status.textContent = state.message;
      status.dataset.kind = "error";
    } else if (state.kind === "loaded") {
      status.textContent =
        state.total === 0
          ? "No saved links yet."
          : `${state.total} saved ${state.total === 1 ? "link" : "links"}.`;
      status.dataset.kind = "loaded";
    } else if (state.message) {
      status.textContent = state.message;
      status.dataset.kind = state.kind;
    }

    list.replaceChildren();
    if (state.kind === "error" && state.retry) {
      const item = document.createElement("li");
      const retry = document.createElement("button");
      retry.type = "button";
      retry.textContent = "Retry";
      retry.addEventListener("click", () => controller.loadAll());
      item.append(retry);
      list.append(item);
    }
    for (const link of state.links) {
      const item = document.createElement("li");
      const name = document.createElement("strong");
      name.textContent = link.name;
      const domain = document.createElement("span");
      domain.className = "domain";
      domain.textContent = link.url;
      const edit = document.createElement("button");
      edit.type = "button";
      edit.textContent = "Edit";
      edit.addEventListener("click", () => {
        editing = link;
        title.textContent = "Edit saved link";
        nameInput.value = link.name;
        urlInput.value = link.url;
        fileInput.value = "";
        iconUrlInput.value = "";
        form.hidden = false;
        nameInput.focus();
      });
      const remove = document.createElement("button");
      remove.type = "button";
      remove.className = "danger";
      remove.textContent = "Remove";
      remove.addEventListener("click", async () => {
        if (!window.confirm(`Remove “${link.name}” from Turbo Launcher?`)) {
          return;
        }
        const response = await controller.remove(link.url);
        if (response?.ok) {
          await controller.loadAll();
        }
      });
      item.append(name, domain, edit, remove);
      list.append(item);
    }
  }

  const controller = createOptionsController({
    send: (message) => chrome.runtime.sendMessage(message),
    readFileBytes: async (file) => {
      const bytes = new Uint8Array(await file.arrayBuffer());
      return bytes;
    },
    render: renderOptions,
  });

  function closeForm() {
    editing = null;
    form.reset();
    form.hidden = true;
    title.textContent = "Add a saved link";
    submitButton.textContent = "Add link";
  }

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const fields = {
      name: nameInput.value,
      url: urlInput.value,
      iconFile: fileInput.files?.[0] || null,
      iconUrl: iconUrlInput.value,
    };
    try {
      const response = editing
        ? await controller.saveEdit({
            ...fields,
            originalUrl: editing.url,
          })
        : await controller.add(fields);
      if (response?.ok) {
        closeForm();
        await controller.loadAll();
      }
    } catch (error) {
      status.textContent = error.message;
      status.dataset.kind = "error";
    }
  });

  cancelButton.addEventListener("click", closeForm);
  document.getElementById("add").addEventListener("click", () => {
    closeForm();
    form.hidden = false;
    nameInput.focus();
  });

  const tabsToggle = document.getElementById("tabs-toggle");
  const tabsStatus = document.getElementById("tabs-status");
  let tabsState = null;

  function renderTabsPreference(state) {
    tabsState = state;
    tabsToggle.disabled = state.kind === "loading";
    tabsToggle.setAttribute("aria-pressed", String(state.enabled));
    tabsToggle.textContent = state.enabled
      ? "Turn off tab access"
      : "Turn on tab access";
    if (state.kind === "loading") {
      tabsStatus.textContent = "Checking tab access…";
      return;
    }
    if (state.kind === "error") {
      tabsStatus.textContent = state.message;
      return;
    }
    tabsStatus.textContent = state.enabled
      ? "Tab access is on. Open tabs appear in the launcher while Brave is running."
      : "Tab access is off. The launcher shows saved links only.";
  }

  const tabsPreference = createTabsPreferenceController({
    permissions: chrome.permissions,
    send: (message) => chrome.runtime.sendMessage(message),
    render: renderTabsPreference,
  });
  tabsToggle.addEventListener("click", () => {
    if (tabsState?.enabled) {
      tabsPreference.disable();
    } else {
      tabsPreference.enable();
    }
  });
  tabsPreference.init();

  controller.loadAll();
}
