// Shared versioned protocol for the Turbo Launcher Brave companion.
//
// The Rust resident and native host are authoritative. These helpers perform
// the same local bounds so a malformed or oversized request never leaves the
// extension, and keep the popup and options on one typed vocabulary.

export const PROTOCOL_VERSION = 3;
export const NATIVE_HOST_NAME = "io.github.gabrielmoran.turbo_launcher";
export const MAX_LINK_NAME_CHARS = 200;
export const MAX_URL_BYTES = 4096;
export const MAX_ICON_BYTES = 2 * 1024 * 1024;
export const MAX_ICON_BASE64_BYTES = Math.ceil(MAX_ICON_BYTES / 3) * 4;
export const DEFAULT_LIST_LIMIT = 50;
export const MAX_LIST_LIMIT = 100;
/** Largest offset representable by the versioned wire contract. */
export const MAX_WIRE_OFFSET = 0xffff_ffff;
/** Most live tabs one bounded snapshot message may carry. */
export const MAX_TABS_PER_MESSAGE = 250;
/** Most optional live favicons one bounded batch message may carry. */
export const MAX_LIVE_FAVICONS_PER_MESSAGE = 16;
/** Largest encoded live favicon raster accepted before base64. */
export const MAX_LIVE_FAVICON_BYTES = 4 * 1024;
/** Upper bound for one base64-encoded live favicon. */
export const MAX_LIVE_FAVICON_BASE64_BYTES =
  Math.ceil(MAX_LIVE_FAVICON_BYTES / 3) * 4;
/** Browser-local favicon cache size requested for live tab rows. */
export const LIVE_FAVICON_SIZE = 32;
/** Short deadline for one optional browser-cache capture. */
export const LIVE_FAVICON_CAPTURE_TIMEOUT_MS = 1000;
/** Character limit for one live tab title. */
export const MAX_TAB_TITLE_CHARS = 1024;
/** Live-tab actions the resident may request. */
export const TAB_ACTION_KINDS = ["switch", "new_tab"];
/** Results the extension may report after revalidating one target. */
export const TAB_ACTION_OUTCOMES = ["switched", "opened", "stale", "failed"];
/** Results the extension may report after one explicit saved-URL opening. */
export const SAVED_URL_OUTCOMES = ["opened", "failed"];

export class ProtocolError extends Error {
  constructor(message) {
    super(message);
    this.name = "ProtocolError";
  }
}

let nextId = 1;

/** Reserves a positive request id for a new browser message. */
export function nextRequestId() {
  const id = nextId;
  nextId += 1;
  return id;
}

function requireId(id) {
  if (!Number.isSafeInteger(id) || id <= 0) {
    throw new ProtocolError("A request id must be a positive integer");
  }
}

function requireObject(value, label) {
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new ProtocolError(`${label} must be an object`);
  }
  return value;
}

function requireOnlyKeys(value, allowed, label) {
  for (const key of Object.keys(value)) {
    if (!allowed.includes(key)) {
      throw new ProtocolError(`Unexpected ${label} field: ${key}`);
    }
  }
}

function requireName(name) {
  if (typeof name !== "string") {
    throw new ProtocolError("A saved link needs a name");
  }
  if ([...name].length > MAX_LINK_NAME_CHARS) {
    throw new ProtocolError("The saved link name is too long");
  }
}

function requireUrl(url) {
  if (typeof url !== "string" || url.length === 0 || url.length > MAX_URL_BYTES) {
    throw new ProtocolError("Enter a valid HTTP or HTTPS address");
  }
  if (!isHttpUrl(url)) {
    throw new ProtocolError("Enter a valid HTTP or HTTPS address");
  }
}

function requireIcon(icon) {
  if (icon === undefined || icon === null) {
    return undefined;
  }
  requireObject(icon, "icon");
  if (icon.kind === "bytes") {
    requireOnlyKeys(icon, ["kind", "data"], "icon");
    if (typeof icon.data !== "string" || icon.data.length === 0) {
      throw new ProtocolError("Choose an image file first");
    }
    if (icon.data.length > MAX_ICON_BASE64_BYTES) {
      throw new ProtocolError("The image file is too large (2 MiB maximum)");
    }
    return { kind: "bytes", data: icon.data };
  }
  if (icon.kind === "url") {
    requireOnlyKeys(icon, ["kind", "url"], "icon");
    requireUrl(icon.url);
    return { kind: "url", url: icon.url };
  }
  throw new ProtocolError("Choose an image file or a direct image URL");
}

