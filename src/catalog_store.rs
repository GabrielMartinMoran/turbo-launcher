//! One resident writer for the versioned catalog and its copied PNG assets.
//!
//! Every mutation is serialized through a single worker thread. Assets are
//! published under content-keyed names first and the catalog is replaced by an
//! atomic rename last, so a failed import or write never removes the previous
//! valid catalog or icon. Unreadable data is reported, never replaced.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;

use crate::catalog::{valid_icon_name, Catalog, CatalogError};
use crate::catalog_forms::CatalogCommand;
use crate::icons;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Catalog metadata file name under the launcher data directory.
pub const CATALOG_FILE: &str = "catalog.json";
/// Copied icon directory name under the launcher data directory.
pub const ICONS_DIR: &str = "icons";
/// Upper bound for the catalog metadata file.
pub const MAX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;
/// Bounded command queue depth for the resident writer.
const COMMAND_QUEUE: usize = 32;

/// One bounded discovery attempt issued by a committed catalog write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryJob {
    pub ticket: u64,
    pub url: String,
}

/// One committed write and the optional discovery it authorizes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedCatalog {
    pub catalog: Catalog,
    pub discovery: Option<DiscoveryJob>,
}

/// One writer-owned store rooted under the GLib user data directory.
#[derive(Debug, Clone)]
pub struct CatalogStore {
    root: PathBuf,
    catalog: Option<Catalog>,
    next_discovery_ticket: u64,
    discovery_tickets: HashMap<String, u64>,
}

impl CatalogStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            catalog: None,
            next_discovery_ticket: 1,
            discovery_tickets: HashMap::new(),
        }
    }

    /// Loads the catalog once. A missing file is an empty catalog; malformed,
    /// unversioned, or unsupported data is an error and is left untouched.
    pub fn load(&mut self) -> Result<Catalog, CatalogError> {
        let path = catalog_path(&self.root);
        let catalog = match fs::metadata(&path) {
            Ok(metadata) => {
                if !metadata.is_file() || metadata.len() > MAX_CATALOG_BYTES {
                    return self.record_load_error(CatalogError::Unreadable);
                }
                let bytes = match fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(_) => return self.record_load_error(CatalogError::Unreadable),
                };
                if bytes.len() as u64 > MAX_CATALOG_BYTES {
                    return self.record_load_error(CatalogError::Unreadable);
                }
                let catalog: Catalog = match serde_json::from_slice(&bytes) {
                    Ok(catalog) => catalog,
                    Err(_) => return self.record_load_error(CatalogError::Unreadable),
                };
                if let Err(error) = catalog.validate() {
                    return self.record_load_error(error);
                }
                catalog
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Catalog::empty(),
            Err(_) => return self.record_load_error(CatalogError::Unreadable),
        };

        self.catalog = Some(catalog.clone());
        Ok(catalog)
    }

    /// Test convenience for the common committed-only assertion.
    #[cfg(test)]
    pub fn apply(&mut self, command: CatalogCommand) -> Result<Catalog, CatalogError> {
        self.apply_with_discovery(command)
            .map(|applied| applied.catalog)
    }

    /// Applies one command and reports a discovery attempt it authorizes.
    pub fn apply_with_discovery(
        &mut self,
        command: CatalogCommand,
    ) -> Result<AppliedCatalog, CatalogError> {
        if self.catalog.is_none() {
            self.load()?;
        }
        let before = self.catalog.clone().ok_or(CatalogError::Unreadable)?;
        let mut next = before.clone();
        let mut new_asset: Option<Vec<u8>> = None;
        let mut invalidate_tickets: Vec<String> = Vec::new();
        let mut start_discovery: Option<String> = None;

        match command {
            CatalogCommand::AddLink {
                name,
                url,
                icon_source,
                aliases,
            } => {
                if let Some(source) = icon_source {
                    let (asset, bytes) = stage_icon(import_icon(&source)?);
                    next.insert_link(&name, &url, Some(asset))?;
                    new_asset = Some(bytes);
                    invalidate_tickets.push(url.clone());
                } else {
                    next.insert_link(&name, &url, None)?;
                    start_discovery = Some(url.clone());
                }
                next.set_link_aliases(&url, aliases)?;
            }
            CatalogCommand::AddLinkWithoutIcon { name, url } => {
                next.insert_link(&name, &url, None)?;
                invalidate_tickets.push(url);
            }
            CatalogCommand::AddLinkIcon {
                name,
                url,
                icon_png,
                aliases,
            } => {
                let (asset, bytes) = stage_icon(import_normalized_icon(&icon_png)?);
                next.insert_link(&name, &url, Some(asset))?;
                next.set_link_aliases(&url, aliases)?;
                new_asset = Some(bytes);
                invalidate_tickets.push(url);
            }
            CatalogCommand::AddLinkImageBytes {
                name,
                url,
                image_bytes,
            } => {
                let (asset, bytes) = stage_icon(import_image_bytes(&image_bytes)?);
                next.insert_link(&name, &url, Some(asset))?;
                new_asset = Some(bytes);
                invalidate_tickets.push(url);
            }
            CatalogCommand::UpdateLink {
                original_url,
                name,
                url,
                icon_source,
                aliases,
            } => {
                next.update_link(&original_url, &name, &url)?;
                invalidate_tickets.push(original_url);
                if let Some(source) = icon_source {
                    let (asset, bytes) = stage_icon(import_icon(&source)?);
                    let index = next
                        .links
                        .iter()
                        .position(|link| link.url == url)
                        .ok_or(CatalogError::LinkNotFound)?;
                    next.links[index].icon = Some(asset);
                    next.links[index].icon_discovered = false;
                    new_asset = Some(bytes);
                    invalidate_tickets.push(url.clone());
                } else if next.link_discovery_eligible(&url) {
                    start_discovery = Some(url.clone());
                }
                if let Some(aliases) = aliases {
                    next.set_link_aliases(&url, aliases)?;
                }
            }
            CatalogCommand::UpdateLinkWithoutIcon {
                original_url,
                name,
                url,
            } => {
                next.update_link(&original_url, &name, &url)?;
                invalidate_tickets.push(original_url);
                invalidate_tickets.push(url);
            }
            CatalogCommand::UpdateLinkIcon {
                original_url,
                name,
                url,
                icon_png,
                aliases,
            } => {
                next.update_link(&original_url, &name, &url)?;
                let (asset, bytes) = stage_icon(import_normalized_icon(&icon_png)?);
                let index = next
                    .links
                    .iter()
                    .position(|link| link.url == url)
                    .ok_or(CatalogError::LinkNotFound)?;
                next.links[index].icon = Some(asset);
                next.links[index].icon_discovered = false;
                if let Some(aliases) = aliases {
                    next.set_link_aliases(&url, aliases)?;
                }
                new_asset = Some(bytes);
                invalidate_tickets.push(original_url);
                invalidate_tickets.push(url);
            }
            CatalogCommand::UpdateLinkImageBytes {
                original_url,
                name,
                url,
                image_bytes,
            } => {
                next.update_link(&original_url, &name, &url)?;
                let (asset, bytes) = stage_icon(import_image_bytes(&image_bytes)?);
                let index = next
                    .links
                    .iter()
                    .position(|link| link.url == url)
                    .ok_or(CatalogError::LinkNotFound)?;
                next.links[index].icon = Some(asset);
                next.links[index].icon_discovered = false;
                new_asset = Some(bytes);
                invalidate_tickets.push(original_url);
                invalidate_tickets.push(url);
            }
            CatalogCommand::AttachDiscoveredIcon {
                ticket,
                url,
                icon_png,
            } => {
                // The serialized writer is the authority on this attempt: the
                // exact URL must still hold the same ticket and an icon that a
                // discovery may replace. A mismatch is silently stale.
                if self.discovery_tickets.get(&url).copied() != Some(ticket) {
                    return Err(CatalogError::StaleDiscovery);
                }
                self.discovery_tickets.remove(&url);
                let index = next
                    .links
                    .iter()
                    .position(|link| link.url == url)
                    .ok_or(CatalogError::StaleDiscovery)?;
                if next.links[index].icon.is_some() && !next.links[index].icon_discovered {
                    return Err(CatalogError::StaleDiscovery);
                }
                let (asset, bytes) = stage_icon(import_normalized_icon(&icon_png)?);
                next.attach_discovered_icon(&url, asset)
                    .map_err(|_| CatalogError::StaleDiscovery)?;
                new_asset = Some(bytes);
                invalidate_tickets.push(url);
            }
            CatalogCommand::DeleteLink { url } => {
                next.remove_link(&url)?;
                invalidate_tickets.push(url);
            }
            CatalogCommand::SetAppPin { desktop_id, pinned } => {
                next.set_app_pin(&desktop_id, pinned)?;
            }
            CatalogCommand::SetAppIcon {
                desktop_id,
                source,
                aliases,
            } => {
                let (asset, bytes) = stage_icon(import_icon(&source)?);
                next.set_app_icon(&desktop_id, Some(asset))?;
                next.set_app_aliases(&desktop_id, aliases)?;
                new_asset = Some(bytes);
            }
            CatalogCommand::SetAppIconBytes {
                desktop_id,
                icon_png,
                aliases,
            } => {
                let (asset, bytes) = stage_icon(import_normalized_icon(&icon_png)?);
                next.set_app_icon(&desktop_id, Some(asset))?;
                next.set_app_aliases(&desktop_id, aliases)?;
                new_asset = Some(bytes);
            }
            CatalogCommand::SetAppAliases {
                desktop_id,
                aliases,
            } => {
                next.set_app_aliases(&desktop_id, aliases)?;
            }
            CatalogCommand::RecordLinkLaunch { url } => {
                // A counter never creates a link and never rewrites the file
                // when its target is already gone.
                if !next.record_link_launch(&url) {
                    return Ok(AppliedCatalog {
                        catalog: next,
                        discovery: None,
                    });
                }
            }
            CatalogCommand::RecordAppLaunch { desktop_id } => {
                next.record_app_launch(&desktop_id)?;
            }
            CatalogCommand::SetLaunchOrder { order } => {
                next.set_launch_order(order);
            }
            CatalogCommand::ResetLaunchCounts => {
                next.reset_launch_counts();
            }
            CatalogCommand::RestoreAppDefault { desktop_id } => {
                next.set_app_icon(&desktop_id, None)?;
            }
        }

        if let Err(error) = next.validate() {
            return Err(CatalogError::SaveFailed(error.to_string()));
        }

        let previous_references = before.icon_references();
        let mut published_asset: Option<(String, bool)> = None;
        if let Some(bytes) = new_asset {
            let name = icons::asset_name(&bytes);
            let newly_published = !previous_references.contains(&name);
            publish_asset(&self.root, &name, &bytes)?;
            published_asset = Some((name, newly_published));
        }

        let serialized = serde_json::to_vec_pretty(&next)
            .map_err(|error| CatalogError::SaveFailed(error.to_string()))?;
        if let Err(error) = write_catalog_atomic(&self.root, &serialized) {
            if let Some((name, true)) = published_asset {
                remove_asset(&self.root, &name);
            }
            return Err(error);
        }

        self.catalog = Some(next.clone());

        for name in previous_references.difference(&next.icon_references()) {
            remove_asset(&self.root, name);
        }

        for url in invalidate_tickets {
            self.discovery_tickets.remove(&url);
        }
        let discovery = start_discovery.map(|url| {
            // The sequence is process-local and monotonic, so a ticket is
            // never reused by a later add, edit, or re-add.
            let ticket = self.next_discovery_ticket;
            self.next_discovery_ticket = self.next_discovery_ticket.saturating_add(1);
            self.discovery_tickets.insert(url.clone(), ticket);
            DiscoveryJob { ticket, url }
        });

        Ok(AppliedCatalog {
            catalog: next,
            discovery,
        })
    }

    #[cfg(test)]
    pub fn catalog(&self) -> Option<&Catalog> {
        self.catalog.as_ref()
    }

    #[cfg(test)]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn record_load_error(&mut self, error: CatalogError) -> Result<Catalog, CatalogError> {
        self.catalog = None;
        Err(error)
    }
}

