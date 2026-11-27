// Tests for the one-command Brave native host registration.
//
// Unit cases pin the pure argument, template, rendering, and config rules.
// CLI cases use disposable checkouts and configuration roots only: no real
// Brave profile is read, no host is executed, and no live registration is
// created. The fixture executable is an empty regular file with the execute
// bit set solely to satisfy the pre-registration check.

import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

import {
  inspectRegistration,
  manifestsMatch,
  parseExtensionId,
  publishRegistration,
  renderManifest,
  resolveConfigRoot,
  serializeManifest,
  validateTemplate,
} from "./setup-brave.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(HERE, "..");
const SCRIPT_SOURCE = join(HERE, "setup-brave.mjs");
const TEMPLATE_SOURCE = join(REPO_ROOT, "extension", "native-host-manifest.json.in");

const VALID_ID = "abcdefghijklmnopabcdefghijklmnop";
const OTHER_ID = "pppppppppppppppppppppppppppppppp";
const MANIFEST_FILENAME = "io.github.gabrielmoran.turbo_launcher.json";
const HOST_PARTS = ["target", "release", "turbo-launcher-native-host"];
const CONFIG_PARTS = ["BraveSoftware", "Brave-Browser", "NativeMessagingHosts"];

const MESSAGES = {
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
};

function readTemplate() {
  return JSON.parse(readFileSync(TEMPLATE_SOURCE, "utf8"));
}

function intendedManifest(hostPath, extensionId) {
  const template = readTemplate();
  return {
    ...template,
    path: hostPath,
    allowed_origins: [`chrome-extension://${extensionId}/`],
  };
}

function createFixture({ host = true, hostMode = 0o755 } = {}) {
  const base = mkdtempSync(join(tmpdir(), "turbo launcher brave setup "));
  const checkout = join(base, "checkout");
  const cwd = join(base, "cwd");
  const home = join(base, "home");
  const xdg = join(base, "xdg config");

  mkdirSync(join(checkout, "scripts"), { recursive: true });
  copyFileSync(SCRIPT_SOURCE, join(checkout, "scripts", "setup-brave.mjs"));
  mkdirSync(join(checkout, "extension"), { recursive: true });
  copyFileSync(
    TEMPLATE_SOURCE,
    join(checkout, "extension", "native-host-manifest.json.in"),
  );
  mkdirSync(cwd, { recursive: true });
  mkdirSync(home, { recursive: true });

  const hostPath = join(checkout, ...HOST_PARTS);
  if (host) {
    mkdirSync(dirname(hostPath), { recursive: true });
    writeFileSync(hostPath, "", { mode: hostMode });
    chmodSync(hostPath, hostMode);
  }

  return {
    base,
    checkout,
    cwd,
    home,
    xdg,
    hostPath,
    script: join(checkout, "scripts", "setup-brave.mjs"),
  };
}

function removeFixture(fixture) {
  rmSync(fixture.base, { recursive: true, force: true });
}

function runCli(fixture, args, { config = "xdg", env = {} } = {}) {
  const childEnv = { ...process.env, HOME: fixture.home, ...env };
  delete childEnv.XDG_CONFIG_HOME;
  if (config === "xdg") {
    childEnv.XDG_CONFIG_HOME = fixture.xdg;
  }

  return spawnSync(process.execPath, [fixture.script, ...args], {
    cwd: fixture.cwd,
    env: childEnv,
    encoding: "utf8",
  });
}

function runCliAsync(fixture, args, { config = "xdg", env = {} } = {}) {
  const childEnv = { ...process.env, HOME: fixture.home, ...env };
  delete childEnv.XDG_CONFIG_HOME;
  if (config === "xdg") {
    childEnv.XDG_CONFIG_HOME = fixture.xdg;
  }

  return new Promise((resolveRun) => {
    const child = spawn(process.execPath, [fixture.script, ...args], {
      cwd: fixture.cwd,
      env: childEnv,
    });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    child.on("close", (status) => resolveRun({ status, stdout, stderr }));
  });
}

function registrationDirectory(fixture, config) {
  const root =
    config === "xdg" ? fixture.xdg : join(fixture.home, ".config");
  return join(root, ...CONFIG_PARTS);
}

function registrationPath(fixture, config) {
  return join(registrationDirectory(fixture, config), MANIFEST_FILENAME);
}