export function isHttpUrl(url) {
  try {
    const parsed = new URL(url);
    return (
      (parsed.protocol === "http:" || parsed.protocol === "https:") &&
      parsed.hostname.length > 0
    );
  } catch {
    return false;
  }
}

export function buildStatusRequest(id, url) {
  requireId(id);
  requireUrl(url);
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: { type: "status", url },
  };
}

export function buildListRequest(id, offset = 0, limit = DEFAULT_LIST_LIMIT) {
  requireId(id);
  if (
    !Number.isSafeInteger(offset) ||
    offset < 0 ||
    offset > MAX_WIRE_OFFSET
  ) {
    throw new ProtocolError("The list offset is outside the protocol range");
  }
  if (!Number.isInteger(limit) || limit < 1 || limit > MAX_LIST_LIMIT) {
    throw new ProtocolError("The list page size is invalid");
  }
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: { type: "list", offset, limit },
  };
}

export function buildSaveRequest(id, fields) {
  requireId(id);
  requireObject(fields, "save fields");
  requireOnlyKeys(fields, ["name", "url", "icon"], "save");
  requireName(fields.name);
  requireUrl(fields.url);
  const request = { type: "save", name: fields.name, url: fields.url };
  const icon = requireIcon(fields.icon);
  if (icon) {
    request.icon = icon;
  }
  return { protocol: PROTOCOL_VERSION, id, request };
}

export function buildUpdateRequest(id, fields) {
  requireId(id);
  requireObject(fields, "update fields");
  requireOnlyKeys(
    fields,
    ["originalUrl", "name", "url", "icon"],
    "update",
  );
  requireUrl(fields.originalUrl);
  requireName(fields.name);
  requireUrl(fields.url);
  const request = {
    type: "update",
    original_url: fields.originalUrl,
    name: fields.name,
    url: fields.url,
  };
  const icon = requireIcon(fields.icon);
  if (icon) {
    request.icon = icon;
  }
  return { protocol: PROTOCOL_VERSION, id, request };
}

export function buildDeleteRequest(id, url) {
  requireId(id);
  requireUrl(url);
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: { type: "delete", url },
  };
}

function requirePositiveInteger(value, label) {
  if (!Number.isSafeInteger(value) || value <= 0) {
    throw new ProtocolError(`${label} must be a positive integer`);
  }
}

function requireNonNegativeInteger(value, label) {
  if (!Number.isSafeInteger(value) || value < 0) {
    throw new ProtocolError(`${label} must be a non-negative integer`);
  }
}

function requireTabView(tab) {
  requireObject(tab, "tab");
  requireOnlyKeys(tab, ["tab_id", "window_id", "title", "url"], "tab");
  requirePositiveInteger(tab.tab_id, "The tab id");
  requirePositiveInteger(tab.window_id, "The window id");
  if (typeof tab.title !== "string") {
    throw new ProtocolError("A live tab needs a title");
  }
  if ([...tab.title].length > MAX_TAB_TITLE_CHARS) {
    throw new ProtocolError("The live tab title is too long");
  }
  requireUrl(tab.url);
  return {
    tab_id: tab.tab_id,
    window_id: tab.window_id,
    title: tab.title,
    url: tab.url,
  };
}

/** One bounded page of a live normal-profile tab snapshot. */
export function buildTabsSnapshotRequest(id, fields) {
  requireId(id);
  requireObject(fields, "tab snapshot");
  requireOnlyKeys(
    fields,
    ["generation", "sequence", "total", "final", "tabs"],
    "tab snapshot",
  );
  requirePositiveInteger(fields.generation, "The live-tab generation");
  requireNonNegativeInteger(fields.sequence, "The live-tab sequence");
  requireNonNegativeInteger(fields.total, "The live-tab total");
  if (fields.sequence > fields.total) {
    throw new ProtocolError("The live-tab sequence is out of range");
  }
  if (typeof fields.final !== "boolean") {
    throw new ProtocolError("The live-tab snapshot needs a final marker");
  }
  if (!Array.isArray(fields.tabs) || fields.tabs.length > MAX_TABS_PER_MESSAGE) {
    throw new ProtocolError("The live-tab snapshot is too large");
  }
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: {
      type: "tabs_snapshot",
      generation: fields.generation,
      sequence: fields.sequence,
      total: fields.total,
      final: fields.final,
      tabs: fields.tabs.map(requireTabView),
    },
  };
}