fn import_icon(source: &Path) -> Result<icons::NormalizedIcon, CatalogError> {
    let bytes =
        icons::read_bounded(source).map_err(|error| CatalogError::Icon(error.to_string()))?;
    icons::validate_and_normalize(&bytes).map_err(|error| CatalogError::Icon(error.to_string()))
}

fn import_normalized_icon(bytes: &[u8]) -> Result<icons::NormalizedIcon, CatalogError> {
    icons::validate_normalized_png(bytes).map_err(|error| CatalogError::Icon(error.to_string()))
}

fn import_image_bytes(bytes: &[u8]) -> Result<icons::NormalizedIcon, CatalogError> {
    icons::validate_and_normalize(bytes).map_err(|error| CatalogError::Icon(error.to_string()))
}

fn stage_icon(normalized: icons::NormalizedIcon) -> (String, Vec<u8>) {
    let name = icons::asset_name(&normalized.bytes);
    (name, normalized.bytes)
}

fn publish_asset(root: &Path, name: &str, bytes: &[u8]) -> Result<(), CatalogError> {
    if !valid_icon_name(name) {
        return Err(CatalogError::InvalidIconReference);
    }
    ensure_private_directory(root).map_err(|error| CatalogError::SaveFailed(error.to_string()))?;
    let directory = root.join(ICONS_DIR);
    ensure_private_directory(&directory)
        .map_err(|error| CatalogError::SaveFailed(error.to_string()))?;
    let destination = directory.join(name);
    if destination.is_file() {
        return Ok(());
    }

    let temp = directory.join(temp_name(name));
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        make_private_file(&file);
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &destination)?;
        Ok(())
    })();

    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(CatalogError::SaveFailed(error.to_string()));
    }
    Ok(())
}

fn write_catalog_atomic(root: &Path, bytes: &[u8]) -> Result<(), CatalogError> {
    ensure_private_directory(root).map_err(|error| CatalogError::SaveFailed(error.to_string()))?;
    let destination = catalog_path(root);
    let temp = root.join(temp_name(CATALOG_FILE));

    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        make_private_file(&file);
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &destination)?;
        if let Ok(directory) = File::open(root) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();

    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(CatalogError::SaveFailed(error.to_string()));
    }
    Ok(())
}

fn remove_asset(root: &Path, name: &str) {
    if valid_icon_name(name) {
        let _ = fs::remove_file(icon_path(root, name));
    }
}

/// Creates an app-owned directory once with user-only permissions.
fn ensure_private_directory(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// New catalog and icon files stay readable only by their owner.
fn make_private_file(file: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = file;
}

fn temp_name(base: &str) -> String {
    format!(
        ".{base}.tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
    )
}

/// Absolute catalog metadata path for one launcher data root.
pub fn catalog_path(root: &Path) -> PathBuf {
    root.join(CATALOG_FILE)
}

/// Absolute copied-asset path for one stored icon reference.
pub fn icon_path(root: &Path, name: &str) -> PathBuf {
    root.join(ICONS_DIR).join(name)
}

/// One worker event delivered to the GTK main context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogEvent {
    Loaded(Result<Catalog, CatalogError>),
    Committed {
        request: u64,
        catalog: Catalog,
        discovery: Option<DiscoveryJob>,
    },
    DiscoveryIgnored {
        request: u64,
    },
    Failed {
        request: u64,
        error: CatalogError,
    },
}

/// Handle to the single resident writer thread.
pub struct CatalogWorker {
    commands: SyncSender<(u64, CatalogCommand)>,
    events: Receiver<CatalogEvent>,
    next_request: AtomicU64,
}

