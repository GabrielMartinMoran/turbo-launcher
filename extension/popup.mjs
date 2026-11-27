// Popup controller: saved status and one explicit current-page save.
//
// The popup only asks for the active tab after the user opens it, so
// `activeTab` is enough and no broad tab permission is requested. Rendering is
// injected so the flow is testable without a DOM.

import { buildStatusRequest, isHttpUrl, nextRequestId } from "./protocol.mjs";

const UNAVAILABLE = "The active page is unavailable";
const UNEXPECTED = "The Turbo Launcher returned an unexpected response";

function defaultName(tab) {
  return tab.title?.trim() || tab.url;
}

export function createPopupController({ getActiveTab, send, render }) {
  const state = {
    current: { kind: "loading" },
    tab: null,
  };

  function show(next) {
    state.current = next;
    render(next);
    return next;
  }

  function showError(message) {
    render({ kind: "error", message });
    return { ok: false };
  }

  async function init() {
    let tab;
    try {
      tab = await getActiveTab();
    } catch {
      show({ kind: "error", message: UNAVAILABLE });
      return;
    }
    if (!tab || !isHttpUrl(tab.url)) {
      show({ kind: "unsupported" });
      return;
    }
    state.tab = tab;

    let response;
    try {
      response = await send({
        kind: "request",
        request: buildStatusRequest(nextRequestId(), tab.url),
      });
    } catch {
      show({ kind: "error", message: UNAVAILABLE });
      return;
    }
    if (!response?.ok) {
      show({
        kind: "error",
        message: response?.error?.message || UNAVAILABLE,
      });
      return;
    }
    if (response.result?.kind !== "status") {
      show({ kind: "error", message: UNEXPECTED });
      return;
    }
    if (response.result.saved && response.result.link) {
      show({ kind: "saved", link: response.result.link });
    } else {
      show({
        kind: "unsaved",
        name: defaultName(tab),
        url: tab.url,
      });
    }
  }

  async function save() {
    const tab = state.tab;
    if (!tab) {
      return showError(UNAVAILABLE);
    }
    const current = state.current;
    const name =
      current.kind === "unsaved"
        ? current.name
        : current.link?.name || defaultName(tab);

    let response;
    try {
      response = await send({
        kind: "save-page",
        tab: { url: tab.url, title: tab.title },
        name,
      });
    } catch {
      return showError(UNAVAILABLE);
    }
    if (!response?.ok) {
      return showError(response?.error?.message || UNEXPECTED);
    }
    if (response.result?.kind !== "saved") {
      return showError(UNEXPECTED);
    }
    if (response.result.created) {
      return show({ kind: "saved", link: response.result.link });
    }
    return show({ kind: "already-saved", link: response.result.link });
  }

  return { state, init, save };
}

// ---------------------------------------------------------------------------
// Browser runtime adapter (not exercised by the Node contract tests).

if (typeof document !== "undefined" && globalThis.chrome?.tabs?.query) {
  const status = document.getElementById("status");
  const saved = document.getElementById("saved");
  const savedName = document.getElementById("saved-name");
  const form = document.getElementById("save-form");
  const nameInput = document.getElementById("name");
  const saveButton = document.getElementById("save");
  const optionsButton = document.getElementById("options");

  function renderPopup(state) {
    saved.hidden = state.kind !== "saved" && state.kind !== "already-saved";
    form.hidden = state.kind !== "unsaved";
    saveButton.hidden = state.kind !== "unsaved";
    status.dataset.kind = state.kind;

    switch (state.kind) {
      case "loading":
        status.textContent = "Checking this page…";
        break;
      case "unsupported":
        status.textContent = "This page can't be saved.";
        break;
      case "unsaved":
        status.textContent = "Not saved yet.";
        nameInput.value = state.name;
        break;
      case "saved":
        status.textContent = "Saved in Turbo Launcher.";
        savedName.textContent = state.link.name;
        break;
      case "already-saved":
        status.textContent = "Already saved. Nothing was duplicated.";
        savedName.textContent = state.link.name;
        break;
      case "error":
        status.textContent = state.message;
        break;
    }
  }

  const controller = createPopupController({
    getActiveTab: async () => {
      const [tab] = await chrome.tabs.query({
        active: true,
        lastFocusedWindow: true,
      });
      return tab;
    },
    send: (message) => chrome.runtime.sendMessage(message),
    render: renderPopup,
  });

  form.addEventListener("submit", (event) => {
    event.preventDefault();
    if (controller.state.current.kind === "unsaved") {
      controller.state.current = {
        ...controller.state.current,
        name: nameInput.value,
      };
    }
    controller.save();
  });

  optionsButton.addEventListener("click", () => {
    chrome.runtime.openOptionsPage();
  });

  controller.init();
}
