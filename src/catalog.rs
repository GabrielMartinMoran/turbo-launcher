//! Versioned saved-link and app-override catalog.
//!
//! This module is the pure domain: URL identity, names, pins, icon
//! references, hidden search aliases, and searchable rows. Disk layout, image
//! validation, and atomic replacement live in `catalog_store` and `icons`;
//! GTK never enters here.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::results::{normalize, Entry, EntryAction, SectionKind};

/// Current catalog schema version.
pub const CATALOG_VERSION: u32 = 1;
/// Maximum number of characters in a saved-link name.
pub const MAX_LINK_NAME_CHARS: usize = 200;
/// Maximum number of bytes in a stored HTTP(S) URL.
pub const MAX_URL_BYTES: usize = 4096;
/// Maximum number of characters in a desktop ID.
pub const MAX_DESKTOP_ID_CHARS: usize = 255;
/// Maximum number of hidden search aliases stored per link or app.
pub const MAX_ALIAS_COUNT: usize = 20;
/// Maximum number of characters in one hidden search alias.
pub const MAX_ALIAS_CHARS: usize = 100;
const MAX_ICON_NAME_BYTES: usize = 128;

/// Stored order of unopened **To open** rows.
///
/// Match quality always comes first; this preference only breaks ties. Missing
/// in catalogs written before this setting existed and defaults to the
/// product default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LaunchOrder {
    #[default]
    MostOpened,
    CurrentOrder,
}

/// One sparse launcher-use total keyed by desktop ID.
///
/// This is stored apart from [`AppOverride`] so pin, icon, and alias edits
/// never erase accumulated use. Entries may exist for apps without an
/// override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppLaunchCount {
    pub desktop_id: String,
    pub launch_count: u64,
}

/// One deliberately saved web link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLink {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// True only for an icon the launcher discovered on the web.
    ///
    /// Missing in catalogs written before this marker existed, which
    /// conservatively makes those stored icons user-selected.
    #[serde(default, skip_serializing_if = "is_false")]
    pub icon_discovered: bool,
    /// Hidden search terms; never displayed as a title.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Accepted launcher openings of this exact saved URL.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub launch_count: u64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn is_most_opened(value: &LaunchOrder) -> bool {
    *value == LaunchOrder::MostOpened
}

/// Stored preference for one desktop application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppOverride {
    pub desktop_id: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Hidden search terms; never displayed as a title.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

/// One versioned per-user catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub version: u32,
    #[serde(default)]
    pub links: Vec<SavedLink>,
    #[serde(default)]
    pub apps: Vec<AppOverride>,
    /// Saved launcher-use totals keyed by desktop ID, independent of overrides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_launch_counts: Vec<AppLaunchCount>,
    /// Stored **To open** tie-break preference.
    #[serde(default, skip_serializing_if = "is_most_opened")]
    pub launch_order: LaunchOrder,
}

/// Why a catalog value or operation is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    EmptyName,
    NameTooLong,
    InvalidUrl(String),
    UrlTooLong,
    DuplicateLink,
    LinkNotFound,
    InvalidDesktopId,
    InvalidIconReference,
    AliasTooLong,
    TooManyAliases,
    InvalidAliases,
    ManualIcon,
    StaleDiscovery,
    UnsupportedVersion(u32),
    Unreadable,
    SaveFailed(String),
    Icon(String),
    Busy,
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyName => f.write_str("A saved link needs a name"),
            Self::NameTooLong => f.write_str("The saved link name is too long"),
            Self::InvalidUrl(_) => f.write_str("That web address isn't a valid HTTP or HTTPS link"),
            Self::UrlTooLong => f.write_str("That web address is too long"),
            Self::DuplicateLink => f.write_str("That link is already saved"),
            Self::LinkNotFound => f.write_str("That saved link was not found"),
            Self::InvalidDesktopId => f.write_str("That app can't be saved"),
            Self::InvalidIconReference => f.write_str("The saved icon path is invalid"),
            Self::AliasTooLong => f.write_str("A search alias is too long"),
            Self::TooManyAliases => {
                write!(f, "Add at most {MAX_ALIAS_COUNT} search aliases")
            }
            Self::InvalidAliases => f.write_str("The search aliases are invalid"),
            Self::ManualIcon => f.write_str("That icon was chosen by you"),
            Self::StaleDiscovery => f.write_str("That discovered icon is no longer current"),
            Self::UnsupportedVersion(version) => {
                write!(f, "The saved links file uses unsupported version {version}")
            }
            Self::Unreadable => f.write_str("The saved links file can't be read"),
            Self::SaveFailed(reason) => {
                write!(f, "The saved links file couldn't be saved: {reason}")
            }
            Self::Icon(reason) => f.write_str(reason),
            Self::Busy => f.write_str("The saved links worker is busy; try again"),
        }
    }
}

impl std::error::Error for CatalogError {}

impl Catalog {
    /// An empty, writable version-1 catalog.
    pub fn empty() -> Self {
        Self {
            version: CATALOG_VERSION,
            links: Vec::new(),
            apps: Vec::new(),
            app_launch_counts: Vec::new(),
            launch_order: LaunchOrder::MostOpened,
        }
    }