impl CatalogWorker {
    /// Starts the writer, which loads the catalog before accepting commands.
    pub fn spawn(root: PathBuf) -> Self {
        let (commands, command_receiver) = mpsc::sync_channel(COMMAND_QUEUE);
        let (event_sender, events) = mpsc::channel();
        let fallback = event_sender.clone();

        let spawned = thread::Builder::new()
            .name("turbo-launcher-catalog".to_string())
            .spawn(move || {
                let mut store = CatalogStore::new(root);
                let loaded = store.load();
                if event_sender.send(CatalogEvent::Loaded(loaded)).is_err() {
                    return;
                }
                while let Ok((request, command)) = command_receiver.recv() {
                    let attaching = matches!(command, CatalogCommand::AttachDiscoveredIcon { .. });
                    let event = match store.apply_with_discovery(command) {
                        Ok(applied) => CatalogEvent::Committed {
                            request,
                            catalog: applied.catalog,
                            discovery: applied.discovery,
                        },
                        Err(CatalogError::StaleDiscovery) => {
                            CatalogEvent::DiscoveryIgnored { request }
                        }
                        Err(error) if attaching && matches!(error, CatalogError::Icon(_)) => {
                            CatalogEvent::DiscoveryIgnored { request }
                        }
                        Err(error) => CatalogEvent::Failed { request, error },
                    };
                    if event_sender.send(event).is_err() {
                        break;
                    }
                }
            });

        if spawned.is_err() {
            let error =
                CatalogError::SaveFailed("The saved links worker could not start".to_string());
            let _ = fallback.send(CatalogEvent::Loaded(Err(error)));
        }

        Self {
            commands,
            events,
            next_request: AtomicU64::new(1),
        }
    }

    /// Enqueues one mutation without blocking the caller and returns its ID.
    pub fn submit(&self, command: CatalogCommand) -> Result<u64, CatalogError> {
        let request = self.next_request.fetch_add(1, Ordering::Relaxed);
        self.commands
            .try_send((request, command))
            .map_err(|error| match error {
                TrySendError::Full(_) => CatalogError::Busy,
                TrySendError::Disconnected(_) => {
                    CatalogError::SaveFailed("The saved links worker stopped".to_string())
                }
            })?;
        Ok(request)
    }

    /// Distinguishes an empty queue from a stopped writer.
    pub fn poll_result(&self) -> Result<Option<CatalogEvent>, ()> {
        match self.events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use image::ImageEncoder;

    use super::*;
    use crate::catalog::LaunchOrder;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "turbo-launcher-catalog-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("test directory");
            Self(path)
        }

        fn root(&self) -> PathBuf {
            self.0.clone()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct RestorePermissions(PathBuf);

    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    fn png_bytes(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba(color));
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(
                pixels.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .expect("encode png");
        bytes
    }

    fn write_icon(dir: &TempDir, name: &str, color: [u8; 4]) -> PathBuf {
        let path = dir.0.join(name);
        fs::write(&path, png_bytes(8, 8, color)).expect("write icon");
        path
    }

    fn add_link(name: &str, url: &str, icon: Option<PathBuf>) -> CatalogCommand {
        CatalogCommand::AddLink {
            name: name.to_string(),
            url: url.to_string(),
            icon_source: icon,
            aliases: Vec::new(),
        }
    }

    #[test]
    fn saves_reloads_and_keeps_full_url_identity_and_original_order() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());

