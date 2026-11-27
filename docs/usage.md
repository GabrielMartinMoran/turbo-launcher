Owner: Gabriel Martín Moran. Updated: November 27, 2026.

# Use the launcher

This page describes the keyboard actions, slash commands, saved links,
settings, and local data of the launcher. The palette is one list; each result
section appears only when it has a match.

## Open, search, and close

Start the launcher with your GNOME shortcut or with `turbo-launcher --show`.
Type to search. Results are grouped into open windows, Brave tabs when live tab
access is on, and entries you can open, such as applications and saved links.
The first actionable row is selected when the palette opens.

Press `Esc` to close the palette. Clicking away or moving focus to another
window also dismisses it. The launcher does not restore focus to the palette
after you leave it.

## Keyboard actions

The palette uses the same keys in every result view. The actions that differ
by view are noted in the table.

| Key | Action |
| --- | --- |
| `↑` and `↓` | Move the selection by one actionable row. |
| `Enter` | Activate the selected window, application, tab, or saved link. |
| `Ctrl+Enter` | Open another tab for a live tab or saved link. |
| `Esc` | Close the current view, or the palette from the result list. |
| `Space` | Pin or unpin an application in `/manage`. |
| `Delete` | Remove a saved link, or restore an application's default icon. |

Saved-link deletion needs a second `Delete` press. The first press asks you to
confirm; moving the selection cancels it. For an application with a custom
icon, `Delete` restores the default icon without confirmation.

`Enter` on a saved link first looks for an open tab with the same origin and
the same or a descendant path. With one match, the launcher focuses that tab
without changing its address. With several matches, it shows a chooser. With
no match, it opens the saved address. If Brave is connected but tab access is
off, the launcher warns instead of opening the link.

`Ctrl+Enter` on a saved link opens a new Brave tab when the browser is
connected. If Brave is connected but has no normal window, the launcher creates
a normal window with the address. When Brave is disconnected, it opens the
address through the default browser; a separate tab is not guaranteed.
`Ctrl+Enter` is not offered for applications because the launcher does not
assume a per-application new-window action.

## Slash commands

Type a command at the start of the search field. The text after the command
filters the command view or the results.

| Command | View |
| --- | --- |
| `/add` | Add a saved link. |
| `/manage` | Edit, pin, or remove saved links and application overrides. |
| `/settings` | Choose the launch order or reset launch counts. |
| `/tabs` | Search open Brave tabs. Requires tab access. |
| `/windows` | Search open windows. |

The commands are case-insensitive and require the leading slash. Unknown
commands are treated as ordinary search text.

## Saved links and icons

A saved link has a name, a web address, optional search aliases, and an
optional icon. Add one with `/add`, with the Brave extension popup, or from the
extension's saved-link page. Use `/manage` to edit, delete, or set aliases.

Saved links and applications can use a local PNG, JPEG, or WebP image up to
2 MiB and 1024 by 1024 pixels. A saved link can also use a direct public image
URL for a static PNG, JPEG, WebP, ICO, or a restricted static SVG. The launcher
copies the accepted image into its data directory and re-encodes it as PNG, so
the link does not depend on the source file or URL after import.

After a successful save without a chosen icon, the launcher can look up a
favicon declared by the page and use it when the page and image meet the
network rules. Redirects are not followed, and only public destinations are
accepted. If discovery fails, the saved link still saves; a manual icon can be
assigned later. A user-chosen icon takes precedence and is preserved.

## Settings and ordering

Open `/settings` to choose how entries that can be opened are ordered:

- **Most opened** ranks entries by the local launch totals.
- **Current order** keeps the existing match order.

The open-window and browser sections keep their priority in either mode.
Exact and strong text matches still rank above weaker matches. The preference
and launch totals persist across restarts. **Reset launch counts** clears all
local totals after a second `Enter`; saved links, aliases, and the chosen order
stay.

## Local data and privacy

The launcher stores its catalog under the GLib user data directory, normally:

```text
~/.local/share/turbo-launcher/catalog.json
~/.local/share/turbo-launcher/icons/
```

If `XDG_DATA_HOME` is absolute, the launcher uses it instead of
`~/.local/share`. The catalog holds saved links, icons, aliases, pins, launch
totals, and the launch-order choice. A newly copied icon or catalog write fails
without removing the previous valid copy.

The browser bridge uses a private, per-user Unix socket under
`XDG_RUNTIME_DIR`, with a per-user fallback. Live tab titles and addresses are
kept in memory only and are never written to the catalog. Window and
application inventories are also transient. The launcher does not keep
browsing history.

## Limitations

The launcher currently targets X11 on GNOME. Wayland sessions, other
distributions, packaged releases, Brave Snap, and custom Brave user-data
directories are not supported. Chrome and Chromium are not tested targets.
Live tab search needs the
optional tab permission granted through the Brave extension. Some applications
do not expose a reliable association between their windows and their desktop
entry; those windows can still appear by title, but they do not always increase
an application's window count.

For the Brave extension setup, see [Set up the Brave extension](brave.md). For
build and check commands, see [Build and test](building.md).
