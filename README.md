# Turbo Launcher

Turbo Launcher is a keyboard-first launcher for Ubuntu GNOME on X11. It puts
open windows, installed applications, saved links, and optional Brave tabs in
one search palette so you can find and open them without leaving the keyboard.

## What you can do

The launcher is built around one search field and a keyboard-driven result
list. The main actions are:

- Switch to an open window from any workspace, including minimized windows.
- Launch installed applications.
- Save links, pin applications, set search aliases, and rank entries by how
  often you open them.
- Save the current page and manage saved links from the bundled Brave
  extension.
- Opt in to live Brave tab search, tab switching, and cached tab icons.

## Target platform

The current source snapshot targets Ubuntu 24.04 LTS with GNOME 46 in an X11
session and the Brave `.deb` package with its standard profile. Wayland
sessions, packaged releases, Brave Snap, and custom Brave user-data
directories are not supported. Chrome and Chromium are not tested targets. The
launcher does not register a global shortcut; you create one in GNOME.

## Build and start

Install the build prerequisites:

```sh
sudo apt install build-essential pkg-config libgtk-4-dev
```

Build the locked release:

```sh
cargo build --locked --release
```

Start the palette:

```sh
./target/release/turbo-launcher --show
```

To open the palette with a shortcut, add a custom GNOME shortcut whose command
is the absolute path to the release binary followed by `--show`. A common
choice is `Ctrl+Shift+Enter`, provided GNOME or another application has not
claimed it. Use `--background` to preload the resident and `--quit` to stop it.

## Documentation

The README covers the quick start. The maintained pages explain the full
workflow:

- [Build and test](docs/building.md) covers prerequisites, automated checks,
  and the contribution workflow.
- [Use the launcher](docs/usage.md) covers keyboard actions, slash commands,
  saved links, settings, and local data.
- [Set up the Brave extension](docs/brave.md) covers native host registration,
  permissions, and troubleshooting.

## License

Turbo Launcher is released under the MIT License. See [LICENSE](LICENSE).
