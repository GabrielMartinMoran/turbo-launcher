// Register the built Brave native messaging host for one unpacked extension.
//
// Usage: node scripts/setup-brave.mjs EXTENSION_ID
//
// The command derives the checkout from this file, validates the checked-in
// manifest template and the release host, then publishes one complete
// user-scoped registration without replacing an existing destination.

import { randomBytes } from "node:crypto";
import {
  accessSync,
  constants,
  linkSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { isDeepStrictEqual } from "node:util";

const EXIT_OK = 0;
const EXIT_FAILURE = 1;
const EXIT_USAGE = 2;

const NATIVE_HOST_NAME = "io.github.gabrielmoran.turbo_launcher";
const MANIFEST_FILENAME = `${NATIVE_HOST_NAME}.json`;
const HOST_PATH_PARTS = ["target", "release", "turbo-launcher-native-host"];
const TEMPLATE_PATH_PARTS = ["extension", "native-host-manifest.json.in"];
const REGISTRATION_DIRECTORIES = Object.freeze([
  "BraveSoftware",
  "Brave-Browser",
  "NativeMessagingHosts",
]);
const EXTENSION_ID_PATTERN = /^[a-p]+$/;
const EXTENSION_ID_LENGTH = 32;
const TEMPLATE_HOST_PLACEHOLDER = "__HOST_PATH__";
const TEMPLATE_ORIGIN_PLACEHOLDER = "chrome-extension://__EXTENSION_ID__/";

const MESSAGES = Object.freeze({
  usage:
    "Usage: node scripts/setup-brave.mjs EXTENSION_ID\n" +
    "EXTENSION_ID must be exactly 32 lowercase letters from a to p.",
  host:
    'The native host is missing or not executable. Run "cargo build --locked --release", then retry.',
  template:
    "The native host manifest template is missing or invalid. Reinstall the launcher checkout.",
  registration:
    "An existing Brave native host registration is invalid or different; it was not changed. Remove it manually, then retry.",
  config: "Cannot determine the user configuration directory.",
  write: "Could not write the Brave native host registration.",
  created:
    "Brave native host registered. Restart Brave, then retry the Turbo Launcher extension.",
  existing:
    "Brave native host is already registered. Restart Brave if the extension still cannot connect.",
  generic: "Brave native host setup failed.",
});

class SetupError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "SetupError";
    this.code = code;
  }
}

/** True only for one exact 32-character lowercase a-p identifier. */
function isExtensionId(value) {
  return (
    typeof value === "string" &&
    value.length === EXTENSION_ID_LENGTH &&
    EXTENSION_ID_PATTERN.test(value)
  );
}

/** Accept exactly one argument containing 32 lowercase a-p characters. */
export function parseExtensionId(args) {
  if (!Array.isArray(args) || args.length !== 1 || !isExtensionId(args[0])) {
    throw new SetupError("usage", MESSAGES.usage);
  }
  return args[0];
}

/** Validate the checked-in template before any registration directory exists. */
export function validateTemplate(value) {
  const valid =
    value !== null &&
    typeof value === "object" &&
    !Array.isArray(value) &&
    value.name === NATIVE_HOST_NAME &&
    typeof value.description === "string" &&
    value.type === "stdio" &&
    value.path === TEMPLATE_HOST_PLACEHOLDER &&
    Array.isArray(value.allowed_origins) &&
    value.allowed_origins.length === 1 &&
    value.allowed_origins[0] === TEMPLATE_ORIGIN_PLACEHOLDER;

  if (!valid) {
    throw new SetupError("template", MESSAGES.template);
  }
  return value;
}

/** Set only the rendered path and the single allowed extension origin. */
export function renderManifest(template, hostPath, extensionId) {
  const validated = validateTemplate(template);
  if (!isAbsolute(hostPath)) {
    throw new SetupError("host", MESSAGES.host);
  }
  if (!isExtensionId(extensionId)) {
    throw new SetupError("usage", MESSAGES.usage);
  }

  return {
    ...validated,
    path: hostPath,
    allowed_origins: [`chrome-extension://${extensionId}/`],
  };
}

export function serializeManifest(manifest) {
  return `${JSON.stringify(manifest, null, 2)}\n`;
}

export function manifestsMatch(left, right) {
  return isDeepStrictEqual(left, right);
}

/** Prefer an absolute XDG_CONFIG_HOME; otherwise use ~/.config. */
export function resolveConfigRoot(environment, homeDirectory) {
  const xdgConfigHome = environment?.XDG_CONFIG_HOME;
  if (
    typeof xdgConfigHome === "string" &&
    xdgConfigHome.length > 0 &&
    isAbsolute(xdgConfigHome)
  ) {
    return resolve(xdgConfigHome);
  }

  if (
    typeof homeDirectory !== "string" ||
    homeDirectory.length === 0 ||
    !isAbsolute(homeDirectory)
  ) {
    throw new SetupError("config", MESSAGES.config);
  }
  return resolve(homeDirectory, ".config");
}