    /// Rejects a stored catalog that cannot be trusted without rewriting it.
    pub fn validate(&self) -> Result<(), CatalogError> {
        if self.version != CATALOG_VERSION {
            return Err(CatalogError::UnsupportedVersion(self.version));
        }

        let mut urls = HashSet::new();
        for link in &self.links {
            match clean_link_name(&link.name) {
                Ok(name) if name == link.name => {}
                _ => return Err(CatalogError::Unreadable),
            }
            let canonical = canonical_url(&link.url).map_err(|_| CatalogError::Unreadable)?;
            if canonical != link.url || !urls.insert(link.url.as_str()) {
                return Err(CatalogError::Unreadable);
            }
            if link
                .icon
                .as_deref()
                .is_some_and(|icon| !valid_icon_name(icon))
            {
                return Err(CatalogError::Unreadable);
            }
            if link.icon_discovered && link.icon.is_none() {
                return Err(CatalogError::Unreadable);
            }
            if !aliases_are_canonical(&link.aliases) {
                return Err(CatalogError::Unreadable);
            }
        }

        let mut desktop_ids = HashSet::new();
        for app in &self.apps {
            if !valid_desktop_id(&app.desktop_id) || !desktop_ids.insert(app.desktop_id.as_str()) {
                return Err(CatalogError::Unreadable);
            }
            if app
                .icon
                .as_deref()
                .is_some_and(|icon| !valid_icon_name(icon))
            {
                return Err(CatalogError::Unreadable);
            }
            if !aliases_are_canonical(&app.aliases) {
                return Err(CatalogError::Unreadable);
            }
            if !app.pinned && app.icon.is_none() && app.aliases.is_empty() {
                return Err(CatalogError::Unreadable);
            }
        }

        let mut counted_desktop_ids = HashSet::new();
        for count in &self.app_launch_counts {
            if !valid_desktop_id(&count.desktop_id)
                || !counted_desktop_ids.insert(count.desktop_id.as_str())
            {
                return Err(CatalogError::Unreadable);
            }
        }

        Ok(())
    }

    /// Adds a link or refuses a duplicate full-URL identity.
    pub fn insert_link(
        &mut self,
        name: &str,
        url: &str,
        icon: Option<String>,
    ) -> Result<(), CatalogError> {
        let name = clean_link_name(name)?;
        let url = canonical_url(url)?;
        if icon.as_deref().is_some_and(|icon| !valid_icon_name(icon)) {
            return Err(CatalogError::InvalidIconReference);
        }
        if self.links.iter().any(|link| link.url == url) {
            return Err(CatalogError::DuplicateLink);
        }
        self.links.push(SavedLink {
            name,
            url,
            icon,
            icon_discovered: false,
            aliases: Vec::new(),
            launch_count: 0,
        });
        Ok(())
    }

    /// Replaces or clears the hidden search aliases of a stored link.
    pub fn set_link_aliases(
        &mut self,
        url: &str,
        aliases: Vec<String>,
    ) -> Result<(), CatalogError> {
        if !aliases_are_canonical(&aliases) {
            return Err(CatalogError::InvalidAliases);
        }
        let link = self
            .links
            .iter_mut()
            .find(|link| link.url == url)
            .ok_or(CatalogError::LinkNotFound)?;
        link.aliases = aliases;
        Ok(())
    }

    #[cfg(test)]
    pub fn aliases_for_link(&self, url: &str) -> &[String] {
        self.links
            .iter()
            .find(|link| link.url == url)
            .map(|link| link.aliases.as_slice())
            .unwrap_or(&[])
    }

    /// Replaces or clears the hidden search aliases of an app override.
    ///
    /// An alias-only override is valid; it is pruned once pin, icon, and
    /// aliases are all absent.
    pub fn set_app_aliases(
        &mut self,
        desktop_id: &str,
        aliases: Vec<String>,
    ) -> Result<(), CatalogError> {
        if !valid_desktop_id(desktop_id) {
            return Err(CatalogError::InvalidDesktopId);
        }
        if !aliases_are_canonical(&aliases) {
            return Err(CatalogError::InvalidAliases);
        }
        let Some(index) = self
            .apps
            .iter()
            .position(|app| app.desktop_id == desktop_id)
        else {
            if !aliases.is_empty() {
                self.apps.push(AppOverride {
                    desktop_id: desktop_id.to_string(),
                    pinned: false,
                    icon: None,
                    aliases,
                });
            }
            return Ok(());
        };

        self.apps[index].aliases = aliases;
        if !self.apps[index].pinned
            && self.apps[index].icon.is_none()
            && self.apps[index].aliases.is_empty()
        {
            self.apps.remove(index);
        }
        Ok(())
    }

    pub fn aliases_for_app(&self, desktop_id: &str) -> &[String] {
        self.apps
            .iter()
            .find(|app| app.desktop_id == desktop_id)
            .map(|app| app.aliases.as_slice())
            .unwrap_or(&[])
    }

    /// Accepted launcher openings of one exact saved URL.
    #[cfg(test)]
    pub fn link_launch_count(&self, url: &str) -> u64 {
        self.links
            .iter()
            .find(|link| link.url == url)
            .map(|link| link.launch_count)
            .unwrap_or(0)
    }

    /// Accepted launcher openings of one desktop ID.
    pub fn app_launch_count(&self, desktop_id: &str) -> u64 {
        self.app_launch_counts
            .iter()
            .find(|count| count.desktop_id == desktop_id)
            .map(|count| count.launch_count)
            .unwrap_or(0)
    }

    /// Adds one accepted opening to an existing saved link.
    ///
    /// A missing link is a no-op: counter updates never create links. Totals
    /// saturate instead of wrapping.
    pub fn record_link_launch(&mut self, url: &str) -> bool {
        let Some(link) = self.links.iter_mut().find(|link| link.url == url) else {
            return false;
        };
        link.launch_count = link.launch_count.saturating_add(1);
        true
    }

