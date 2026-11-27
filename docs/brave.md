Owner: Gabriel Martín Moran. Updated: November 27, 2026.

# Set up the Brave extension

The bundled extension adds current-page saving and optional live tab search to
the launcher. It targets Brave from the `.deb` package with the standard
user-data layout. It is not a store release; load it unpacked from this
repository.

## Build the native host first

The extension talks to the launcher through a native messaging host. Build the
release before you register it:

```sh
cargo build --locked --release
```

The host executable is `target/release/turbo-launcher-native-host`. The setup
script checks that it exists and is executable.

## Load the extension

Load the unpacked extension once for each Brave profile that should use it:

1. Open `brave://extensions` in Brave.
2. Turn on **Developer mode**.
3. Choose **Load unpacked** and select the repository's `extension/` folder.
4. Copy the extension ID that Brave displays. Keep it local; do not post it in
   an issue.

The ID is 32 lowercase letters from `a` to `p`.

## Register the native host

From the repository root, run the setup command with the extension ID:

```sh
node scripts/setup-brave.mjs EXTENSION_ID
```

The script validates the checked-in manifest template, the release host path,
and the exact extension ID. It creates one user-scoped registration and leaves
an equivalent registration unchanged. If a different or invalid registration
already exists, it leaves that file intact and reports an error. Remove the old
file manually before you retry.

With the default configuration root, the registered file is:

```text
~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/io.github.gabrielmoran.turbo_launcher.json
```

If `XDG_CONFIG_HOME` is an absolute path, the script uses it instead of
`~/.config`. The script does not support a custom Brave user-data directory.

Restart Brave after registration, then open the extension popup. The popup can
show or save the current page, and its **Manage saved links** button opens the
extension's link page.

## Permissions and data

The extension requests these permissions:

- `nativeMessaging` connects the extension to the local host.
- `activeTab` lets the popup read the current tab after you click the
  extension action. It does not grant broad browsing history.
- `favicon` lets Brave supply a cached icon for a page you explicitly save.
- `tabs` is optional. It is requested only when you turn on **Live tabs** in
  the extension options, and it can be revoked there.

The extension is excluded from incognito windows. Saved links and imported
icons go to the launcher catalog. Live tab titles and addresses stay in memory
and are never stored. Turning tab access off clears the live list and does not
remove saved links.

The native host relays bounded requests from the extension to the resident's
private Unix socket. It does not run commands, accept arbitrary file paths, or
write the catalog itself.

## Troubleshooting

If the popup reports **The Turbo Launcher connection closed**:

1. Confirm the release host exists and is executable. Rebuild with
   `cargo build --locked --release` if it is missing.
2. Re-run `node scripts/setup-brave.mjs EXTENSION_ID` with the exact ID shown in
   `brave://extensions`.
3. Restart Brave. A running browser does not pick up a new host registration.
4. Confirm the registration file points to this checkout and the ID matches.
   The setup script leaves a conflicting file unchanged; resolve it manually.

If the launcher shows no live tabs, check that **Live tabs** is on in the
extension options and that the extension still has tab access. If the host is
disconnected, saved-link actions fall back to ordinary opening, but live rows
disappear.

Some pages, such as `brave://` pages, extension pages, and browser error pages,
do not allow current-page access. The popup reports that it cannot read the
page; there is no workaround in the extension.

## Remove the test setup

Remove only the unpacked extension from `brave://extensions` and the host
manifest created for it. The launcher catalog and its saved links stay until
you remove them from `/manage`.