function prepareRegistration(fixture, config, contents, mode = 0o600) {
  const directory = registrationDirectory(fixture, config);
  mkdirSync(directory, { recursive: true });
  const destination = join(directory, MANIFEST_FILENAME);
  writeFileSync(destination, contents);
  chmodSync(destination, mode);
  return { directory, destination };
}

test("extension ID parsing accepts exactly one 32-character a-p id", () => {
  assert.equal(parseExtensionId([VALID_ID]), VALID_ID);
  assert.equal(parseExtensionId(["a".repeat(32)]), "a".repeat(32));
  assert.equal(parseExtensionId(["p".repeat(32)]), "p".repeat(32));
});

test("extension ID parsing rejects missing, extra, and malformed arguments", () => {
  const invalidArguments = [
    [],
    [VALID_ID, VALID_ID],
    [VALID_ID.slice(0, -1)],
    [`${VALID_ID}p`],
    [VALID_ID.toUpperCase()],
    ["q".repeat(32)],
    ["0".repeat(32)],
    [""],
    [" "],
    [42],
    [null],
    [undefined],
    [`${VALID_ID}\n`],
  ];

  for (const args of invalidArguments) {
    assert.throws(
      () => parseExtensionId(args),
      (error) => {
        assert.equal(error.code, "usage");
        assert.equal(error.message, MESSAGES.usage);
        return true;
      },
      JSON.stringify(args),
    );
  }
});

test("checked-in template keeps the host name and stdio contract", () => {
  const template = validateTemplate(readTemplate());
  assert.equal(template.name, "io.github.gabrielmoran.turbo_launcher");
  assert.equal(template.type, "stdio");
  assert.equal(template.path, "__HOST_PATH__");
  assert.deepEqual(template.allowed_origins, [
    "chrome-extension://__EXTENSION_ID__/",
  ]);
  assert.equal(typeof template.description, "string");
});

test("template validation rejects malformed or expanded contracts", () => {
  const template = readTemplate();
  const invalidTemplates = [
    null,
    [],
    { ...template, name: "" },
    { ...template, name: "another.host" },
    { ...template, type: "pipe" },
    { ...template, path: "/tmp/already-rendered" },
    { ...template, description: 1 },
    { ...template, allowed_origins: [] },
    {
      ...template,
      allowed_origins: [
        ...template.allowed_origins,
        "chrome-extension://another/",
      ],
    },
    { ...template, allowed_origins: ["chrome-extension://__EXTENSION_ID__"] },
  ];

  for (const value of invalidTemplates) {
    assert.throws(
      () => validateTemplate(value),
      (error) => {
        assert.equal(error.code, "template");
        assert.equal(error.message, MESSAGES.template);
        return true;
      },
    );
  }
});

test("manifest rendering keeps template fields and one exact origin", () => {
  const template = validateTemplate(readTemplate());
  const hostPath = '/tmp/space dir/host "quoted" \\ path';
  const rendered = renderManifest(template, hostPath, VALID_ID);

  assert.equal(rendered.name, template.name);
  assert.equal(rendered.description, template.description);
  assert.equal(rendered.type, "stdio");
  assert.equal(rendered.path, hostPath);
  assert.deepEqual(rendered.allowed_origins, [
    `chrome-extension://${VALID_ID}/`,
  ]);
  assert.equal(rendered.allowed_origins.length, 1);

  const parsed = JSON.parse(serializeManifest(rendered));
  assert.deepEqual(parsed, rendered);
  assert.equal(parsed.path, hostPath);
});

test("serialized manifest is stable pretty JSON with a trailing newline", () => {
  const manifest = intendedManifest("/tmp/example host", VALID_ID);
  const serialized = serializeManifest(manifest);

  assert.equal(serialized, `${JSON.stringify(manifest, null, 2)}\n`);
  assert.equal(serialized.endsWith("\n"), true);
  assert.equal(serialized.includes("\r"), false);
});

test("manifest rendering does not mutate the template and keeps extra fields", () => {
  const template = { ...readTemplate(), extra: { keep: true } };
  const snapshot = structuredClone(template);
  const rendered = renderManifest(template, "/tmp/example host", VALID_ID);

  assert.deepEqual(template, snapshot);
  assert.deepEqual(rendered.extra, { keep: true });
  assert.notEqual(rendered, template);
});