    /// Adds one accepted opening to the sparse app aggregate.
    pub fn record_app_launch(&mut self, desktop_id: &str) -> Result<(), CatalogError> {
        if !valid_desktop_id(desktop_id) {
            return Err(CatalogError::InvalidDesktopId);
        }
        if let Some(count) = self
            .app_launch_counts
            .iter_mut()
            .find(|count| count.desktop_id == desktop_id)
        {
            count.launch_count = count.launch_count.saturating_add(1);
        } else {
            self.app_launch_counts.push(AppLaunchCount {
                desktop_id: desktop_id.to_string(),
                launch_count: 1,
            });
        }
        Ok(())
    }

    /// Clears launch totals only; links, aliases, icons, pins, and order stay.
    pub fn reset_launch_counts(&mut self) {
        for link in &mut self.links {
            link.launch_count = 0;
        }
        self.app_launch_counts.clear();
    }

    pub fn set_launch_order(&mut self, order: LaunchOrder) {
        self.launch_order = order;
    }

    /// True when the link currently has no icon or one the launcher found.
    pub fn link_discovery_eligible(&self, url: &str) -> bool {
        self.links
            .iter()
            .find(|link| link.url == url)
            .is_some_and(|link| link.icon.is_none() || link.icon_discovered)
    }

    /// Stores a discovered icon without disturbing the saved identity.
    pub fn attach_discovered_icon(&mut self, url: &str, icon: String) -> Result<(), CatalogError> {
        if !valid_icon_name(&icon) {
            return Err(CatalogError::InvalidIconReference);
        }
        let link = self
            .links
            .iter_mut()
            .find(|link| link.url == url)
            .ok_or(CatalogError::LinkNotFound)?;
        if link.icon.is_some() && !link.icon_discovered {
            return Err(CatalogError::ManualIcon);
        }
        link.icon = Some(icon);
        link.icon_discovered = true;
        Ok(())
    }

    /// Replaces the displayed name and URL of an existing saved link.
    pub fn update_link(
        &mut self,
        original_url: &str,
        name: &str,
        url: &str,
    ) -> Result<(), CatalogError> {
        let index = self
            .links
            .iter()
            .position(|link| link.url == original_url)
            .ok_or(CatalogError::LinkNotFound)?;
        let name = clean_link_name(name)?;
        let url = canonical_url(url)?;
        if self
            .links
            .iter()
            .enumerate()
            .any(|(candidate, link)| candidate != index && link.url == url)
        {
            return Err(CatalogError::DuplicateLink);
        }
        self.links[index].name = name;
        self.links[index].url = url;
        Ok(())
    }

    /// Removes a saved link and returns its previous icon reference.
    pub fn remove_link(&mut self, url: &str) -> Result<Option<String>, CatalogError> {
        let index = self
            .links
            .iter()
            .position(|link| link.url == url)
            .ok_or(CatalogError::LinkNotFound)?;
        Ok(self.links.remove(index).icon)
    }

    /// Stores a pin keyed by desktop ID; unpinning prunes an empty override.
    pub fn set_app_pin(&mut self, desktop_id: &str, pinned: bool) -> Result<(), CatalogError> {
        if !valid_desktop_id(desktop_id) {
            return Err(CatalogError::InvalidDesktopId);
        }
        let Some(index) = self
            .apps
            .iter()
            .position(|app| app.desktop_id == desktop_id)
        else {
            if pinned {
                self.apps.push(AppOverride {
                    desktop_id: desktop_id.to_string(),
                    pinned: true,
                    icon: None,
                    aliases: Vec::new(),
                });
            }
            return Ok(());
        };

        self.apps[index].pinned = pinned;
        if !pinned && self.apps[index].icon.is_none() && self.apps[index].aliases.is_empty() {
            self.apps.remove(index);
        }
        Ok(())
    }

    /// Replaces or clears an app icon override and returns the previous one.
    pub fn set_app_icon(
        &mut self,
        desktop_id: &str,
        icon: Option<String>,
    ) -> Result<Option<String>, CatalogError> {
        if !valid_desktop_id(desktop_id) {
            return Err(CatalogError::InvalidDesktopId);
        }
        if icon.as_deref().is_some_and(|name| !valid_icon_name(name)) {
            return Err(CatalogError::InvalidIconReference);
        }

        let Some(index) = self
            .apps
            .iter()
            .position(|app| app.desktop_id == desktop_id)
        else {
            if let Some(icon) = icon {
                self.apps.push(AppOverride {
                    desktop_id: desktop_id.to_string(),
                    pinned: false,
                    icon: Some(icon),
                    aliases: Vec::new(),
                });
            }
            return Ok(None);
        };

        let previous = std::mem::replace(&mut self.apps[index].icon, icon);
        if self.apps[index].icon.is_none()
            && !self.apps[index].pinned
            && self.apps[index].aliases.is_empty()
        {
            self.apps.remove(index);
        }
        Ok(previous)
    }

    /// Icon files referenced by at least one link or app override.
    pub fn icon_references(&self) -> HashSet<String> {
        self.links
            .iter()
            .filter_map(|link| link.icon.clone())
            .chain(self.apps.iter().filter_map(|app| app.icon.clone()))
            .collect()
    }

    pub fn icon_for_link(&self, url: &str) -> Option<&str> {
        self.links
            .iter()
            .find(|link| link.url == url)
            .and_then(|link| link.icon.as_deref())
    }

    pub fn icon_for_app(&self, desktop_id: &str) -> Option<&str> {
        self.apps
            .iter()
            .find(|app| app.desktop_id == desktop_id)
            .and_then(|app| app.icon.as_deref())
    }

