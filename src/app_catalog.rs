//! GIO-backed inventory of installed applications.
//!
//! Discovery runs once per resident process and keeps desktop IDs, display
//! names, and icons in a bounded snapshot. Launch always performs a fresh
//! desktop-ID lookup and never routes through a shell.

use std::collections::{HashMap, HashSet};

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;
use gtk::glib::prelude::Cast;

use crate::results::{normalize, AppIdentity, Entry, SectionKind};

/// English message for a desktop ID that is unknown or not launchable.
const MISSING_APP: &str = "The selected app could not be found";

#[derive(Debug, Clone, PartialEq, Eq)]
struct AppRecord {
    desktop_id: String,
    display_name: String,
    startup_wm_class: Option<String>,
}

/// Snapshot of installed, menu-eligible desktop applications.
#[derive(Debug, Default)]
pub struct AppSnapshot {
    apps: Vec<AppRecord>,
    icons: HashMap<String, gio::Icon>,
}

impl AppSnapshot {
    /// Discovers installed applications that should appear in menus.
    pub fn discover() -> Self {
        let mut records = Vec::new();
        let mut icons = HashMap::new();

        for info in gio::AppInfo::all() {
            if !info.should_show() {
                continue;
            }
            let Some(id) = info.id() else {
                continue;
            };
            let desktop_id = id.to_string();
            let display_name = info.display_name().to_string();
            let startup_wm_class = info
                .downcast_ref::<gio::DesktopAppInfo>()
                .and_then(|desktop| desktop.startup_wm_class())
                .map(|class| class.to_string())
                .filter(|class| !class.trim().is_empty());
            if let Some(icon) = info.icon() {
                icons.entry(desktop_id.clone()).or_insert(icon);
            }
            records.push(AppRecord {
                desktop_id,
                display_name,
                startup_wm_class,
            });
        }

        Self::from_parts(records, icons)
    }

    fn from_parts(records: Vec<AppRecord>, icons: HashMap<String, gio::Icon>) -> Self {
        Self {
            apps: canonicalize(records),
            icons,
        }
    }

    /// Openable rows with only known positive open-window counts.
    pub fn entries_with_open_counts(&self, counts: &HashMap<String, usize>) -> Vec<Entry> {
        self.apps
            .iter()
            .map(|app| {
                Entry::new(
                    app.desktop_id.clone(),
                    app.display_name.clone(),
                    SectionKind::Openable,
                )
                .with_open_count(
                    counts
                        .get(&app.desktop_id)
                        .copied()
                        .filter(|count| *count > 0),
                )
            })
            .collect()
    }

    /// Association evidence for confidently identifying native windows.
    pub fn identities(&self) -> Vec<AppIdentity> {
        self.apps
            .iter()
            .map(|app| AppIdentity {
                desktop_id: app.desktop_id.clone(),
                startup_wm_class: app.startup_wm_class.clone(),
            })
            .collect()
    }

    pub fn icon_for(&self, desktop_id: &str) -> Option<&gio::Icon> {
        self.icons.get(desktop_id)
    }

    /// Launches the app behind a fresh desktop-ID lookup.
    pub fn launch(&self, desktop_id: &str) -> Result<(), String> {
        let app = lookup_app(desktop_id)?;
        app.launch(&[], None::<&gio::AppLaunchContext>)
            .map_err(|error| format_launch_error(&error))
    }
}

fn lookup_app(desktop_id: &str) -> Result<gio::DesktopAppInfo, String> {
    launchable_app(gio::DesktopAppInfo::new(desktop_id))
}

fn launchable_app(app: Option<gio::DesktopAppInfo>) -> Result<gio::DesktopAppInfo, String> {
    app.filter(|app| app.should_show())
        .ok_or_else(|| MISSING_APP.to_string())
}

fn format_launch_error(error: &glib::Error) -> String {
    format!("Couldn't open the app: {error}")
}