test("manifest rendering rejects relative hosts and malformed ids", () => {
  const template = validateTemplate(readTemplate());

  assert.throws(
    () => renderManifest(template, "target/release/host", VALID_ID),
    (error) => {
      assert.equal(error.code, "host");
      assert.equal(error.message, MESSAGES.host);
      return true;
    },
  );
  assert.throws(
    () => renderManifest(template, "/tmp/example host", VALID_ID.toUpperCase()),
    (error) => {
      assert.equal(error.code, "usage");
      assert.equal(error.message, MESSAGES.usage);
      return true;
    },
  );
});

test("config root ignores non-string XDG values and normalizes absolute paths", () => {
  assert.equal(
    resolveConfigRoot({ XDG_CONFIG_HOME: 42 }, "/home/user"),
    "/home/user/.config",
  );
  assert.equal(
    resolveConfigRoot(
      { XDG_CONFIG_HOME: "/tmp/one/../two" },
      "/home/user",
    ),
    "/tmp/two",
  );
});

test("manifest equivalence compares parsed contents, not serialization", () => {
  const manifest = intendedManifest("/tmp/example host", VALID_ID);
  const reordered = {
    allowed_origins: manifest.allowed_origins,
    type: manifest.type,
    path: manifest.path,
    description: manifest.description,
    name: manifest.name,
  };

  assert.equal(manifestsMatch(manifest, reordered), true);
  assert.equal(
    manifestsMatch(manifest, { ...reordered, path: "/tmp/other host" }),
    false,
  );
  assert.equal(
    manifestsMatch(manifest, {
      ...reordered,
      allowed_origins: [...reordered.allowed_origins, "chrome-extension://x/"],
    }),
    false,
  );
  assert.equal(manifestsMatch(manifest, { ...reordered, extra: true }), false);
});

test("config root uses absolute XDG and otherwise the home directory", () => {
  assert.equal(
    resolveConfigRoot({ XDG_CONFIG_HOME: "/tmp/xdg config" }, "/home/user"),
    "/tmp/xdg config",
  );
  assert.equal(
    resolveConfigRoot({ XDG_CONFIG_HOME: "relative/config" }, "/home/user"),
    "/home/user/.config",
  );
  assert.equal(
    resolveConfigRoot({ XDG_CONFIG_HOME: "" }, "/home/user"),
    "/home/user/.config",
  );
  assert.equal(resolveConfigRoot({}, "/home/user"), "/home/user/.config");
  assert.throws(
    () => resolveConfigRoot({}, "relative-home"),
    (error) => {
      assert.equal(error.code, "config");
      assert.equal(error.message, MESSAGES.config);
      return true;
    },
  );
});

test("exclusive publication treats an equivalent destination as existing", (t) => {
  const directory = mkdtempSync(join(tmpdir(), "brave publish "));
  t.after(() => rmSync(directory, { recursive: true, force: true }));

  const manifest = intendedManifest("/tmp/example host", VALID_ID);
  const destination = join(directory, MANIFEST_FILENAME);
  writeFileSync(destination, JSON.stringify(manifest), "utf8");
  const before = readFileSync(destination);

  assert.equal(
    publishRegistration(directory, serializeManifest(manifest), manifest),
    "existing",
  );
  assert.deepEqual(readFileSync(destination), before);
  assert.deepEqual(readdirSync(directory), [MANIFEST_FILENAME]);
  assert.equal(inspectRegistration(destination, manifest), "equivalent");
});

test("exclusive publication refuses a different destination untouched", (t) => {
  const directory = mkdtempSync(join(tmpdir(), "brave publish "));
  t.after(() => rmSync(directory, { recursive: true, force: true }));

  const manifest = intendedManifest("/tmp/example host", VALID_ID);
  const different = intendedManifest("/tmp/example host", OTHER_ID);
  const destination = join(directory, MANIFEST_FILENAME);
  writeFileSync(destination, JSON.stringify(different), "utf8");
  const before = readFileSync(destination);

  assert.throws(
    () => publishRegistration(directory, serializeManifest(manifest), manifest),
    (error) => {
      assert.equal(error.code, "registration");
      assert.equal(error.message, MESSAGES.registration);
      return true;
    },
  );
  assert.deepEqual(readFileSync(destination), before);
  assert.deepEqual(readdirSync(directory), [MANIFEST_FILENAME]);
});