    pub fn is_pinned(&self, desktop_id: &str) -> bool {
        self.apps
            .iter()
            .find(|app| app.desktop_id == desktop_id)
            .is_some_and(|app| app.pinned)
    }

    /// Openable rows for saved links, in catalog order.
    pub fn link_entries(&self) -> Vec<Entry> {
        self.links
            .iter()
            .map(|link| {
                let domain = display_domain(&link.url);
                let mut keywords = vec![domain.clone()];
                keywords.extend(link.aliases.iter().cloned());
                keywords.sort();
                keywords.dedup();
                Entry::new(
                    format!("link:{}", link.url),
                    link.name.clone(),
                    SectionKind::Openable,
                )
                .with_action(EntryAction::OpenUrl(link.url.clone()))
                .with_detail(domain)
                .with_keywords(keywords)
                .with_launch_count(link.launch_count)
            })
            .collect()
    }

    /// Adds stored pin markers, launch totals, and hidden app aliases without
    /// changing row order or section priority. App rows use their ID as
    /// identity; native window rows inherit only through a known owner.
    pub fn decorate_app_entries(&self, entries: &mut [Entry]) {
        for entry in entries {
            let desktop_id = entry.owner.as_deref().unwrap_or(entry.id.as_str());
            entry.pinned = self.is_pinned(desktop_id);
            entry.launch_count = self.app_launch_count(desktop_id);
            if let Some(app) = self.apps.iter().find(|app| app.desktop_id == desktop_id) {
                for alias in &app.aliases {
                    if !entry.keywords.contains(alias) {
                        entry.keywords.push(alias.clone());
                    }
                }
            }
        }
    }
}

fn valid_desktop_id(desktop_id: &str) -> bool {
    !desktop_id.trim().is_empty()
        && desktop_id.len() <= MAX_DESKTOP_ID_CHARS
        && desktop_id.trim() == desktop_id
        && !desktop_id.chars().any(char::is_control)
}

/// Canonical full HTTP(S) identity including query and fragment.
pub fn canonical_url(input: &str) -> Result<String, CatalogError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CatalogError::InvalidUrl(String::new()));
    }
    if trimmed.len() > MAX_URL_BYTES {
        return Err(CatalogError::UrlTooLong);
    }
    let parsed =
        Url::parse(trimmed).map_err(|error| CatalogError::InvalidUrl(error.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(CatalogError::InvalidUrl(parsed.scheme().to_string()));
    }
    Ok(parsed.to_string())
}

/// Trims one multiline aliases field, drops blank and punctuation-only lines,
/// and deduplicates by the case/accent-insensitive match normalization while
/// keeping the first retained spelling.
pub fn clean_aliases(input: &str) -> Result<Vec<String>, CatalogError> {
    let mut seen = HashSet::new();
    let mut aliases = Vec::new();
    for line in input.lines() {
        let alias = line.trim();
        if alias.is_empty() {
            continue;
        }
        if alias.chars().count() > MAX_ALIAS_CHARS {
            return Err(CatalogError::AliasTooLong);
        }
        let key = normalize(alias);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        aliases.push(alias.to_string());
    }
    if aliases.len() > MAX_ALIAS_COUNT {
        return Err(CatalogError::TooManyAliases);
    }
    Ok(aliases)
}

/// True when a stored list is exactly what [`clean_aliases`] would produce.
fn aliases_are_canonical(aliases: &[String]) -> bool {
    clean_aliases(&aliases.join("\n")).is_ok_and(|cleaned| cleaned == aliases)
}

/// Trimmed, bounded display name for a saved link.
pub fn clean_link_name(input: &str) -> Result<String, CatalogError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CatalogError::EmptyName);
    }
    if trimmed.chars().count() > MAX_LINK_NAME_CHARS {
        return Err(CatalogError::NameTooLong);
    }
    Ok(trimmed.to_string())
}

/// Safe relative PNG asset name; never a path.
pub fn valid_icon_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_ICON_NAME_BYTES
        && name.ends_with(".png")
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