/**
 * Classify one destination without changing it.
 * Returns "absent" or "equivalent"; throws for a conflict.
 */
export function inspectRegistration(destination, intendedManifest) {
  let stats;
  try {
    stats = lstatSync(destination);
  } catch (error) {
    if (error.code === "ENOENT") {
      return "absent";
    }
    throw new SetupError("registration", MESSAGES.registration);
  }

  if (!stats.isFile()) {
    throw new SetupError("registration", MESSAGES.registration);
  }

  let parsed;
  try {
    parsed = JSON.parse(readFileSync(destination, "utf8"));
  } catch {
    throw new SetupError("registration", MESSAGES.registration);
  }

  if (!manifestsMatch(parsed, intendedManifest)) {
    throw new SetupError("registration", MESSAGES.registration);
  }
  return "equivalent";
}

/**
 * Publish a complete manifest without replacing an existing destination.
 * The temporary file lives beside the destination, so linkSync publishes on
 * the same filesystem in one step. A competing creation is classified as an
 * existing equivalent registration or refused as a conflict.
 */
export function publishRegistration(
  directory,
  serializedManifest,
  intendedManifest,
) {
  const destination = join(directory, MANIFEST_FILENAME);
  const temporaryPath = join(
    directory,
    `.${MANIFEST_FILENAME}.${process.pid}.${randomBytes(8).toString("hex")}.tmp`,
  );

  try {
    try {
      mkdirSync(directory, { recursive: true });
    } catch {
      throw new SetupError("write", MESSAGES.write);
    }

    try {
      writeFileSync(temporaryPath, serializedManifest, {
        encoding: "utf8",
        flag: "wx",
        mode: 0o600,
      });
    } catch {
      throw new SetupError("write", MESSAGES.write);
    }

    for (let attempt = 0; attempt < 2; attempt += 1) {
      try {
        linkSync(temporaryPath, destination);
        return "created";
      } catch (error) {
        if (error.code !== "EEXIST") {
          throw new SetupError("write", MESSAGES.write);
        }
        if (
          inspectRegistration(destination, intendedManifest) === "equivalent"
        ) {
          return "existing";
        }
      }
    }

    throw new SetupError("write", MESSAGES.write);
  } finally {
    try {
      unlinkSync(temporaryPath);
    } catch {
      // The temporary file is absent or already gone.
    }
  }
}

function resolveCheckoutRoot() {
  return resolve(dirname(fileURLToPath(import.meta.url)), "..");
}

function assertUsableHost(hostPath) {
  try {
    if (!lstatSync(hostPath).isFile()) {
      throw new Error("The host is not a regular file");
    }
    accessSync(hostPath, constants.X_OK);
  } catch {
    throw new SetupError("host", MESSAGES.host);
  }
}

function readTemplate(templatePath) {
  try {
    return validateTemplate(
      JSON.parse(readFileSync(templatePath, "utf8")),
    );
  } catch (error) {
    if (error instanceof SetupError) {
      throw error;
    }
    throw new SetupError("template", MESSAGES.template);
  }
}

function runSetup(args) {
  const extensionId = parseExtensionId(args);
  const checkoutRoot = resolveCheckoutRoot();
  const hostPath = join(checkoutRoot, ...HOST_PATH_PARTS);
  assertUsableHost(hostPath);

  const template = readTemplate(join(checkoutRoot, ...TEMPLATE_PATH_PARTS));
  const manifest = renderManifest(template, hostPath, extensionId);
  const serializedManifest = serializeManifest(manifest);

  const configRoot = resolveConfigRoot(process.env, homedir());
  const registrationDirectory = join(configRoot, ...REGISTRATION_DIRECTORIES);
  const destination = join(registrationDirectory, MANIFEST_FILENAME);

  if (inspectRegistration(destination, manifest) === "equivalent") {
    process.stdout.write(`${MESSAGES.existing}\n`);
    return EXIT_OK;
  }

  const outcome = publishRegistration(
    registrationDirectory,
    serializedManifest,
    manifest,
  );
  process.stdout.write(
    `${outcome === "created" ? MESSAGES.created : MESSAGES.existing}\n`,
  );
  return EXIT_OK;
}

function main(args) {
  try {
    return runSetup(args);
  } catch (error) {
    const known = error instanceof SetupError;
    process.stderr.write(`${known ? error.message : MESSAGES.generic}\n`);
    return known && error.code === "usage" ? EXIT_USAGE : EXIT_FAILURE;
  }
}

const invokedPath = process.argv[1] ? resolve(process.argv[1]) : null;
if (invokedPath === fileURLToPath(import.meta.url)) {
  process.exitCode = main(process.argv.slice(2));
}