test("CLI registers one complete manifest from an outside cwd", (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));

  const result = runCli(fixture, [VALID_ID], { config: "xdg" });
  assert.equal(result.status, 0);
  assert.equal(result.stdout, `${MESSAGES.created}\n`);
  assert.equal(result.stderr, "");
  assert.equal(result.stdout.includes(VALID_ID), false);

  const destination = registrationPath(fixture, "xdg");
  const manifest = JSON.parse(readFileSync(destination, "utf8"));
  assert.deepEqual(manifest, intendedManifest(fixture.hostPath, VALID_ID));
  assert.equal(manifest.path, fixture.hostPath);
  assert.ok(manifest.path.includes(" "), "fixture path contains a space");
  assert.equal(manifest.path.startsWith("/"), true);
  assert.deepEqual(manifest.allowed_origins, [
    `chrome-extension://${VALID_ID}/`,
  ]);
  assert.equal(manifest.name, "io.github.gabrielmoran.turbo_launcher");
  assert.equal(manifest.type, "stdio");
  assert.equal(statSync(destination).mode & 0o077, 0, "registration is private");
  assert.deepEqual(readdirSync(dirname(destination)), [MANIFEST_FILENAME]);
  assert.equal(existsSync(join(fixture.home, ".config", "BraveSoftware")), false);
});

test("CLI uses ~/.config when XDG_CONFIG_HOME is absent", (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));

  const result = runCli(fixture, [VALID_ID], { config: "default" });
  assert.equal(result.status, 0);
  assert.equal(result.stdout, `${MESSAGES.created}\n`);

  const destination = registrationPath(fixture, "default");
  assert.equal(existsSync(destination), true);
  assert.equal(existsSync(join(fixture.home, ".config", ...CONFIG_PARTS, MANIFEST_FILENAME)), true);
  assert.equal(existsSync(fixture.xdg), false);
});

test("repeat setup is a successful no-op that preserves the manifest", (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));

  const first = runCli(fixture, [VALID_ID]);
  assert.equal(first.status, 0);
  const destination = registrationPath(fixture, "xdg");
  const before = readFileSync(destination);
  const beforeStat = statSync(destination, { bigint: true });

  const second = runCli(fixture, [VALID_ID]);
  assert.equal(second.status, 0);
  assert.equal(second.stdout, `${MESSAGES.existing}\n`);
  assert.equal(second.stderr, "");
  assert.deepEqual(readFileSync(destination), before);
  assert.equal(statSync(destination, { bigint: true }).mtimeNs, beforeStat.mtimeNs);
  assert.deepEqual(readdirSync(dirname(destination)), [MANIFEST_FILENAME]);
});

test("equivalent manifest with different formatting is a successful no-op", (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));

  const manifest = intendedManifest(fixture.hostPath, VALID_ID);
  const compact = JSON.stringify({
    allowed_origins: manifest.allowed_origins,
    type: manifest.type,
    path: manifest.path,
    description: manifest.description,
    name: manifest.name,
  });
  const { destination } = prepareRegistration(fixture, "xdg", compact);
  const before = readFileSync(destination);

  const result = runCli(fixture, [VALID_ID]);
  assert.equal(result.status, 0);
  assert.equal(result.stdout, `${MESSAGES.existing}\n`);
  assert.deepEqual(readFileSync(destination), before);
});

test("differing registration is refused without changes", (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));

  const different = intendedManifest(fixture.hostPath, OTHER_ID);
  const { directory, destination } = prepareRegistration(
    fixture,
    "xdg",
    `${JSON.stringify(different, null, 2)}\n`,
  );
  const before = readFileSync(destination);

  const result = runCli(fixture, [VALID_ID]);
  assert.equal(result.status, 1);
  assert.equal(result.stdout, "");
  assert.equal(result.stderr, `${MESSAGES.registration}\n`);
  assert.equal(result.stderr.includes(VALID_ID), false);
  assert.deepEqual(readFileSync(destination), before);
  assert.deepEqual(readdirSync(directory), [MANIFEST_FILENAME]);
});

test("malformed registration is refused without changes", (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));

  const { directory, destination } = prepareRegistration(
    fixture,
    "xdg",
    "{ not valid json",
  );
  const before = readFileSync(destination);

  const result = runCli(fixture, [VALID_ID]);
  assert.equal(result.status, 1);
  assert.equal(result.stderr, `${MESSAGES.registration}\n`);
  assert.deepEqual(readFileSync(destination), before);
  assert.deepEqual(readdirSync(directory), [MANIFEST_FILENAME]);
});