/// Normalized domain shown beside a saved link and used as a search alias.
pub fn display_domain(url: &str) -> String {
    let Ok(parsed) = Url::parse(url) else {
        return url.trim().to_string();
    };
    match (parsed.host_str(), parsed.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => url.trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::{EntryAction, WindowTarget};

    fn link(name: &str, url: &str) -> SavedLink {
        SavedLink {
            name: name.to_string(),
            url: url.to_string(),
            icon: None,
            icon_discovered: false,
            aliases: Vec::new(),
            launch_count: 0,
        }
    }

    #[test]
    fn canonicalizes_full_http_urls_and_rejects_other_destinations() {
        assert_eq!(
            canonical_url(" HTTPS://Example.COM/Path?q=1#Frag ").unwrap(),
            "https://example.com/Path?q=1#Frag",
        );
        assert_eq!(
            canonical_url("https://example.com/a?q=1").unwrap(),
            "https://example.com/a?q=1",
        );
        assert_ne!(
            canonical_url("https://example.com/a?q=1#one").unwrap(),
            canonical_url("https://example.com/a?q=1#two").unwrap(),
        );
        assert_ne!(
            canonical_url("https://example.com/a?q=1").unwrap(),
            canonical_url("https://example.com/a?q=2").unwrap(),
        );

        for bad in [
            "example.com",
            "file:///tmp/a.png",
            "javascript:alert(1)",
            "https://",
            "ftp://example.com/a",
            "  ",
        ] {
            assert!(canonical_url(bad).is_err(), "input: {bad}");
        }

        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_BYTES));
        assert_eq!(canonical_url(&long), Err(CatalogError::UrlTooLong));
    }

    #[test]
    fn validates_names_icon_references_and_app_ids() {
        assert_eq!(clean_link_name("  Café  ").unwrap(), "Café");
        assert_eq!(clean_link_name("   "), Err(CatalogError::EmptyName));
        assert_eq!(
            clean_link_name(&"a".repeat(MAX_LINK_NAME_CHARS + 1)),
            Err(CatalogError::NameTooLong),
        );

        assert!(valid_icon_name("icon-0123abcd.png"));
        for bad in [
            "",
            "../escape.png",
            "/absolute.png",
            "x.jpg",
            "a/b.png",
            ".",
        ] {
            assert!(!valid_icon_name(bad), "name: {bad}");
        }

        let mut catalog = Catalog::empty();
        assert!(catalog.set_app_pin("firefox.desktop", true).is_ok());
        assert_eq!(
            catalog.set_app_pin("   ", true),
            Err(CatalogError::InvalidDesktopId),
        );
        assert_eq!(
            catalog.set_app_pin(&"a".repeat(MAX_DESKTOP_ID_CHARS + 1), true),
            Err(CatalogError::InvalidDesktopId),
        );
    }

    #[test]
    fn link_crud_keeps_original_order_and_rejects_duplicate_identity() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Uno", "https://example.com/one", None)
            .unwrap();
        catalog
            .insert_link("Dos", "https://example.com/two", None)
            .unwrap();
        assert_eq!(
            catalog
                .links
                .iter()
                .map(|link| link.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Uno", "Dos"],
        );
        assert_eq!(
            catalog.insert_link("otra", "https://EXAMPLE.com/one", None),
            Err(CatalogError::DuplicateLink),
        );

        catalog
            .update_link(
                "https://example.com/one",
                "Uno editado",
                "https://example.com/uno?x=1#f",
            )
            .unwrap();
        assert_eq!(catalog.links[0].name, "Uno editado");
        assert_eq!(catalog.links[0].url, "https://example.com/uno?x=1#f");

        assert_eq!(
            catalog.remove_link("https://example.com/two").unwrap(),
            None
        );
        assert_eq!(catalog.links.len(), 1);
        assert_eq!(
            catalog.remove_link("https://example.com/missing"),
            Err(CatalogError::LinkNotFound),
        );
    }

    #[test]
    fn catalog_validation_rejects_future_versions_and_broken_entries() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Uno", "https://example.com/a", None)
            .unwrap();
        assert_eq!(catalog.validate(), Ok(()));

        let mut future = catalog.clone();
        future.version = CATALOG_VERSION + 1;
        assert_eq!(
            future.validate(),
            Err(CatalogError::UnsupportedVersion(CATALOG_VERSION + 1)),
        );

        let mut duplicate = catalog.clone();
        duplicate.links.push(link("Otra", "https://example.com/a"));
        assert_eq!(duplicate.validate(), Err(CatalogError::Unreadable));

        let mut unsafe_icon = catalog.clone();
        unsafe_icon.links[0].icon = Some("../escape.png".to_string());
        assert_eq!(unsafe_icon.validate(), Err(CatalogError::Unreadable));

        let mut noncanonical = catalog.clone();
        noncanonical.links[0].url = "HTTPS://EXAMPLE.COM/a".to_string();
        assert_eq!(noncanonical.validate(), Err(CatalogError::Unreadable));
    }

    #[test]
    fn links_become_openable_rows_with_domain_search_aliases() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link(
                "Café del Puerto",
                "https://Example.com:8443/Path?q=1#Frag",
                Some("icon-a.png".to_string()),
            )
            .unwrap();

        let entries = catalog.link_entries();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.label, "Café del Puerto");
        assert_eq!(entry.section, SectionKind::Openable);
        assert_eq!(entry.detail.as_deref(), Some("example.com:8443"));
        assert!(entry.keywords.contains(&"example.com:8443".to_string()));
        match &entry.action {
            EntryAction::OpenUrl(url) => {
                assert_eq!(url, "https://example.com:8443/Path?q=1#Frag")
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            catalog.icon_for_link("https://example.com:8443/Path?q=1#Frag"),
            Some("icon-a.png"),
        );
    }

    #[test]
    fn pins_and_icons_are_keyed_by_desktop_id_without_reordering() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Uno", "https://example.com/a", None)
            .unwrap();
        catalog.set_app_pin("editor.desktop", true).unwrap();
        catalog
            .set_app_icon("editor.desktop", Some("icon-app.png".to_string()))
            .unwrap();

        let mut entries = vec![
            Entry::new("editor.desktop", "Editor", SectionKind::Openable),
            Entry::new("other.desktop", "Other", SectionKind::Openable),
            Entry::new("window:1", "Editor window", SectionKind::OpenWindows).with_action(
                EntryAction::ActivateWindow(WindowTarget {
                    xid: 1,
                    wm_instance: "editor".to_string(),
                    wm_class: "Editor".to_string(),
                }),
            ),
        ];
        entries[2].owner = Some("editor.desktop".to_string());

        catalog.decorate_app_entries(&mut entries);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["editor.desktop", "other.desktop", "window:1"],
        );
        assert!(entries[0].pinned);
        assert!(!entries[1].pinned);
        assert!(entries[2].pinned);
        assert_eq!(catalog.icon_for_app("editor.desktop"), Some("icon-app.png"),);

        assert_eq!(
            catalog
                .set_app_icon("editor.desktop", None)
                .unwrap()
                .as_deref(),
            Some("icon-app.png"),
        );
        assert!(
            catalog.is_pinned("editor.desktop"),
            "restoring the default icon keeps the pin",
        );
        catalog.set_app_pin("editor.desktop", false).unwrap();
        assert!(
            catalog.apps.is_empty(),
            "unpinned app without an icon override is pruned",
        );
    }

    #[test]
    fn icon_references_cover_links_and_apps() {
        let mut catalog = Catalog::empty();
        catalog.links.push(SavedLink {
            name: "Uno".to_string(),
            url: "https://example.com/a".to_string(),
            icon: Some("icon-a.png".to_string()),
            icon_discovered: false,
            aliases: Vec::new(),
            launch_count: 0,
        });
        catalog.apps.push(AppOverride {
            desktop_id: "editor.desktop".to_string(),
            pinned: true,
            icon: Some("icon-b.png".to_string()),
            aliases: Vec::new(),
        });

        let references = catalog.icon_references();
        assert!(references.contains("icon-a.png"));
        assert!(references.contains("icon-b.png"));
    }

    #[test]
    fn old_unmarked_icons_load_as_manual_and_marked_icons_round_trip() {
        let unmarked: Catalog = serde_json::from_str(
            r#"{"version":1,"links":[{"name":"Uno","url":"https://example.com/a","icon":"icon-a.png"}]}"#,
        )
        .expect("old catalog");
        assert!(!unmarked.links[0].icon_discovered);
        assert!(!unmarked.link_discovery_eligible("https://example.com/a"));

        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Uno", "https://example.com/a", None)
            .expect("insert");
        assert!(catalog.link_discovery_eligible("https://example.com/a"));
        catalog
            .attach_discovered_icon("https://example.com/a", "icon-web.png".to_string())
            .expect("attach");
        assert!(catalog.links[0].icon_discovered);
        assert!(catalog.link_discovery_eligible("https://example.com/a"));

        let json = serde_json::to_value(&catalog).expect("serialize");
        assert_eq!(json["links"][0]["icon_discovered"], true);
        let reloaded: Catalog = serde_json::from_value(json).expect("reload");
        assert!(reloaded.links[0].icon_discovered);
    }

    #[test]
    fn manual_icons_are_never_replaced_by_a_discovery_attach() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link(
                "Uno",
                "https://example.com/a",
                Some("icon-mine.png".to_string()),
            )
            .expect("insert");
        assert!(!catalog.link_discovery_eligible("https://example.com/a"));
        assert_eq!(
            catalog.attach_discovered_icon("https://example.com/a", "icon-web.png".to_string()),
            Err(CatalogError::ManualIcon),
        );
        assert_eq!(catalog.links[0].icon.as_deref(), Some("icon-mine.png"));
        assert_eq!(
            catalog
                .attach_discovered_icon("https://example.com/missing", "icon-web.png".to_string()),
            Err(CatalogError::LinkNotFound),
        );
    }

    #[test]
    fn validation_refuses_a_discovered_marker_without_an_icon() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Uno", "https://example.com/a", None)
            .expect("insert");
        catalog.links[0].icon_discovered = true;
        assert_eq!(catalog.validate(), Err(CatalogError::Unreadable));
    }

    #[test]
    fn alias_text_is_trimmed_and_deduplicated_by_match_normalization() {
        assert_eq!(
            clean_aliases("  Café  \npuerto\n\n CAFE \n---\nPuerto\n  Terminal  ").unwrap(),
            vec!["Café", "puerto", "Terminal"],
        );
        assert_eq!(clean_aliases(" \n \n").unwrap(), Vec::<String>::new());
        assert_eq!(
            clean_aliases(&"a".repeat(MAX_ALIAS_CHARS + 1)),
            Err(CatalogError::AliasTooLong),
        );
        let many = (0..=MAX_ALIAS_COUNT)
            .map(|index| format!("alias {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(clean_aliases(&many), Err(CatalogError::TooManyAliases));
    }

    #[test]
    fn link_aliases_survive_identity_and_icon_updates_and_clear_on_request() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Uno", "https://example.com/a", None)
            .unwrap();
        catalog
            .set_link_aliases(
                "https://example.com/a",
                vec!["cafe".to_string(), "puerto".to_string()],
            )
            .unwrap();
        assert_eq!(
            catalog.aliases_for_link("https://example.com/a"),
            ["cafe", "puerto"],
        );

        catalog
            .update_link(
                "https://example.com/a",
                "Dos",
                "https://example.com/b?q=1#f",
            )
            .unwrap();
        assert_eq!(
            catalog.aliases_for_link("https://example.com/b?q=1#f"),
            ["cafe", "puerto"],
        );
        catalog
            .attach_discovered_icon("https://example.com/b?q=1#f", "icon-web.png".to_string())
            .unwrap();
        assert_eq!(
            catalog.aliases_for_link("https://example.com/b?q=1#f"),
            ["cafe", "puerto"],
        );

        assert_eq!(
            catalog.set_link_aliases(
                "https://example.com/b?q=1#f",
                vec!["  padded  ".to_string()],
            ),
            Err(CatalogError::InvalidAliases),
        );
        assert_eq!(
            catalog.set_link_aliases("https://example.com/missing", Vec::new()),
            Err(CatalogError::LinkNotFound),
        );

        catalog
            .set_link_aliases("https://example.com/b?q=1#f", Vec::new())
            .unwrap();
        assert!(catalog
            .aliases_for_link("https://example.com/b?q=1#f")
            .is_empty());

        catalog
            .set_link_aliases("https://example.com/b?q=1#f", vec!["kept".to_string()])
            .unwrap();
        catalog.remove_link("https://example.com/b?q=1#f").unwrap();
        catalog
            .insert_link("Nueva", "https://example.com/b?q=1#f", None)
            .unwrap();
        assert!(
            catalog
                .aliases_for_link("https://example.com/b?q=1#f")
                .is_empty(),
            "a re-saved link starts without aliases",
        );
    }

    #[test]
    fn alias_only_app_overrides_are_valid_and_pruned_only_when_fully_empty() {
        let mut catalog = Catalog::empty();
        catalog
            .set_app_aliases("editor.desktop", vec!["navegador".to_string()])
            .unwrap();
        assert_eq!(catalog.apps.len(), 1);
        assert!(!catalog.apps[0].pinned);
        assert!(catalog.apps[0].icon.is_none());
        assert_eq!(catalog.validate(), Ok(()));

        catalog.set_app_pin("editor.desktop", true).unwrap();
        catalog.set_app_pin("editor.desktop", false).unwrap();
        assert_eq!(
            catalog.apps.len(),
            1,
            "aliases keep an unpinned override alive",
        );

        catalog
            .set_app_icon("editor.desktop", Some("icon-app.png".to_string()))
            .unwrap();
        catalog.set_app_icon("editor.desktop", None).unwrap();
        assert_eq!(catalog.aliases_for_app("editor.desktop"), ["navegador"]);

        catalog
            .set_app_aliases("editor.desktop", Vec::new())
            .unwrap();
        assert!(
            catalog.apps.is_empty(),
            "an override without pin, icon, or aliases is pruned",
        );
    }

    #[test]
    fn legacy_catalogs_load_with_empty_aliases_and_alias_free_records_stay_unchanged() {
        let old: Catalog = serde_json::from_str(
            r#"{"version":1,"links":[{"name":"Uno","url":"https://example.com/a"}],"apps":[{"desktop_id":"editor.desktop","pinned":true}]}"#,
        )
        .expect("legacy catalog");
        assert!(old.links[0].aliases.is_empty());
        assert!(old.apps[0].aliases.is_empty());
        assert_eq!(old.validate(), Ok(()));

        let json = serde_json::to_value(&old).expect("serialize");
        assert!(json["links"][0].get("aliases").is_none());
        assert!(json["apps"][0].get("aliases").is_none());
    }

    #[test]
    fn app_aliases_decorate_the_app_row_and_only_owned_window_rows() {
        let mut catalog = Catalog::empty();
        catalog
            .set_app_aliases("editor.desktop", vec!["navegador".to_string()])
            .unwrap();
        let mut entries = vec![
            Entry::new("editor.desktop", "Editor", SectionKind::Openable),
            Entry::new("other.desktop", "Other", SectionKind::Openable),
            Entry::new("window:1", "Editor document", SectionKind::OpenWindows),
            Entry::new("window:2", "Editor float", SectionKind::OpenWindows),
        ];
        entries[2].owner = Some("editor.desktop".to_string());

        catalog.decorate_app_entries(&mut entries);
        assert!(entries[0].keywords.contains(&"navegador".to_string()));
        assert!(!entries[1]
            .keywords
            .iter()
            .any(|keyword| keyword == "navegador"));
        assert!(entries[2].keywords.contains(&"navegador".to_string()));
        assert!(
            entries[3].keywords.is_empty(),
            "unknown ownership never inherits app aliases",
        );
        assert_eq!(entries[0].label, "Editor");
    }

    #[test]
    fn link_rows_expose_aliases_as_hidden_keywords_with_the_usual_title() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Café del Puerto", "https://example.com/a", None)
            .unwrap();
        catalog
            .set_link_aliases(
                "https://example.com/a",
                vec!["marina".to_string(), "puerto".to_string()],
            )
            .unwrap();

        let entries = catalog.link_entries();
        let entry = &entries[0];
        assert_eq!(entry.label, "Café del Puerto");
        assert_eq!(entry.detail.as_deref(), Some("example.com"));
        assert!(entry.keywords.contains(&"example.com".to_string()));
        assert!(entry.keywords.contains(&"marina".to_string()));
        assert!(entry.keywords.contains(&"puerto".to_string()));
    }

    #[test]
    fn validation_refuses_noncanonical_aliases() {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Uno", "https://example.com/a", None)
            .unwrap();
        catalog.links[0].aliases = vec!["  padded  ".to_string()];
        assert_eq!(catalog.validate(), Err(CatalogError::Unreadable));
        catalog.links[0].aliases = vec!["same".to_string(), " SAME ".to_string()];
        assert_eq!(catalog.validate(), Err(CatalogError::Unreadable));
    }

    #[test]
    fn legacy_catalogs_default_launch_totals_and_most_opened_order() {
        let old: Catalog = serde_json::from_str(
            r#"{"version":1,"links":[{"name":"Uno","url":"https://example.com/a"}],"apps":[{"desktop_id":"editor.desktop","pinned":true}]}"#,
        )
        .expect("legacy catalog");
        assert_eq!(old.launch_order, LaunchOrder::MostOpened);
        assert_eq!(old.links[0].launch_count, 0);
        assert!(old.app_launch_counts.is_empty());
        assert_eq!(old.validate(), Ok(()));

        let json = serde_json::to_value(&old).expect("serialize");
        assert!(json.get("launch_order").is_none());
        assert!(json["links"][0].get("launch_count").is_none());
        assert!(json.get("app_launch_counts").is_none());
    }

    #[test]
    fn launch_totals_are_saturating_and_track_saved_identity_and_app_aggregates() {
        let mut catalog = Catalog::empty();
        let url = "https://example.com/a";
        catalog.insert_link("Uno", url, None).unwrap();
        assert!(catalog.record_link_launch(url));
        assert!(catalog.record_link_launch(url));
        assert_eq!(catalog.link_launch_count(url), 2);

        catalog
            .update_link(url, "Uno editado", "https://example.com/b?q=1#f")
            .unwrap();
        assert_eq!(
            catalog.link_launch_count("https://example.com/b?q=1#f"),
            2,
            "a URL edit preserves the total",
        );
        assert_eq!(
            catalog.link_launch_count(url),
            0,
            "the old identity no longer has a total",
        );

        catalog
            .record_app_launch("editor.desktop")
            .expect("app launch");
        catalog
            .record_app_launch("editor.desktop")
            .expect("app launch");
        assert_eq!(catalog.app_launch_count("editor.desktop"), 2);
        catalog.set_app_pin("editor.desktop", true).unwrap();
        catalog.set_app_pin("editor.desktop", false).unwrap();
        catalog
            .set_app_aliases("editor.desktop", vec!["navegador".to_string()])
            .unwrap();
        catalog
            .set_app_aliases("editor.desktop", Vec::new())
            .unwrap();
        assert!(catalog.apps.is_empty(), "the override is pruned");
        assert_eq!(
            catalog.app_launch_count("editor.desktop"),
            2,
            "launch use is stored apart from pin, icon, and alias overrides",
        );

        catalog.links[0].launch_count = u64::MAX;
        assert!(catalog.record_link_launch("https://example.com/b?q=1#f"));
        assert_eq!(
            catalog.link_launch_count("https://example.com/b?q=1#f"),
            u64::MAX,
            "link totals saturate",
        );
        if let Some(count) = catalog
            .app_launch_counts
            .iter_mut()
            .find(|count| count.desktop_id == "editor.desktop")
        {
            count.launch_count = u64::MAX;
        }
        catalog
            .record_app_launch("editor.desktop")
            .expect("app launch");
        assert_eq!(catalog.app_launch_count("editor.desktop"), u64::MAX);

        catalog
            .set_link_aliases("https://example.com/b?q=1#f", vec!["marina".to_string()])
            .expect("aliases");
        catalog.launch_order = LaunchOrder::CurrentOrder;
        catalog.reset_launch_counts();
        assert_eq!(catalog.link_launch_count("https://example.com/b?q=1#f"), 0);
        assert!(catalog.app_launch_counts.is_empty());
        assert_eq!(catalog.links.len(), 1);
        assert_eq!(
            catalog.aliases_for_link("https://example.com/b?q=1#f"),
            ["marina"],
        );
        assert_eq!(catalog.launch_order, LaunchOrder::CurrentOrder);

        catalog.remove_link("https://example.com/b?q=1#f").unwrap();
        catalog
            .insert_link("Nueva", "https://example.com/b?q=1#f", None)
            .unwrap();
        assert_eq!(
            catalog.link_launch_count("https://example.com/b?q=1#f"),
            0,
            "a re-saved link starts without a total",
        );
    }

    #[test]
    fn launch_totals_decorate_to_open_rows_without_changing_titles() {
        let mut catalog = Catalog::empty();
        let url = "https://example.com/a";
        catalog.insert_link("Café del Puerto", url, None).unwrap();
        catalog.record_link_launch(url);
        catalog.record_link_launch(url);
        let links = catalog.link_entries();
        assert_eq!(links[0].launch_count, 2);
        assert_eq!(links[0].label, "Café del Puerto");

        catalog.record_app_launch("editor.desktop").unwrap();
        let mut entries = vec![
            Entry::new("editor.desktop", "Editor", SectionKind::Openable),
            Entry::new("other.desktop", "Other", SectionKind::Openable),
        ];
        catalog.decorate_app_entries(&mut entries);
        assert_eq!(entries[0].launch_count, 1);
        assert_eq!(entries[1].launch_count, 0);
        assert_eq!(entries[0].label, "Editor");
    }

    #[test]
    fn validation_refuses_duplicate_or_invalid_app_launch_aggregates() {
        let mut catalog = Catalog::empty();
        catalog.app_launch_counts.push(AppLaunchCount {
            desktop_id: "editor.desktop".to_string(),
            launch_count: 2,
        });
        assert_eq!(catalog.validate(), Ok(()));

        catalog.app_launch_counts.push(AppLaunchCount {
            desktop_id: "editor.desktop".to_string(),
            launch_count: 1,
        });
        assert_eq!(catalog.validate(), Err(CatalogError::Unreadable));

        catalog.app_launch_counts = vec![AppLaunchCount {
            desktop_id: " ".to_string(),
            launch_count: 1,
        }];
        assert_eq!(catalog.validate(), Err(CatalogError::Unreadable));
    }

    #[test]
    fn errors_are_english_launcher_copy() {
        assert_eq!(
            CatalogError::EmptyName.to_string(),
            "A saved link needs a name"
        );
        assert_eq!(
            CatalogError::DuplicateLink.to_string(),
            "That link is already saved",
        );
        assert!(CatalogError::UnsupportedVersion(2)
            .to_string()
            .contains("unsupported version 2"));
        assert_eq!(
            display_domain("https://Example.com:8443/x?q=1#f"),
            "example.com:8443",
        );
    }
}
