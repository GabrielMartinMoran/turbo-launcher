Owner: Gabriel Martín Moran. Updated: November 27, 2026.

# Build and test Turbo Launcher

This page explains how to build, run, and check the launcher from this source
snapshot. The build does not need a display; starting the launcher does.

## Install the prerequisites

The tested target is Ubuntu 24.04 LTS with GNOME 46 in an X11 session. Install
the compiler, pkg-config, and the GTK 4 development metadata:

```sh
sudo apt install build-essential pkg-config libgtk-4-dev
```

You also need a Rust toolchain with Cargo. The JavaScript checks and the Brave
setup script need Node.js with the built-in `node --test` runner.

Confirm that pkg-config can find GTK 4 before you build:

```sh
pkg-config --modversion gtk4
```

## Build the release

Build the locked release from the repository root:

```sh
cargo build --locked --release
```

The build produces two executables:

- `target/release/turbo-launcher`
- `target/release/turbo-launcher-native-host`

## Run and stop the launcher

Start the palette, or forward the command to an existing resident:

```sh
./target/release/turbo-launcher --show
```

Preload the resident without showing the palette, or stop it:

```sh
./target/release/turbo-launcher --background
./target/release/turbo-launcher --quit
```

The launcher needs an X11 display. To use a keyboard shortcut, add a custom
GNOME shortcut that runs the absolute path to the release binary with `--show`.
Do not run the launcher as root.

## Run the automated checks

Run these commands from the repository root after the release build. The
release-host contract uses the compiled host and must run after the build:

```sh
node --test scripts/setup-brave.test.mjs extension/tests/*.test.mjs
cargo test --locked
cargo fmt --check --all
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked --release
cargo test --locked --example gtk_x11_popup_probe
cargo test --locked --example x11_popup_probe
test -x target/release/turbo-launcher
test -x target/release/turbo-launcher-native-host
TURBO_LAUNCHER_NATIVE_HOST=target/release/turbo-launcher-native-host \
  cargo test --locked release_host_frames_commit_and_fail_through_the_shared_writer_seam \
  -- --ignored --nocapture
```

The tests use local fixtures and do not need a browser or a live desktop.
Manual checks of window placement, keyboard focus, and Brave integration still
require the target session.

## Build the X11 probes

The repository includes two diagnostic examples for X11 placement and GTK
input. They are not part of the launcher runtime. Build them in release mode,
then run them only from an X11 session:

```sh
cargo build --locked --release --examples
./target/release/examples/x11_popup_probe
./target/release/examples/gtk_x11_popup_probe
```

The native X11 probe closes after a bounded interval if you do not act.

## Troubleshoot the build

If `pkg-config` cannot find `gtk4` or `graphene-gobject-1.0`, install
`libgtk-4-dev` and retry. If the launcher reports that it cannot open a
display, start it from an X11 session rather than a Wayland session.

If you change the source while a resident is running, stop it with `--quit`,
rebuild, and start the new release. The resident keeps using the executable
that was started.

## Contribute

Keep changes and tests focused on one behavior. Run the full automated check
list before you hand off a change, and keep `Cargo.lock` in sync with
`Cargo.toml`. Do not commit local catalogs, browser profiles, build output, or
tool state. This snapshot is released under the [MIT License](../LICENSE).

For user-facing behavior, see [Use the launcher](usage.md) and
[Set up the Brave extension](brave.md).