test(
  "unreadable registration is refused without changes",
  { skip: typeof process.getuid === "function" && process.getuid() === 0 },
  (t) => {
    const fixture = createFixture();
    t.after(() => removeFixture(fixture));

    const manifest = intendedManifest(fixture.hostPath, VALID_ID);
    const { directory, destination } = prepareRegistration(
      fixture,
      "xdg",
      `${JSON.stringify(manifest, null, 2)}\n`,
    );
    const before = readFileSync(destination);
    chmodSync(destination, 0o000);

    const result = runCli(fixture, [VALID_ID]);
    assert.equal(result.status, 1);
    assert.equal(result.stderr, `${MESSAGES.registration}\n`);

    chmodSync(destination, 0o600);
    assert.deepEqual(readFileSync(destination), before);
    assert.deepEqual(readdirSync(directory), [MANIFEST_FILENAME]);
  },
);

test("nonregular registration is refused without changes", (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));

  const directory = registrationDirectory(fixture, "xdg");
  mkdirSync(directory, { recursive: true });
  const destination = join(directory, MANIFEST_FILENAME);
  mkdirSync(destination);

  const result = runCli(fixture, [VALID_ID]);
  assert.equal(result.status, 1);
  assert.equal(result.stderr, `${MESSAGES.registration}\n`);
  assert.equal(statSync(destination).isDirectory(), true);
  assert.deepEqual(readdirSync(directory), [MANIFEST_FILENAME]);
});

test("missing host fails before creating registration directories", (t) => {
  const fixture = createFixture({ host: false });
  t.after(() => removeFixture(fixture));

  const result = runCli(fixture, [VALID_ID]);
  assert.equal(result.status, 1);
  assert.equal(result.stdout, "");
  assert.equal(result.stderr, `${MESSAGES.host}\n`);
  assert.equal(existsSync(fixture.xdg), false);
});

test("nonexecutable host fails before creating registration directories", (t) => {
  const fixture = createFixture({ hostMode: 0o644 });
  t.after(() => removeFixture(fixture));

  const result = runCli(fixture, [VALID_ID]);
  assert.equal(result.status, 1);
  assert.equal(result.stderr, `${MESSAGES.host}\n`);
  assert.equal(existsSync(fixture.xdg), false);
});

test("invalid template fails before creating registration directories", (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));
  writeFileSync(
    join(fixture.checkout, "extension", "native-host-manifest.json.in"),
    "{ broken",
  );

  const result = runCli(fixture, [VALID_ID]);
  assert.equal(result.status, 1);
  assert.equal(result.stderr, `${MESSAGES.template}\n`);
  assert.equal(existsSync(fixture.xdg), false);
});

test("invalid arguments exit with usage and create nothing", (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));

  const invalidArguments = [
    [],
    [VALID_ID, VALID_ID],
    [VALID_ID.slice(0, -1)],
    [VALID_ID.toUpperCase()],
    ["q".repeat(32)],
  ];

  for (const args of invalidArguments) {
    const result = runCli(fixture, args);
    assert.equal(result.status, 2, JSON.stringify(args));
    assert.equal(result.stdout, "");
    assert.equal(result.stderr, `${MESSAGES.usage}\n`);
    assert.equal(result.stderr.includes(VALID_ID), false);
    assert.equal(existsSync(fixture.xdg), false);
  }
});

test("concurrent identical registrations leave one complete manifest", async (t) => {
  const fixture = createFixture();
  t.after(() => removeFixture(fixture));

  const [first, second] = await Promise.all([
    runCliAsync(fixture, [VALID_ID]),
    runCliAsync(fixture, [VALID_ID]),
  ]);

  assert.equal(first.status, 0);
  assert.equal(second.status, 0);
  assert.equal(first.stderr, "");
  assert.equal(second.stderr, "");
  assert.ok(
    [MESSAGES.created, MESSAGES.existing].includes(first.stdout.trim()),
  );
  assert.ok(
    [MESSAGES.created, MESSAGES.existing].includes(second.stdout.trim()),
  );

  const destination = registrationPath(fixture, "xdg");
  const manifest = JSON.parse(readFileSync(destination, "utf8"));
  assert.deepEqual(manifest, intendedManifest(fixture.hostPath, VALID_ID));
  assert.deepEqual(readdirSync(dirname(destination)), [MANIFEST_FILENAME]);
});