        assert_eq!(store.load().unwrap(), Catalog::empty());
        store
            .apply(add_link("Uno", "https://example.com/one?q=1#frag", None))
            .unwrap();
        store
            .apply(add_link("Dos", "https://example.com/two", None))
            .unwrap();

        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(catalog_path(&root)).unwrap()).unwrap();
        assert_eq!(raw["version"], 1);
        assert_eq!(raw["links"][0]["url"], "https://example.com/one?q=1#frag");

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert_eq!(
            catalog
                .links
                .iter()
                .map(|link| link.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Uno", "Dos"],
        );
        assert_eq!(catalog.links[0].url, "https://example.com/one?q=1#frag");
    }

    #[test]
    fn creates_a_missing_data_directory_on_the_first_save() {
        let dir = TempDir::new();
        let root = dir.root().join("nested").join("turbo-launcher");
        let mut store = CatalogStore::new(root.clone());

        assert_eq!(store.load().unwrap(), Catalog::empty());
        store
            .apply(add_link("Uno", "https://example.com/a", None))
            .unwrap();

        assert!(catalog_path(&root).is_file());
    }

    #[test]
    fn unreadable_or_future_catalog_is_never_replaced() {
        let dir = TempDir::new();
        let root = dir.root();
        fs::create_dir_all(&root).unwrap();

        fs::write(catalog_path(&root), b"{not json").unwrap();
        let before = fs::read(catalog_path(&root)).unwrap();
        let mut store = CatalogStore::new(root.clone());
        assert_eq!(store.load(), Err(CatalogError::Unreadable));
        assert_eq!(
            store.apply(add_link("Uno", "https://example.com/a", None)),
            Err(CatalogError::Unreadable),
        );
        assert_eq!(fs::read(catalog_path(&root)).unwrap(), before);

        fs::write(catalog_path(&root), br#"{"version":2}"#).unwrap();
        let before = fs::read(catalog_path(&root)).unwrap();
        let mut store = CatalogStore::new(root.clone());
        assert_eq!(store.load(), Err(CatalogError::UnsupportedVersion(2)),);
        assert!(store
            .apply(add_link("Dos", "https://example.com/b", None))
            .is_err());
        assert_eq!(fs::read(catalog_path(&root)).unwrap(), before);
    }

    #[test]
    fn empty_or_versionless_catalog_files_are_never_replaced() {
        let dir = TempDir::new();
        let root = dir.root();
        for contents in [b"".as_slice(), br#"{"links":[]}"#.as_slice()] {
            fs::write(catalog_path(&root), contents).unwrap();
            let before = fs::read(catalog_path(&root)).unwrap();
            let mut store = CatalogStore::new(root.clone());
            assert_eq!(store.load(), Err(CatalogError::Unreadable));
            assert_eq!(
                store.apply(add_link("Uno", "https://example.com/a", None)),
                Err(CatalogError::Unreadable),
            );
            assert_eq!(fs::read(catalog_path(&root)).unwrap(), before);
        }
    }

    #[test]
    fn failed_import_preserves_previous_link_and_icon_after_reopen() {
        let dir = TempDir::new();
        let root = dir.root();
        let icon = write_icon(&dir, "old.png", [10, 20, 30, 255]);
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        store
            .apply(add_link("Uno", "https://example.com/a", Some(icon)))
            .unwrap();

        let catalog = store.catalog().unwrap();
        let icon_name = catalog.links[0].icon.clone().unwrap();
        let old_catalog = fs::read(catalog_path(&root)).unwrap();
        let old_asset = fs::read(icon_path(&root, &icon_name)).unwrap();

        let bad = dir.0.join("bad.png");
        fs::write(&bad, b"not an image").unwrap();
        assert!(matches!(
            store.apply(CatalogCommand::UpdateLink {
                original_url: "https://example.com/a".to_string(),
                name: "Changed".to_string(),
                url: "https://example.com/a".to_string(),
                icon_source: Some(bad),
                aliases: None,
            }),
            Err(CatalogError::Icon(_)),
        ));

        assert_eq!(fs::read(catalog_path(&root)).unwrap(), old_catalog);
        assert_eq!(fs::read(icon_path(&root, &icon_name)).unwrap(), old_asset);

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert_eq!(catalog.links[0].name, "Uno");
        assert_eq!(catalog.links[0].icon.as_deref(), Some(icon_name.as_str()));
        assert!(icon_path(reopened.root(), &icon_name).is_file());
    }

    #[test]
    fn url_imported_png_commits_atomically_and_failed_bytes_preserve_the_catalog() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();

        let first = png_bytes(4, 4, [10, 20, 30, 255]);
        store
            .apply(CatalogCommand::AddLinkIcon {
                name: "Uno".to_string(),
                url: "https://example.com/a".to_string(),
                icon_png: first,
                aliases: Vec::new(),
            })
            .unwrap();
        let catalog = store.catalog().unwrap();
        let first_icon = catalog.links[0].icon.clone().unwrap();
        assert!(icon_path(&root, &first_icon).is_file());

        let old_catalog = fs::read(catalog_path(&root)).unwrap();
        let old_asset = fs::read(icon_path(&root, &first_icon)).unwrap();

        assert!(matches!(
            store.apply(CatalogCommand::UpdateLinkIcon {
                original_url: "https://example.com/a".to_string(),
                name: "Uno cambiado".to_string(),
                url: "https://example.com/a".to_string(),
                icon_png: b"not a png".to_vec(),
                aliases: None,
            }),
            Err(CatalogError::Icon(_)),
        ));
        assert_eq!(fs::read(catalog_path(&root)).unwrap(), old_catalog);
        assert_eq!(fs::read(icon_path(&root, &first_icon)).unwrap(), old_asset);

        assert!(matches!(
            store.apply(CatalogCommand::AddLinkIcon {
                name: "Dos".to_string(),
                url: "https://example.com/b".to_string(),
                icon_png: b"still not a png".to_vec(),
                aliases: Vec::new(),
            }),
            Err(CatalogError::Icon(_)),
        ));
        assert!(store
            .catalog()
            .unwrap()
            .links
            .iter()
            .all(|link| link.name != "Dos"));

        let second = png_bytes(5, 5, [200, 120, 40, 255]);
        store
            .apply(CatalogCommand::UpdateLinkIcon {
                original_url: "https://example.com/a".to_string(),
                name: "Uno".to_string(),
                url: "https://example.com/a".to_string(),
                icon_png: second,
                aliases: None,
            })
            .unwrap();
        let catalog = store.catalog().unwrap();
        let second_icon = catalog.links[0].icon.clone().unwrap();
        assert_ne!(first_icon, second_icon);
        assert!(!icon_path(&root, &first_icon).exists());
        assert!(icon_path(&root, &second_icon).is_file());

        store
            .apply(CatalogCommand::SetAppIconBytes {
                desktop_id: "editor.desktop".to_string(),
                icon_png: png_bytes(6, 6, [1, 2, 3, 255]),
                aliases: Vec::new(),
            })
            .unwrap();
        let app_icon = store
            .catalog()
            .unwrap()
            .icon_for_app("editor.desktop")
            .unwrap()
            .to_string();
        assert!(icon_path(&root, &app_icon).is_file());

        let app_catalog = fs::read(catalog_path(&root)).unwrap();
        assert!(matches!(
            store.apply(CatalogCommand::SetAppIconBytes {
                desktop_id: "editor.desktop".to_string(),
                icon_png: b"bad app png".to_vec(),
                aliases: Vec::new(),
            }),
            Err(CatalogError::Icon(_)),
        ));
        assert_eq!(fs::read(catalog_path(&root)).unwrap(), app_catalog);

        let mut reopened = CatalogStore::new(root.clone());
        let catalog = reopened.load().unwrap();
        assert_eq!(catalog.links[0].icon.as_deref(), Some(second_icon.as_str()));
        assert_eq!(
            catalog.icon_for_app("editor.desktop"),
            Some(app_icon.as_str()),
        );
    }

    #[test]
    fn failed_catalog_write_keeps_previous_catalog_and_icon() {
        let dir = TempDir::new();
        let root = dir.root();
        let old_icon = write_icon(&dir, "old.png", [10, 20, 30, 255]);
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        store
            .apply(add_link("Uno", "https://example.com/a", Some(old_icon)))
            .unwrap();

        let catalog = store.catalog().unwrap();
        let old_icon_name = catalog.links[0].icon.clone().unwrap();
        let old_catalog = fs::read(catalog_path(&root)).unwrap();
        let old_asset = fs::read(icon_path(&root, &old_icon_name)).unwrap();
        let new_icon = write_icon(&dir, "new.png", [200, 120, 40, 255]);

        let guard = RestorePermissions(root.clone());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(store
            .apply(CatalogCommand::UpdateLink {
                original_url: "https://example.com/a".to_string(),
                name: "Uno cambiado".to_string(),
                url: "https://example.com/a".to_string(),
                icon_source: Some(new_icon),
                aliases: None,
            })
            .is_err());
        drop(guard);

        assert_eq!(fs::read(catalog_path(&root)).unwrap(), old_catalog);
        assert_eq!(
            fs::read(icon_path(&root, &old_icon_name)).unwrap(),
            old_asset
        );
        let entries = fs::read_dir(root.join(ICONS_DIR))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1, "the uncommitted asset was cleaned up");

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert_eq!(catalog.links[0].name, "Uno");
        assert_eq!(
            catalog.links[0].icon.as_deref(),
            Some(old_icon_name.as_str())
        );
    }

    #[test]
    fn deleting_a_link_prunes_only_unreferenced_assets() {
        let dir = TempDir::new();
        let root = dir.root();
        let icon = write_icon(&dir, "shared.png", [1, 2, 3, 255]);
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        store
            .apply(add_link("Uno", "https://example.com/a", Some(icon.clone())))
            .unwrap();
        store
            .apply(add_link("Dos", "https://example.com/b", Some(icon)))
            .unwrap();

        let catalog = store.catalog().unwrap();
        let shared = catalog.links[0].icon.clone().unwrap();
        assert_eq!(catalog.links[1].icon.as_deref(), Some(shared.as_str()));
        store
            .apply(CatalogCommand::DeleteLink {
                url: "https://example.com/a".to_string(),
            })
            .unwrap();
        assert!(icon_path(&root, &shared).is_file());

        store
            .apply(CatalogCommand::DeleteLink {
                url: "https://example.com/b".to_string(),
            })
            .unwrap();
        assert!(!icon_path(&root, &shared).exists());
        assert!(store.catalog().unwrap().links.is_empty());
    }

    #[test]
    fn app_pins_and_icons_persist_by_desktop_id_and_restore_default() {
        let dir = TempDir::new();
        let root = dir.root();
        let icon = write_icon(&dir, "app.png", [9, 8, 7, 255]);
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();

        store
            .apply(CatalogCommand::SetAppPin {
                desktop_id: "editor.desktop".to_string(),
                pinned: true,
            })
            .unwrap();
        store
            .apply(CatalogCommand::SetAppIcon {
                desktop_id: "editor.desktop".to_string(),
                source: icon,
                aliases: Vec::new(),
            })
            .unwrap();

        let mut reopened = CatalogStore::new(root.clone());
        let catalog = reopened.load().unwrap();
        assert!(catalog.is_pinned("editor.desktop"));
        let icon_name = catalog.icon_for_app("editor.desktop").unwrap().to_string();
        assert!(icon_path(&root, &icon_name).is_file());

        reopened
            .apply(CatalogCommand::RestoreAppDefault {
                desktop_id: "editor.desktop".to_string(),
            })
            .unwrap();
        let mut reopened = CatalogStore::new(root.clone());
        let catalog = reopened.load().unwrap();
        assert!(catalog.is_pinned("editor.desktop"));
        assert!(catalog.icon_for_app("editor.desktop").is_none());
        assert!(!icon_path(&root, &icon_name).exists());

        reopened
            .apply(CatalogCommand::SetAppPin {
                desktop_id: "editor.desktop".to_string(),
                pinned: false,
            })
            .unwrap();
        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert!(catalog.apps.is_empty());
    }

    #[test]
    fn worker_serializes_mutations_and_reloads_the_catalog() {
        let dir = TempDir::new();
        let root = dir.root();
        let worker = CatalogWorker::spawn(root.clone());

        let loaded = worker
            .events
            .recv_timeout(Duration::from_secs(5))
            .expect("initial load event");
        assert_eq!(loaded, CatalogEvent::Loaded(Ok(Catalog::empty())));

        let first = worker
            .submit(add_link("Uno", "https://example.com/a", None))
            .unwrap();
        let second = worker
            .submit(add_link("Dos", "https://example.com/b", None))
            .unwrap();
        assert_eq!(second, first + 1, "each mutation has a unique request ID");

        let expected = [first, second];
        let mut committed = 0;
        while committed < 2 {
            match worker
                .events
                .recv_timeout(Duration::from_secs(5))
                .expect("commit event")
            {
                CatalogEvent::Committed {
                    request, catalog, ..
                } => {
                    assert_eq!(request, expected[committed]);
                    committed += 1;
                    assert_eq!(catalog.links.len(), committed);
                }
                CatalogEvent::Failed { error, .. } => panic!("write failed: {error}"),
                CatalogEvent::DiscoveryIgnored { .. } => panic!("unexpected ignored attachment"),
                CatalogEvent::Loaded(_) => panic!("duplicate load event"),
            }
        }

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert_eq!(
            catalog
                .links
                .iter()
                .map(|link| link.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Uno", "Dos"],
        );
    }

    #[test]
    fn oversized_catalog_files_are_unreadable_and_left_alone() {
        let dir = TempDir::new();
        let root = dir.root();
        fs::write(
            catalog_path(&root),
            vec![b' '; (MAX_CATALOG_BYTES + 1) as usize],
        )
        .unwrap();
        let before = fs::read(catalog_path(&root)).unwrap();

        let mut store = CatalogStore::new(root.clone());
        assert_eq!(store.load(), Err(CatalogError::Unreadable));
        assert!(store
            .apply(add_link("Uno", "https://example.com/a", None))
            .is_err());
        assert_eq!(fs::read(catalog_path(&root)).unwrap(), before);
    }

    #[test]
    fn stored_catalog_and_assets_are_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let root = dir.root().join("private");
        let icon = write_icon(&dir, "source.png", [7, 8, 9, 255]);
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        store
            .apply(add_link("Uno", "https://example.com/a", Some(icon)))
            .unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join(ICONS_DIR)), 0o700);
        assert_eq!(mode(&catalog_path(&root)), 0o600);
        let icon_name = store.catalog().unwrap().links[0].icon.clone().unwrap();
        assert_eq!(mode(&icon_path(&root, &icon_name)), 0o600);
    }

    #[test]
    fn catalog_icon_references_are_copied_assets() {
        let dir = TempDir::new();
        let root = dir.root();
        let icon = write_icon(&dir, "source.png", [4, 5, 6, 255]);
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        store
            .apply(add_link("Uno", "https://example.com/a", Some(icon)))
            .unwrap();

        let catalog = store.catalog().unwrap();
        let icon_name = catalog.links[0].icon.clone().unwrap();
        assert!(crate::catalog::valid_icon_name(&icon_name));
        assert!(icon_path(&root, &icon_name).is_file());
        assert!(!icon_path(&root, &icon_name).is_symlink());
    }

    #[test]
    fn duplicate_and_invalid_commands_leave_the_catalog_unchanged() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        store
            .apply(add_link("Uno", "https://example.com/a", None))
            .unwrap();
        let before = fs::read(catalog_path(&root)).unwrap();

        assert_eq!(
            store.apply(add_link("Otra", "https://EXAMPLE.com/a", None)),
            Err(CatalogError::DuplicateLink),
        );
        assert_eq!(
            store.apply(add_link("Sin URL", "file:///tmp/a", None)),
            Err(CatalogError::InvalidUrl("file".to_string())),
        );
        assert_eq!(fs::read(catalog_path(&root)).unwrap(), before);
    }

    #[test]
    fn icon_references_use_a_set_for_pruning() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link(
                "Uno",
                "https://example.com/a",
                Some("icon-a.png".to_string()),
            )
            .unwrap();
        let references: HashSet<String> = catalog.icon_references();
        assert!(references.contains("icon-a.png"));
    }

    fn attach(ticket: u64, url: &str, icon_png: Vec<u8>) -> CatalogCommand {
        CatalogCommand::AttachDiscoveredIcon {
            ticket,
            url: url.to_string(),
            icon_png,
        }
    }

    fn edit_link(
        original_url: &str,
        name: &str,
        url: &str,
        icon_source: Option<PathBuf>,
    ) -> CatalogCommand {
        CatalogCommand::UpdateLink {
            original_url: original_url.to_string(),
            name: name.to_string(),
            url: url.to_string(),
            icon_source,
            aliases: None,
        }
    }

    #[test]
    fn an_iconless_add_commits_the_link_before_issuing_one_discovery_ticket() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();

        let applied = store
            .apply_with_discovery(add_link("Uno", "https://example.com/a?q=1#frag", None))
            .unwrap();
        assert!(
            catalog_path(&root).is_file(),
            "the link must be published before any discovery attempt",
        );
        let job = applied.discovery.expect("discovery ticket");
        assert_eq!(job.url, "https://example.com/a?q=1#frag");
        assert_eq!(job.ticket, 1);

        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(catalog_path(&root)).unwrap()).unwrap();
        assert_eq!(raw["links"][0]["url"], "https://example.com/a?q=1#frag");
        assert!(raw["links"][0].get("icon_discovered").is_none());
    }

    #[test]
    fn a_same_url_edit_issues_a_fresh_ticket_and_the_old_one_is_stale() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let url = "https://example.com/a";

        let first_job = store
            .apply_with_discovery(add_link("Uno", url, None))
            .unwrap()
            .discovery
            .expect("first ticket");
        store
            .apply(attach(
                first_job.ticket,
                url,
                png_bytes(4, 4, [1, 2, 3, 255]),
            ))
            .unwrap();
        let first_icon = store.catalog().unwrap().links[0].icon.clone().unwrap();
        assert!(store.catalog().unwrap().links[0].icon_discovered);

        let second_job = store
            .apply_with_discovery(edit_link(url, "Uno", url, None))
            .unwrap()
            .discovery
            .expect("edit ticket");
        assert_ne!(second_job.ticket, first_job.ticket);
        assert_eq!(second_job.url, url);

        assert_eq!(
            store.apply(attach(
                first_job.ticket,
                url,
                png_bytes(6, 6, [9, 9, 9, 255])
            )),
            Err(CatalogError::StaleDiscovery),
        );
        assert_eq!(
            store.catalog().unwrap().links[0].icon,
            Some(first_icon.clone())
        );

        store
            .apply(attach(
                second_job.ticket,
                url,
                png_bytes(5, 5, [7, 8, 9, 255]),
            ))
            .unwrap();
        let catalog = store.catalog().unwrap();
        assert_ne!(catalog.links[0].icon.as_deref(), Some(first_icon.as_str()));
        assert!(catalog.links[0].icon_discovered);

        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(catalog_path(&root)).unwrap()).unwrap();
        assert_eq!(raw["links"][0]["icon_discovered"], true);
        let mut reopened = CatalogStore::new(root);
        let reloaded = reopened.load().unwrap();
        assert!(reloaded.links[0].icon_discovered);
        assert_eq!(
            reloaded.links[0].icon.as_deref(),
            catalog.links[0].icon.as_deref(),
        );
    }

    #[test]
    fn explicit_file_or_url_icons_are_manual_and_cancel_discovery() {
        let dir = TempDir::new();
        let root = dir.root();
        let icon = write_icon(&dir, "mine.png", [1, 2, 3, 255]);
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let url = "https://example.com/a";

        let added = store
            .apply_with_discovery(add_link("Uno", url, Some(icon.clone())))
            .unwrap();
        assert_eq!(added.discovery, None);
        assert!(!store.catalog().unwrap().links[0].icon_discovered);

        let pending = store
            .apply_with_discovery(add_link("Dos", "https://example.com/b", None))
            .unwrap()
            .discovery
            .expect("automatic ticket");
        let explicit = store
            .apply_with_discovery(edit_link(
                "https://example.com/b",
                "Dos",
                "https://example.com/b",
                Some(icon),
            ))
            .unwrap();
        assert_eq!(explicit.discovery, None);
        assert!(!store.catalog().unwrap().links[1].icon_discovered);
        assert_eq!(
            store.apply(attach(
                pending.ticket,
                "https://example.com/b",
                png_bytes(3, 3, [4, 5, 6, 255]),
            )),
            Err(CatalogError::StaleDiscovery),
        );

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert!(!catalog.links[0].icon_discovered);
        assert!(!catalog.links[1].icon_discovered);
    }

    #[test]
    fn delete_and_readd_of_the_same_url_never_reuses_a_ticket() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let url = "https://example.com/a";

        let first_job = store
            .apply_with_discovery(add_link("Uno", url, None))
            .unwrap()
            .discovery
            .expect("first ticket");
        store
            .apply(CatalogCommand::DeleteLink {
                url: url.to_string(),
            })
            .unwrap();
        let second_job = store
            .apply_with_discovery(add_link("Uno otra vez", url, None))
            .unwrap()
            .discovery
            .expect("second ticket");
        assert_ne!(second_job.ticket, first_job.ticket);

        assert_eq!(
            store.apply(attach(
                first_job.ticket,
                url,
                png_bytes(2, 2, [1, 1, 1, 255])
            )),
            Err(CatalogError::StaleDiscovery),
        );
        assert!(store.catalog().unwrap().links[0].icon.is_none());
        store
            .apply(attach(
                second_job.ticket,
                url,
                png_bytes(2, 2, [2, 2, 2, 255]),
            ))
            .unwrap();
        assert!(store.catalog().unwrap().links[0].icon_discovered);
    }

    #[test]
    fn failed_attachment_keeps_the_link_and_prior_image() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let url = "https://example.com/a";

        let job = store
            .apply_with_discovery(add_link("Uno", url, None))
            .unwrap()
            .discovery
            .expect("ticket");
        assert!(matches!(
            store.apply(attach(job.ticket, url, b"not a png".to_vec())),
            Err(CatalogError::Icon(_)),
        ));
        assert!(catalog_path(&root).is_file());
        assert!(store.catalog().unwrap().links[0].icon.is_none());
        assert_eq!(
            store.apply(attach(job.ticket, url, png_bytes(2, 2, [3, 3, 3, 255]))),
            Err(CatalogError::StaleDiscovery),
            "a consumed attempt is never retried",
        );
    }

    #[test]
    fn url_change_keeps_the_prior_image_and_starts_a_new_attempt() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let original = "https://example.com/a";
        let changed = "https://example.com/b";

        let first_job = store
            .apply_with_discovery(add_link("Uno", original, None))
            .unwrap()
            .discovery
            .expect("first ticket");
        store
            .apply(attach(
                first_job.ticket,
                original,
                png_bytes(3, 3, [1, 2, 3, 255]),
            ))
            .unwrap();
        let kept_icon = store.catalog().unwrap().links[0].icon.clone().unwrap();

        let second_job = store
            .apply_with_discovery(edit_link(original, "Uno", changed, None))
            .unwrap()
            .discovery
            .expect("changed-url ticket");
        assert_eq!(second_job.url, changed);
        assert_ne!(second_job.ticket, first_job.ticket);
        assert_eq!(
            store.catalog().unwrap().links[0].icon.as_deref(),
            Some(kept_icon.as_str()),
        );
        assert_eq!(
            store.apply(attach(
                first_job.ticket,
                original,
                png_bytes(4, 4, [4, 4, 4, 255])
            )),
            Err(CatalogError::StaleDiscovery),
        );
        assert_eq!(
            store.catalog().unwrap().links[0].icon.as_deref(),
            Some(kept_icon.as_str()),
        );
        store
            .apply(attach(
                second_job.ticket,
                changed,
                png_bytes(4, 4, [5, 5, 5, 255]),
            ))
            .unwrap();
        assert!(store.catalog().unwrap().links[0].icon_discovered);
    }

    #[test]
    fn an_unmarked_reloaded_icon_is_manual_and_gets_no_discovery() {
        let dir = TempDir::new();
        let root = dir.root();
        fs::create_dir_all(&root).unwrap();
        fs::write(
            catalog_path(&root),
            br#"{"version":1,"links":[{"name":"Uno","url":"https://example.com/a","icon":"icon-old.png"}]}"#,
        )
        .unwrap();
        let mut store = CatalogStore::new(root);
        let catalog = store.load().unwrap();
        assert!(!catalog.links[0].icon_discovered);
        let applied = store
            .apply_with_discovery(edit_link(
                "https://example.com/a",
                "Uno",
                "https://example.com/a",
                None,
            ))
            .unwrap();
        assert_eq!(applied.discovery, None);
    }

    #[test]
    fn extension_image_bytes_are_normalized_and_invalid_bytes_preserve_the_catalog() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        let png = png_bytes(8, 8, [10, 20, 30, 255]);

        let applied = store
            .apply_with_discovery(CatalogCommand::AddLinkImageBytes {
                name: "Brave save".to_string(),
                url: "https://example.com/brave".to_string(),
                image_bytes: png,
            })
            .expect("image bytes commit");
        assert!(applied.catalog.links[0].icon.is_some());
        let committed_icon = applied.catalog.links[0].icon.clone().unwrap();
        assert!(icon_path(&root, &committed_icon).is_file());

        let failed = store.apply_with_discovery(CatalogCommand::AddLinkImageBytes {
            name: "Bad bytes".to_string(),
            url: "https://example.com/bad".to_string(),
            image_bytes: b"not an image".to_vec(),
        });
        assert!(matches!(failed, Err(CatalogError::Icon(_))));
        assert_eq!(store.catalog().unwrap().links.len(), 1);
        assert!(icon_path(&root, &committed_icon).is_file());

        let mut reloaded = CatalogStore::new(root);
        let catalog = reloaded.load().expect("reload after failure");
        assert_eq!(catalog.links.len(), 1);
        assert_eq!(catalog.links[0].url, "https://example.com/brave");
    }

    #[test]
    fn browser_commands_never_start_implicit_browsing_discovery() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().expect("load");

        let applied = store
            .apply_with_discovery(CatalogCommand::AddLinkWithoutIcon {
                name: "Brave save".to_string(),
                url: "https://example.com/browser".to_string(),
            })
            .expect("add without icon");
        assert_eq!(applied.discovery, None);
        assert!(applied.catalog.links[0].icon.is_none());

        let applied = store
            .apply_with_discovery(CatalogCommand::UpdateLinkWithoutIcon {
                original_url: "https://example.com/browser".to_string(),
                name: "Brave rename".to_string(),
                url: "https://example.com/browser".to_string(),
            })
            .expect("update without icon");
        assert_eq!(applied.discovery, None);
        assert_eq!(applied.catalog.links[0].name, "Brave rename");
        assert!(applied.catalog.links[0].icon.is_none());
    }

    fn alias_list(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn link_aliases_commit_clear_and_survive_browser_and_icon_edits() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let url = "https://example.com/one?q=1#f";

        store
            .apply(CatalogCommand::AddLink {
                name: "Uno".to_string(),
                url: url.to_string(),
                icon_source: None,
                aliases: alias_list(&["Café", "marina"]),
            })
            .unwrap();
        assert_eq!(
            store.catalog().unwrap().aliases_for_link(url),
            ["Café", "marina"],
        );

        let renamed = "https://example.com/renamed?q=2";
        store
            .apply(CatalogCommand::UpdateLinkWithoutIcon {
                original_url: url.to_string(),
                name: "Renamed".to_string(),
                url: renamed.to_string(),
            })
            .unwrap();
        assert_eq!(
            store.catalog().unwrap().aliases_for_link(renamed),
            ["Café", "marina"],
            "a browser-style URL rename keeps aliases",
        );

        store
            .apply(CatalogCommand::UpdateLinkImageBytes {
                original_url: renamed.to_string(),
                name: "Renamed".to_string(),
                url: renamed.to_string(),
                image_bytes: png_bytes(4, 4, [1, 2, 3, 255]),
            })
            .unwrap();
        assert_eq!(
            store.catalog().unwrap().aliases_for_link(renamed),
            ["Café", "marina"],
            "a browser-side icon update keeps aliases",
        );

        store
            .apply(CatalogCommand::UpdateLink {
                original_url: renamed.to_string(),
                name: "Renamed".to_string(),
                url: renamed.to_string(),
                icon_source: None,
                aliases: Some(alias_list(&["marina"])),
            })
            .unwrap();
        assert_eq!(
            store.catalog().unwrap().aliases_for_link(renamed),
            ["marina"],
        );

        store
            .apply(CatalogCommand::UpdateLinkWithoutIcon {
                original_url: renamed.to_string(),
                name: "Renamed again".to_string(),
                url: renamed.to_string(),
            })
            .unwrap();
        assert_eq!(
            store.catalog().unwrap().aliases_for_link(renamed),
            ["marina"],
            "an alias-free update never clears stored aliases",
        );

        store
            .apply(CatalogCommand::UpdateLink {
                original_url: renamed.to_string(),
                name: "Renamed again".to_string(),
                url: renamed.to_string(),
                icon_source: None,
                aliases: Some(Vec::new()),
            })
            .unwrap();
        assert!(store
            .catalog()
            .unwrap()
            .aliases_for_link(renamed)
            .is_empty());

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert!(catalog.aliases_for_link(renamed).is_empty());
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(catalog_path(reopened.root())).unwrap()).unwrap();
        assert!(
            raw["links"][0].get("aliases").is_none(),
            "cleared aliases leave no stored field",
        );
    }

    #[test]
    fn explicit_icon_imports_and_app_edits_commit_aliases_atomically() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let url = "https://example.com/a";

        store
            .apply(CatalogCommand::UpdateLinkIcon {
                original_url: "https://example.com/missing".to_string(),
                name: "Missing".to_string(),
                url: "https://example.com/missing".to_string(),
                icon_png: png_bytes(2, 2, [1, 1, 1, 255]),
                aliases: None,
            })
            .unwrap_err();

        store
            .apply(CatalogCommand::AddLinkIcon {
                name: "Uno".to_string(),
                url: url.to_string(),
                icon_png: png_bytes(3, 3, [2, 2, 2, 255]),
                aliases: alias_list(&["marina"]),
            })
            .unwrap();
        let after_add: serde_json::Value =
            serde_json::from_slice(&fs::read(catalog_path(&root)).unwrap()).unwrap();
        assert!(after_add["links"][0]["icon"].is_string());
        assert_eq!(after_add["links"][0]["aliases"][0], "marina");

        store
            .apply(CatalogCommand::UpdateLinkIcon {
                original_url: url.to_string(),
                name: "Uno".to_string(),
                url: url.to_string(),
                icon_png: png_bytes(4, 4, [3, 3, 3, 255]),
                aliases: Some(alias_list(&["marina", "puerto"])),
            })
            .unwrap();
        assert_eq!(
            store.catalog().unwrap().aliases_for_link(url),
            ["marina", "puerto"],
        );

        store
            .apply(CatalogCommand::SetAppAliases {
                desktop_id: "editor.desktop".to_string(),
                aliases: alias_list(&["navegador"]),
            })
            .unwrap();
        let app = &store.catalog().unwrap().apps[0];
        assert!(!app.pinned);
        assert!(app.icon.is_none());
        assert_eq!(app.aliases, ["navegador"]);

        store
            .apply(CatalogCommand::SetAppIconBytes {
                desktop_id: "editor.desktop".to_string(),
                icon_png: png_bytes(5, 5, [4, 4, 4, 255]),
                aliases: alias_list(&["navegador", "editor"]),
            })
            .unwrap();
        assert!(store
            .catalog()
            .unwrap()
            .icon_for_app("editor.desktop")
            .is_some());
        assert_eq!(
            store.catalog().unwrap().aliases_for_app("editor.desktop"),
            ["navegador", "editor"],
        );

        store
            .apply(CatalogCommand::SetAppPin {
                desktop_id: "editor.desktop".to_string(),
                pinned: true,
            })
            .unwrap();
        store
            .apply(CatalogCommand::SetAppPin {
                desktop_id: "editor.desktop".to_string(),
                pinned: false,
            })
            .unwrap();
        store
            .apply(CatalogCommand::RestoreAppDefault {
                desktop_id: "editor.desktop".to_string(),
            })
            .unwrap();
        assert_eq!(
            store.catalog().unwrap().aliases_for_app("editor.desktop"),
            ["navegador", "editor"],
            "pin and icon changes preserve aliases",
        );
        assert!(store
            .catalog()
            .unwrap()
            .icon_for_app("editor.desktop")
            .is_none());

        store
            .apply(CatalogCommand::SetAppAliases {
                desktop_id: "editor.desktop".to_string(),
                aliases: Vec::new(),
            })
            .unwrap();
        assert!(store.catalog().unwrap().apps.is_empty());

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert_eq!(catalog.aliases_for_link(url), ["marina", "puerto"]);
    }

    #[test]
    fn a_failed_alias_commit_preserves_prior_aliases_on_disk_and_in_memory() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let url = "https://example.com/a";
        store
            .apply(CatalogCommand::AddLink {
                name: "Uno".to_string(),
                url: url.to_string(),
                icon_source: None,
                aliases: alias_list(&["marina"]),
            })
            .unwrap();
        let before = fs::read(catalog_path(&root)).unwrap();

        let guard = RestorePermissions(root.clone());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(store
            .apply(CatalogCommand::UpdateLink {
                original_url: url.to_string(),
                name: "Uno".to_string(),
                url: url.to_string(),
                icon_source: None,
                aliases: Some(alias_list(&["changed"])),
            })
            .is_err());
        drop(guard);

        assert_eq!(fs::read(catalog_path(&root)).unwrap(), before);
        assert_eq!(store.catalog().unwrap().aliases_for_link(url), ["marina"]);

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert_eq!(catalog.aliases_for_link(url), ["marina"]);
    }

    #[test]
    fn a_legacy_catalog_loads_and_accepts_the_first_alias_writes() {
        let dir = TempDir::new();
        let root = dir.root();
        fs::create_dir_all(&root).unwrap();
        fs::write(
            catalog_path(&root),
            br#"{"version":1,"links":[{"name":"Uno","url":"https://example.com/a"}],"apps":[{"desktop_id":"editor.desktop","pinned":true}]}"#,
        )
        .unwrap();

        let mut store = CatalogStore::new(root.clone());
        let catalog = store.load().unwrap();
        assert!(catalog.aliases_for_link("https://example.com/a").is_empty());
        assert!(catalog.aliases_for_app("editor.desktop").is_empty());

        store
            .apply(CatalogCommand::UpdateLink {
                original_url: "https://example.com/a".to_string(),
                name: "Uno".to_string(),
                url: "https://example.com/a".to_string(),
                icon_source: None,
                aliases: Some(alias_list(&["marina"])),
            })
            .unwrap();
        store
            .apply(CatalogCommand::SetAppAliases {
                desktop_id: "editor.desktop".to_string(),
                aliases: alias_list(&["navegador"]),
            })
            .unwrap();

        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert_eq!(
            catalog.aliases_for_link("https://example.com/a"),
            ["marina"]
        );
        assert_eq!(catalog.aliases_for_app("editor.desktop"), ["navegador"]);
    }

    #[test]
    fn a_same_url_alias_edit_keeps_icon_discovery_eligible() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root);
        store.load().unwrap();
        let url = "https://example.com/a";
        let added = store
            .apply_with_discovery(add_link("Uno", url, None))
            .unwrap();
        assert_eq!(added.discovery.expect("initial ticket").url, url);

        let edited = store
            .apply_with_discovery(CatalogCommand::UpdateLink {
                original_url: url.to_string(),
                name: "Uno".to_string(),
                url: url.to_string(),
                icon_source: None,
                aliases: Some(alias_list(&["marina"])),
            })
            .unwrap();
        assert_eq!(
            edited.discovery.expect("alias edit keeps discovery").url,
            url,
        );
        assert_eq!(edited.catalog.aliases_for_link(url), ["marina"]);

        let cleared = store
            .apply_with_discovery(CatalogCommand::UpdateLink {
                original_url: url.to_string(),
                name: "Uno".to_string(),
                url: url.to_string(),
                icon_source: None,
                aliases: Some(Vec::new()),
            })
            .unwrap();
        assert_eq!(
            cleared
                .discovery
                .expect("clearing aliases keeps discovery")
                .url,
            url,
        );
        assert!(cleared.catalog.aliases_for_link(url).is_empty());
    }

    #[test]
    fn launch_counts_persist_across_url_edits_and_delete_readd_starts_empty() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();

        store
            .apply(CatalogCommand::RecordLinkLaunch {
                url: "https://example.com/missing".to_string(),
            })
            .expect("a missing saved link is a silent no-op");
        assert!(
            !catalog_path(&root).exists(),
            "a counter for a missing link never creates a link or a catalog write",
        );

        let original = "https://example.com/one?q=1#f";
        store
            .apply(CatalogCommand::AddLink {
                name: "Uno".to_string(),
                url: original.to_string(),
                icon_source: None,
                aliases: alias_list(&["marina"]),
            })
            .unwrap();
        store
            .apply(CatalogCommand::RecordLinkLaunch {
                url: original.to_string(),
            })
            .unwrap();
        store
            .apply(CatalogCommand::RecordLinkLaunch {
                url: original.to_string(),
            })
            .unwrap();
        store
            .apply(CatalogCommand::RecordAppLaunch {
                desktop_id: "editor.desktop".to_string(),
            })
            .unwrap();
        store
            .apply(CatalogCommand::RecordAppLaunch {
                desktop_id: "editor.desktop".to_string(),
            })
            .unwrap();
        store
            .apply(CatalogCommand::SetLaunchOrder {
                order: LaunchOrder::CurrentOrder,
            })
            .unwrap();

        let renamed = "https://example.com/renamed?q=2";
        store
            .apply(CatalogCommand::UpdateLinkWithoutIcon {
                original_url: original.to_string(),
                name: "Uno editado".to_string(),
                url: renamed.to_string(),
            })
            .unwrap();
        assert_eq!(store.catalog().unwrap().link_launch_count(renamed), 2);
        assert_eq!(
            store.catalog().unwrap().app_launch_count("editor.desktop"),
            2,
        );

        let mut reopened = CatalogStore::new(root.clone());
        let catalog = reopened.load().unwrap();
        assert_eq!(catalog.launch_order, LaunchOrder::CurrentOrder);
        assert_eq!(catalog.link_launch_count(renamed), 2);
        assert_eq!(catalog.app_launch_count("editor.desktop"), 2);
        assert_eq!(catalog.aliases_for_link(renamed), ["marina"]);

        store
            .apply(CatalogCommand::DeleteLink {
                url: renamed.to_string(),
            })
            .unwrap();
        store
            .apply(CatalogCommand::AddLinkWithoutIcon {
                name: "Nueva".to_string(),
                url: renamed.to_string(),
            })
            .unwrap();
        assert_eq!(
            store.catalog().unwrap().link_launch_count(renamed),
            0,
            "a re-added link starts without a total",
        );
    }

    #[test]
    fn order_and_reset_commit_through_the_writer_and_failures_preserve_prior_state() {
        let dir = TempDir::new();
        let root = dir.root();
        let mut store = CatalogStore::new(root.clone());
        store.load().unwrap();
        let url = "https://example.com/a";
        store
            .apply(CatalogCommand::AddLink {
                name: "Uno".to_string(),
                url: url.to_string(),
                icon_source: None,
                aliases: alias_list(&["marina"]),
            })
            .unwrap();
        for _ in 0..3 {
            store
                .apply(CatalogCommand::RecordLinkLaunch {
                    url: url.to_string(),
                })
                .unwrap();
        }
        store
            .apply(CatalogCommand::RecordAppLaunch {
                desktop_id: "editor.desktop".to_string(),
            })
            .unwrap();

        store
            .apply(CatalogCommand::SetLaunchOrder {
                order: LaunchOrder::CurrentOrder,
            })
            .unwrap();
        let before_reset = fs::read(catalog_path(&root)).unwrap();
        assert_eq!(store.catalog().unwrap().link_launch_count(url), 3);
        assert_eq!(
            store.catalog().unwrap().app_launch_count("editor.desktop"),
            1,
        );

        store.apply(CatalogCommand::ResetLaunchCounts).unwrap();
        let catalog = store.catalog().unwrap();
        assert_eq!(catalog.link_launch_count(url), 0);
        assert_eq!(catalog.app_launch_count("editor.desktop"), 0);
        assert_eq!(catalog.launch_order, LaunchOrder::CurrentOrder);
        assert_eq!(catalog.aliases_for_link(url), ["marina"]);
        assert!(catalog.links.iter().any(|link| link.url == url));

        let before_failure = fs::read(catalog_path(&root)).unwrap();
        let guard = RestorePermissions(root.clone());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(store
            .apply(CatalogCommand::SetLaunchOrder {
                order: LaunchOrder::MostOpened,
            })
            .is_err());
        assert!(store.apply(CatalogCommand::ResetLaunchCounts).is_err());
        drop(guard);

        assert_eq!(fs::read(catalog_path(&root)).unwrap(), before_failure);
        assert_eq!(
            store.catalog().unwrap().launch_order,
            LaunchOrder::CurrentOrder,
        );
        assert_ne!(before_reset, before_failure);
        let mut reopened = CatalogStore::new(root);
        let catalog = reopened.load().unwrap();
        assert_eq!(catalog.launch_order, LaunchOrder::CurrentOrder);
        assert_eq!(catalog.link_launch_count(url), 0);
        assert_eq!(catalog.aliases_for_link(url), ["marina"]);
    }

    #[test]
    fn worker_reports_discovery_and_silently_ignores_a_stale_attachment() {
        let dir = TempDir::new();
        let root = dir.root();
        let worker = CatalogWorker::spawn(root);
        assert!(matches!(
            worker.events.recv_timeout(Duration::from_secs(5)),
            Ok(CatalogEvent::Loaded(Ok(_))),
        ));

        let request = worker
            .submit(add_link("Uno", "https://example.com/a", None))
            .unwrap();
        let job = match worker.events.recv_timeout(Duration::from_secs(5)) {
            Ok(CatalogEvent::Committed {
                request: committed,
                discovery,
                ..
            }) => {
                assert_eq!(committed, request);
                discovery.expect("ticket")
            }
            other => panic!("unexpected event: {other:?}"),
        };

        worker
            .submit(attach(
                job.ticket.saturating_add(1),
                &job.url,
                png_bytes(2, 2, [1, 1, 1, 255]),
            ))
            .unwrap();
        match worker.events.recv_timeout(Duration::from_secs(5)) {
            Ok(CatalogEvent::DiscoveryIgnored { .. }) => {}
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