/** One optional favicon batch for the exact current live snapshot revision. */
export function buildTabsFaviconsRequest(id, fields) {
  requireId(id);
  requireObject(fields, "tab favicons");
  requireOnlyKeys(fields, ["generation", "revision", "favicons"], "tab favicons");
  requirePositiveInteger(fields.generation, "The live-tab generation");
  requirePositiveInteger(fields.revision, "The live-tab revision");
  if (
    !Array.isArray(fields.favicons) ||
    fields.favicons.length > MAX_LIVE_FAVICONS_PER_MESSAGE
  ) {
    throw new ProtocolError("The live-favicon batch is too large");
  }
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: {
      type: "tabs_favicons",
      generation: fields.generation,
      revision: fields.revision,
      favicons: fields.favicons.map(requireFaviconView),
    },
  };
}

function requireFaviconView(favicon) {
  requireObject(favicon, "live favicon");
  requireOnlyKeys(favicon, ["tab_id", "window_id", "url", "data"], "live favicon");
  requirePositiveInteger(favicon.tab_id, "The favicon tab id");
  requirePositiveInteger(favicon.window_id, "The favicon window id");
  requireUrl(favicon.url);
  if (typeof favicon.data !== "string" || favicon.data.length === 0) {
    throw new ProtocolError("The live favicon data is missing");
  }
  if (favicon.data.length > MAX_LIVE_FAVICON_BASE64_BYTES) {
    throw new ProtocolError("The live favicon data is too large");
  }
  decodeBase64(favicon.data, MAX_LIVE_FAVICON_BYTES);
  return {
    tab_id: favicon.tab_id,
    window_id: favicon.window_id,
    url: favicon.url,
    data: favicon.data,
  };
}

/** Clears resident live-tab metadata for one generation. */
export function buildTabsClearRequest(id, fields) {  requireId(id);
  requireObject(fields, "tab clear");
  requireOnlyKeys(fields, ["generation", "revoked"], "tab clear");
  requirePositiveInteger(fields.generation, "The live-tab generation");
  if (typeof fields.revoked !== "boolean") {
    throw new ProtocolError("The tab clear needs a revocation marker");
  }
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: {
      type: "tabs_clear",
      generation: fields.generation,
      revoked: fields.revoked,
    },
  };
}

/** Polls the resident for one pending live-tab action. */
export function buildTabsPollRequest(id, generation) {
  requireId(id);
  requirePositiveInteger(generation, "The live-tab generation");
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: { type: "tabs_poll", generation },
  };
}

/** Reports the revalidated outcome of one live-tab action. */
export function buildTabActionReportRequest(id, fields) {
  requireId(id);
  requireObject(fields, "tab action report");
  requireOnlyKeys(fields, ["generation", "actionId", "outcome"], "tab action report");
  requirePositiveInteger(fields.generation, "The live-tab generation");
  requirePositiveInteger(fields.actionId, "The live-tab action id");
  if (!TAB_ACTION_OUTCOMES.includes(fields.outcome)) {
    throw new ProtocolError("The live-tab action outcome is invalid");
  }
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: {
      type: "tab_action_report",
      generation: fields.generation,
      action_id: fields.actionId,
      outcome: fields.outcome,
    },
  };
}

/** Polls the resident for one command-only saved-URL opening. */
export function buildSavedUrlPollRequest(id) {
  requireId(id);
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: { type: "saved_url_poll" },
  };
}

/** Reports the bounded outcome of one command-only saved-URL opening. */
export function buildSavedUrlReportRequest(id, fields) {
  requireId(id);
  requireObject(fields, "saved-link report");
  requireOnlyKeys(fields, ["actionId", "outcome"], "saved-link report");
  requirePositiveInteger(fields.actionId, "The saved-link action id");
  if (!SAVED_URL_OUTCOMES.includes(fields.outcome)) {
    throw new ProtocolError("The saved-link opening outcome is invalid");
  }
  return {
    protocol: PROTOCOL_VERSION,
    id,
    request: {
      type: "saved_url_report",
      action_id: fields.actionId,
      outcome: fields.outcome,
    },
  };
}

const BASE64_ALPHABET =
  "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