fn canonicalize(records: Vec<AppRecord>) -> Vec<AppRecord> {
    let mut apps: Vec<AppRecord> = records
        .into_iter()
        .filter(|record| {
            !record.desktop_id.trim().is_empty() && !record.display_name.trim().is_empty()
        })
        .collect();

    // Deterministic duplicate resolution: keep the lexicographically first
    // display name for one desktop ID regardless of discovery order.
    apps.sort_by_cached_key(|record| {
        (
            normalize(&record.display_name),
            record.display_name.clone(),
            record.desktop_id.clone(),
        )
    });
    let mut seen = HashSet::new();
    apps.retain(|record| seen.insert(record.desktop_id.clone()));

    apps.sort_by_cached_key(|record| (normalize(&record.display_name), record.desktop_id.clone()));
    apps
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use gtk::gio;
    use gtk::gio::prelude::*;
    use gtk::glib;

    use super::{
        canonicalize, format_launch_error, launchable_app, lookup_app, AppRecord, AppSnapshot,
        MISSING_APP,
    };
    use crate::results::SectionKind;

    fn record(desktop_id: &str, display_name: &str, startup_wm_class: Option<&str>) -> AppRecord {
        AppRecord {
            desktop_id: desktop_id.to_string(),
            display_name: display_name.to_string(),
            startup_wm_class: startup_wm_class.map(str::to_string),
        }
    }

    #[test]
    fn canonicalizes_order_deduplicates_and_drops_invalid_records() {
        let records = vec![
            record("z.desktop", "Zeta", None),
            record("a.desktop", "Alfa", Some("Alfa")),
            record("", "Sin identidad", None),
            record("ghost.desktop", "   ", None),
            record("a.desktop", "Alfa duplicada", None),
            record("m.desktop", "Mu", None),
        ];

        let apps = canonicalize(records);
        let ids: Vec<&str> = apps.iter().map(|app| app.desktop_id.as_str()).collect();
        assert_eq!(ids, vec!["a.desktop", "m.desktop", "z.desktop"]);
        assert_eq!(apps[0].display_name, "Alfa");
        assert_eq!(apps[0].startup_wm_class.as_deref(), Some("Alfa"));
    }

    #[test]
    fn snapshot_entries_are_openable_apps_with_stable_identity() {
        let snapshot = AppSnapshot::from_parts(
            vec![
                record("b.desktop", "Beta", None),
                record("a.desktop", "Alfa", Some("Alfa")),
            ],
            HashMap::new(),
        );

        let entries = snapshot.entries_with_open_counts(&HashMap::new());
        let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, vec!["a.desktop", "b.desktop"]);
        assert!(entries
            .iter()
            .all(|entry| entry.section == SectionKind::Openable));
        assert!(snapshot.icon_for("a.desktop").is_none());
    }

    #[test]
    fn identities_carry_unique_association_evidence() {
        let snapshot = AppSnapshot::from_parts(
            vec![
                record("a.desktop", "Alfa", Some("Alfa")),
                record("b.desktop", "Beta", None),
            ],
            HashMap::new(),
        );

        let identities = snapshot.identities();
        assert_eq!(
            identities
                .iter()
                .find(|identity| identity.desktop_id == "a.desktop")
                .and_then(|identity| identity.startup_wm_class.as_deref()),
            Some("Alfa"),
        );
        assert_eq!(
            identities
                .iter()
                .find(|identity| identity.desktop_id == "b.desktop")
                .and_then(|identity| identity.startup_wm_class.as_deref()),
            None,
        );
    }

    #[test]
    fn unknown_desktop_ids_use_the_english_missing_app_message() {
        let message = lookup_app("turbo-launcher.test.missing.desktop").unwrap_err();
        assert_eq!(message, MISSING_APP);
    }

    #[test]
    fn no_display_apps_are_not_launchable_and_use_the_missing_app_message() {
        let key_file = glib::KeyFile::new();
        key_file.set_string("Desktop Entry", "Type", "Application");
        key_file.set_string("Desktop Entry", "Name", "Hidden Test App");
        key_file.set_string("Desktop Entry", "Exec", "true");
        key_file.set_boolean("Desktop Entry", "NoDisplay", true);
        let hidden =
            gio::DesktopAppInfo::from_keyfile(&key_file).expect("undisplayable desktop entry");

        assert!(!hidden.should_show());
        let message = launchable_app(Some(hidden)).unwrap_err();
        assert_eq!(message, MISSING_APP);
    }

    #[test]
    fn launch_failures_keep_the_english_app_message() {
        let error = glib::Error::new(gio::IOErrorEnum::Failed, "boom");
        assert_eq!(format_launch_error(&error), "Couldn't open the app: boom");
    }

    #[test]
    fn app_rows_show_only_known_positive_open_counts() {
        let snapshot = AppSnapshot::from_parts(
            vec![
                record("a.desktop", "Alfa", Some("Alfa")),
                record("b.desktop", "Beta", None),
            ],
            HashMap::new(),
        );
        let counts = HashMap::from([("a.desktop".to_string(), 2)]);

        let entries = snapshot.entries_with_open_counts(&counts);
        assert_eq!(entries[0].open_count, Some(2));
        assert_eq!(entries[1].open_count, None);
        assert_eq!(
            snapshot.entries_with_open_counts(&HashMap::new())[0].open_count,
            None,
        );
    }
}