function asBytes(value) {
  if (value instanceof Uint8Array) {
    return value;
  }
  if (value instanceof ArrayBuffer) {
    return new Uint8Array(value);
  }
  throw new ProtocolError("Expected image bytes");
}

/** Encodes bytes as standard padded base64. */
export function encodeBase64(value) {
  const bytes = asBytes(value);
  let output = "";
  for (let index = 0; index < bytes.length; index += 3) {
    const first = bytes[index];
    const second = index + 1 < bytes.length ? bytes[index + 1] : 0;
    const third = index + 2 < bytes.length ? bytes[index + 2] : 0;
    output += BASE64_ALPHABET[first >> 2];
    output += BASE64_ALPHABET[((first & 0x03) << 4) | (second >> 4)];
    output +=
      index + 1 < bytes.length
        ? BASE64_ALPHABET[((second & 0x0f) << 2) | (third >> 6)]
        : "=";
    output +=
      index + 2 < bytes.length ? BASE64_ALPHABET[third & 0x3f] : "=";
  }
  return output;
}

function base64Value(code) {
  const index = BASE64_ALPHABET.indexOf(code);
  return index >= 0 ? index : -1;
}

/** Strict bounded base64 decode into a Uint8Array. */
export function decodeBase64(input, maxBytes) {
  if (typeof input !== "string") {
    throw new ProtocolError("The image data is not valid base64");
  }
  const maxEncoded = Math.ceil(maxBytes / 3) * 4;
  if (input.length > maxEncoded) {
    throw new ProtocolError("The image data is too large");
  }
  if (input.length === 0) {
    return new Uint8Array(0);
  }
  if (input.length % 4 !== 0) {
    throw new ProtocolError("The image data is not valid base64");
  }

  let padding = 0;
  if (input.endsWith("==")) {
    padding = 2;
  } else if (input.endsWith("=")) {
    padding = 1;
  }
  const decodedLength = (input.length / 4) * 3 - padding;
  if (decodedLength > maxBytes) {
    throw new ProtocolError("The image data is too large");
  }

  const output = new Uint8Array(decodedLength);
  let written = 0;
  for (let index = 0; index < input.length; index += 4) {
    const last = index + 4 === input.length;
    const a = base64Value(input[index]);
    const b = base64Value(input[index + 1]);
    const c = input[index + 2];
    const d = input[index + 3];
    if (a < 0 || b < 0) {
      throw new ProtocolError("The image data is not valid base64");
    }
    const cValue = c === "=" ? 0 : base64Value(c);
    const dValue = d === "=" ? 0 : base64Value(d);
    if (
      (c === "=" && (!last || padding < 2 || d !== "=")) ||
      (d === "=" && (!last || padding < 1)) ||
      (c !== "=" && cValue < 0) ||
      (d !== "=" && dValue < 0) ||
      (last && padding > 0 && d !== "=")
    ) {
      throw new ProtocolError("The image data is not valid base64");
    }
    output[written++] = (a << 2) | (b >> 4);
    if (c !== "=" && written < decodedLength) {
      output[written++] = ((b & 0x0f) << 4) | (cValue >> 2);
    }
    if (d !== "=" && written < decodedLength) {
      output[written++] = ((cValue & 0x03) << 6) | dValue;
    }
  }
  if (written !== decodedLength) {
    throw new ProtocolError("The image data is not valid base64");
  }
  return output;
}

/** Validates one native response and correlates it with the request id. */
export function parseResponse(message, expectedId) {
  if (message === null || typeof message !== "object") {
    throw new ProtocolError("The launcher response is malformed");
  }
  if (message.protocol !== PROTOCOL_VERSION) {
    throw new ProtocolError("The launcher response uses an unsupported protocol");
  }
  if (message.id !== expectedId) {
    throw new ProtocolError("The launcher response does not match this request");
  }
  if (typeof message.ok !== "boolean") {
    throw new ProtocolError("The launcher response is incomplete");
  }
  if (message.ok) {
    if (message.result === null || typeof message.result !== "object") {
      throw new ProtocolError("The launcher response is incomplete");
    }
    return { ok: true, result: message.result };
  }
  if (
    message.error === null ||
    typeof message.error !== "object" ||
    typeof message.error.code !== "string" ||
    typeof message.error.message !== "string"
  ) {
    throw new ProtocolError("The launcher failure is incomplete");
  }
  return {
    ok: false,
    error: { code: message.error.code, message: message.error.message },
  };
}
