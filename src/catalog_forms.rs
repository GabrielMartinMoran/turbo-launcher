//! Pure form and management commands for saved links and app overrides.
//!
//! GTK widgets gather text; this module validates it and produces the exact
//! command the resident writer receives. Management rows and their keyboard
//! actions stay here so they can be tested without a display.

use std::path::PathBuf;

use url::Url;

use crate::catalog::{
    canonical_url, clean_aliases, clean_link_name, display_domain, Catalog, CatalogError,
    LaunchOrder, SavedLink, MAX_URL_BYTES,
};
use crate::results::{normalize, Entry, EntryAction};

/// One serialized mutation sent to the resident catalog writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogCommand {
    AddLink {
        name: String,
        url: String,
        icon_source: Option<PathBuf>,
        aliases: Vec<String>,
    },
    /// Adds a link with no icon and no automatic browsing/discovery.
    AddLinkWithoutIcon {
        name: String,
        url: String,
    },
    AddLinkIcon {
        name: String,
        url: String,
        icon_png: Vec<u8>,
        aliases: Vec<String>,
    },
    /// Explicit image bytes selected in the extension, normalized by the writer.
    AddLinkImageBytes {
        name: String,
        url: String,
        image_bytes: Vec<u8>,
    },
    UpdateLink {
        original_url: String,
        name: String,
        url: String,
        icon_source: Option<PathBuf>,
        /// `None` keeps the stored aliases, used by browser-side edits.
        aliases: Option<Vec<String>>,
    },
    /// Updates a link without starting automatic icon discovery.
    UpdateLinkWithoutIcon {
        original_url: String,
        name: String,
        url: String,
    },
    UpdateLinkIcon {
        original_url: String,
        name: String,
        url: String,
        icon_png: Vec<u8>,
        /// `None` keeps the stored aliases, used by browser-side edits.
        aliases: Option<Vec<String>>,
    },
    /// Explicit image bytes replacing an existing link icon.
    UpdateLinkImageBytes {
        original_url: String,
        name: String,
        url: String,
        image_bytes: Vec<u8>,
    },
    AttachDiscoveredIcon {
        ticket: u64,
        url: String,
        icon_png: Vec<u8>,
    },
    DeleteLink {
        url: String,
    },
    SetAppPin {
        desktop_id: String,
        pinned: bool,
    },
    SetAppIcon {
        desktop_id: String,
        source: PathBuf,
        aliases: Vec<String>,
    },
    SetAppIconBytes {
        desktop_id: String,
        icon_png: Vec<u8>,
        aliases: Vec<String>,
    },
    SetAppAliases {
        desktop_id: String,
        aliases: Vec<String>,
    },
    /// Adds one accepted launcher opening to an existing saved link.
    RecordLinkLaunch {
        url: String,
    },
    /// Adds one accepted launcher opening to the sparse desktop-ID aggregate.
    RecordAppLaunch {
        desktop_id: String,
    },
    SetLaunchOrder {
        order: LaunchOrder,
    },
    /// Clears launch totals only.
    ResetLaunchCounts,
    RestoreAppDefault {
        desktop_id: String,
    },
}

/// Editable fields of an add or edit link form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkForm {
    pub name: String,
    pub url: String,
    pub icon_path: String,
    pub icon_url: String,
    /// One alias per line; blank input clears the stored aliases.
    pub aliases: String,
}

/// How a form's icon was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconChoice {
    None,
    File(PathBuf),
    Url(String),
}

/// Captured add or edit fields for one direct image URL import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteIconRequest {
    pub name: String,
    pub url: String,
    pub icon_url: String,
    pub aliases: Vec<String>,
}

/// Captured app fields for one direct image URL import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAppIcon {
    pub icon_url: String,
    pub aliases: Vec<String>,
}

impl LinkForm {
    pub fn from_link(link: &SavedLink) -> Self {
        Self {
            name: link.name.clone(),
            url: link.url.clone(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: link.aliases.join("\n"),
        }
    }

    /// Validated create command; a blank icon choice means no custom icon.
    ///
    /// A direct URL is submitted through [`Self::remote_icon`] after its
    /// bounded fetch, never through this immediate command.
    pub fn add_command(&self) -> Result<CatalogCommand, CatalogError> {
        match self.icon_choice()? {
            IconChoice::None => self.add_command_with(None),
            IconChoice::File(path) => self.add_command_with(Some(path)),
            IconChoice::Url(_) => Err(CatalogError::Icon(
                "The image URL is imported after the form is submitted".to_string(),
            )),
        }
    }

    fn add_command_with(
        &self,
        icon_source: Option<PathBuf>,
    ) -> Result<CatalogCommand, CatalogError> {
        Ok(CatalogCommand::AddLink {
            name: clean_link_name(&self.name)?,
            url: canonical_url(&self.url)?,
            icon_source,
            aliases: clean_aliases(&self.aliases)?,
        })
    }

    /// Direct URL target when the icon field holds a URL.
    pub fn remote_icon(&self) -> Result<Option<RemoteIconRequest>, CatalogError> {
        match self.icon_choice()? {
            IconChoice::Url(icon_url) => Ok(Some(RemoteIconRequest {
                name: clean_link_name(&self.name)?,
                url: canonical_url(&self.url)?,
                icon_url,
                aliases: clean_aliases(&self.aliases)?,
            })),
            _ => Ok(None),
        }
    }

    /// Validates the local-file/URL choice without touching the link fields.
    pub fn icon_choice(&self) -> Result<IconChoice, CatalogError> {
        icon_choice(&self.icon_path, &self.icon_url)
    }
}

/// One edit session anchored to the stored full-URL identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkEditForm {
    pub original_url: String,
    pub fields: LinkForm,
}

impl LinkEditForm {
    pub fn from_link(link: &SavedLink) -> Self {
        Self {
            original_url: link.url.clone(),
            fields: LinkForm::from_link(link),
        }
    }

    /// Validated update command; the icon is replaced only when a choice is set.
    pub fn update_command(&self) -> Result<CatalogCommand, CatalogError> {
        Ok(CatalogCommand::UpdateLink {
            original_url: self.original_url.clone(),
            name: clean_link_name(&self.fields.name)?,
            url: canonical_url(&self.fields.url)?,
            icon_source: match self.fields.icon_choice()? {
                IconChoice::None => None,
                IconChoice::File(path) => Some(path),
                IconChoice::Url(_) => {
                    return Err(CatalogError::Icon(
                        "The image URL is imported after the form is submitted".to_string(),
                    ))
                }
            },
            aliases: Some(clean_aliases(&self.fields.aliases)?),
        })
    }

    /// Removal always targets the stored URL, never the edited draft field.
    pub fn remove_command(&self) -> CatalogCommand {
        CatalogCommand::DeleteLink {
            url: self.original_url.clone(),
        }
    }

    /// Direct URL target for this edit when the icon field holds a URL.
    pub fn remote_icon(&self) -> Result<Option<RemoteIconRequest>, CatalogError> {
        self.fields.remote_icon()
    }
}

/// App icon override form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppForm {
    pub desktop_id: String,
    pub icon_path: String,
    pub icon_url: String,
    /// One alias per line; blank input clears the stored aliases.
    pub aliases: String,
}

impl AppForm {
    /// Validated app save; a blank icon choice saves aliases only.
    pub fn save_command(&self) -> Result<CatalogCommand, CatalogError> {
        let aliases = clean_aliases(&self.aliases)?;
        match self.icon_choice()? {
            IconChoice::None => Ok(CatalogCommand::SetAppAliases {
                desktop_id: self.desktop_id.clone(),
                aliases,
            }),
            IconChoice::File(source) => Ok(CatalogCommand::SetAppIcon {
                desktop_id: self.desktop_id.clone(),
                source,
                aliases,
            }),
            IconChoice::Url(_) => Err(CatalogError::Icon(
                "The image URL is imported after the form is submitted".to_string(),
            )),
        }
    }

    /// Direct URL target when the icon field holds a URL.
    pub fn remote_icon(&self) -> Result<Option<RemoteAppIcon>, CatalogError> {
        let aliases = clean_aliases(&self.aliases)?;
        match self.icon_choice()? {
            IconChoice::Url(icon_url) => Ok(Some(RemoteAppIcon { icon_url, aliases })),
            IconChoice::None | IconChoice::File(_) => Ok(None),
        }
    }

    fn icon_choice(&self) -> Result<IconChoice, CatalogError> {
        icon_choice(&self.icon_path, &self.icon_url)
    }

    pub fn restore_command(&self) -> CatalogCommand {
        CatalogCommand::RestoreAppDefault {
            desktop_id: self.desktop_id.clone(),
        }
    }

    /// App form with only the desktop identity, used by management restore.
    pub fn for_desktop(desktop_id: &str) -> Self {
        Self {
            desktop_id: desktop_id.to_string(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: String::new(),
        }
    }
}

/// Whether a management row is a saved link or an app override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManageKind {
    Link,
    App,
}

/// One keyboard-selectable row in `/manage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManageItem {
    pub key: String,
    pub label: String,
    pub detail: String,
    pub kind: ManageKind,
    pub pinned: bool,
    pub has_icon: bool,
}

/// What a management keystroke does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManageAction {
    EditLink { url: String },
    EditApp { desktop_id: String },
    TogglePin { desktop_id: String, pinned: bool },
    ConfirmDelete { url: String },
    DeleteLink { url: String },
    RestoreDefault { desktop_id: String },
    None,
}

/// One `/settings` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsItem {
    pub key: String,
    pub label: String,
    pub detail: String,
    pub kind: SettingsKind,
}

/// What a settings row chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsKind {
    Order(LaunchOrder),
    ResetCounts,
}

/// What a settings keystroke does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsAction {
    SetOrder(LaunchOrder),
    ConfirmReset,
    ResetCounts,
}

/// Two order rows plus one confirmed reset action.
pub fn settings_items(catalog: &Catalog) -> Vec<SettingsItem> {
    let order_item = |order: LaunchOrder, label: &str, description: &str| SettingsItem {
        key: match order {
            LaunchOrder::MostOpened => "order:most-opened".to_string(),
            LaunchOrder::CurrentOrder => "order:current-order".to_string(),
        },
        label: label.to_string(),
        detail: if catalog.launch_order == order {
            format!("Selected. {description}")
        } else {
            description.to_string()
        },
        kind: SettingsKind::Order(order),
    };
    vec![
        order_item(
            LaunchOrder::MostOpened,
            "Most opened",
            "Sort To open by launch count",
        ),
        order_item(
            LaunchOrder::CurrentOrder,
            "Current order",
            "Keep the existing match order",
        ),
        SettingsItem {
            key: "reset-counts".to_string(),
            label: "Reset launch counts".to_string(),
            detail: "Clear local launch totals. Saved links and aliases stay".to_string(),
            kind: SettingsKind::ResetCounts,
        },
    ]
}

/// Reset needs a second confirmation; order rows apply immediately.
pub fn settings_action(item: &SettingsItem, reset_confirming: bool) -> SettingsAction {
    match item.kind {
        SettingsKind::Order(order) => SettingsAction::SetOrder(order),
        SettingsKind::ResetCounts if reset_confirming => SettingsAction::ResetCounts,
        SettingsKind::ResetCounts => SettingsAction::ConfirmReset,
    }
}

/// Builds a counter command only for an app or saved-link row.
///
/// Window switches and live-tab actions never count here; a correlated new-tab
/// acknowledgement is attributed separately to an exact saved URL.
pub fn entry_launch_command(entry: &Entry) -> Option<CatalogCommand> {
    match &entry.action {
        EntryAction::LaunchApp => Some(CatalogCommand::RecordAppLaunch {
            desktop_id: entry.id.clone(),
        }),
        EntryAction::OpenUrl(url) => Some(CatalogCommand::RecordLinkLaunch { url: url.clone() }),
        EntryAction::ActivateWindow(_) | EntryAction::ActivateTab(_) => None,
    }
}

/// Counts an opening only after the launch was accepted.
pub fn accepted_launch_command(entry: &Entry, accepted: bool) -> Option<CatalogCommand> {
    accepted.then(|| entry_launch_command(entry)).flatten()
}

/// A new-tab acknowledgement can count only an exact URL that is saved now.
pub fn saved_link_launch_command(catalog: &Catalog, url: &str) -> Option<CatalogCommand> {
    catalog
        .links
        .iter()
        .any(|link| link.url == url)
        .then(|| CatalogCommand::RecordLinkLaunch {
            url: url.to_string(),
        })
}

/// Saved links first in catalog order, then every installed app.
pub fn manage_items(catalog: &Catalog, apps: &[(String, String)]) -> Vec<ManageItem> {
    let mut items: Vec<ManageItem> = catalog
        .links
        .iter()
        .map(|link| {
            let mut detail = display_domain(&link.url);
            if link.icon.is_some() {
                detail.push_str(", Custom icon");
            }
            ManageItem {
                key: format!("link:{}", link.url),
                label: link.name.clone(),
                detail,
                kind: ManageKind::Link,
                pinned: false,
                has_icon: link.icon.is_some(),
            }
        })
        .collect();

    for (desktop_id, label) in apps {
        let stored = catalog
            .apps
            .iter()
            .find(|app| &app.desktop_id == desktop_id);
        items.push(app_item(
            desktop_id,
            label,
            stored.is_some_and(|app| app.pinned),
            stored.is_some_and(|app| app.icon.is_some()),
        ));
    }

    for app in &catalog.apps {
        if apps
            .iter()
            .any(|(desktop_id, _)| desktop_id == &app.desktop_id)
        {
            continue;
        }
        items.push(app_item(
            &app.desktop_id,
            &app.desktop_id,
            app.pinned,
            app.icon.is_some(),
        ));
    }

    items
}

fn app_item(desktop_id: &str, label: &str, pinned: bool, has_icon: bool) -> ManageItem {
    let mut detail = if pinned { "Pinned" } else { "Not pinned" }.to_string();
    if has_icon {
        detail.push_str(", Custom icon");
    }
    ManageItem {
        key: format!("app:{desktop_id}"),
        label: label.to_string(),
        detail,
        kind: ManageKind::App,
        pinned,
        has_icon,
    }
}

/// Case-, accent-, and spacing-insensitive filter over labels and details.
pub fn filter_manage_items(items: &[ManageItem], query: &str) -> Vec<ManageItem> {
    let normalized = normalize(query);
    if normalized.is_empty() {
        return items.to_vec();
    }
    items
        .iter()
        .filter(|item| {
            normalize(&item.label).contains(&normalized)
                || normalize(&item.detail).contains(&normalized)
        })
        .cloned()
        .collect()
}

pub fn enter_action(item: &ManageItem) -> ManageAction {
    match item.kind {
        ManageKind::Link => ManageAction::EditLink {
            url: link_url(item),
        },
        ManageKind::App => ManageAction::EditApp {
            desktop_id: desktop_id(item),
        },
    }
}

pub fn space_action(item: &ManageItem) -> ManageAction {
    match item.kind {
        ManageKind::App => ManageAction::TogglePin {
            desktop_id: desktop_id(item),
            pinned: !item.pinned,
        },
        ManageKind::Link => ManageAction::None,
    }
}

/// Two-step link deletion; apps restore their default icon instead.
pub fn delete_action(item: &ManageItem, pending: &mut Option<String>) -> ManageAction {
    match item.kind {
        ManageKind::Link => {
            let url = link_url(item);
            if pending.as_deref() == Some(url.as_str()) {
                *pending = None;
                ManageAction::DeleteLink { url }
            } else {
                *pending = Some(url.clone());
                ManageAction::ConfirmDelete { url }
            }
        }
        ManageKind::App if item.has_icon => ManageAction::RestoreDefault {
            desktop_id: desktop_id(item),
        },
        ManageKind::App => ManageAction::None,
    }
}

fn link_url(item: &ManageItem) -> String {
    item.key
        .strip_prefix("link:")
        .unwrap_or(item.key.as_str())
        .to_string()
}

fn desktop_id(item: &ManageItem) -> String {
    item.key
        .strip_prefix("app:")
        .unwrap_or(item.key.as_str())
        .to_string()
}

fn icon_choice(file: &str, url: &str) -> Result<IconChoice, CatalogError> {
    let file = file.trim();
    let url = url.trim();
    match (file.is_empty(), url.is_empty()) {
        (true, true) => Ok(IconChoice::None),
        (false, true) => Ok(IconChoice::File(PathBuf::from(file))),
        (true, false) => Ok(IconChoice::Url(canonical_icon_url(url)?)),
        (false, false) => Err(CatalogError::Icon(
            "Choose either a local image file or an image URL, not both".to_string(),
        )),
    }
}

/// Canonical public HTTP(S) image destination without credentials or fragment.
pub fn canonical_icon_url(input: &str) -> Result<String, CatalogError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CatalogError::Icon("Enter an image URL".to_string()));
    }
    if trimmed.len() > MAX_URL_BYTES {
        return Err(CatalogError::UrlTooLong);
    }
    let mut parsed = Url::parse(trimmed).map_err(|_| invalid_icon_url())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(invalid_icon_url());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CatalogError::Icon(
            "Image URLs can't include a username or password".to_string(),
        ));
    }
    if parsed.port() == Some(0) {
        return Err(invalid_icon_url());
    }
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

fn invalid_icon_url() -> CatalogError {
    CatalogError::Icon("Enter a valid HTTP or HTTPS image URL".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{AppOverride, LaunchOrder};
    use crate::results::{Entry, EntryAction, SectionKind, TabTarget, WindowTarget};

    fn catalog_with_links() -> Catalog {
        let mut catalog = Catalog::empty();
        catalog
            .insert_link("Café Uno", "https://example.com/one?q=1#f", None)
            .unwrap();
        catalog
            .insert_link(
                "Dos",
                "https://docs.example.org/two",
                Some("icon-a.png".to_string()),
            )
            .unwrap();
        catalog
    }

    fn apps() -> Vec<(String, String)> {
        vec![
            ("editor.desktop".to_string(), "Editor".to_string()),
            ("other.desktop".to_string(), "Other".to_string()),
        ]
    }

    #[test]
    fn add_form_builds_a_trimmed_full_url_command() {
        let form = LinkForm {
            name: "  Café  ".to_string(),
            url: " HTTPS://Example.com/Path?q=1#Frag ".to_string(),
            icon_path: " /tmp/icon file.png ".to_string(),
            icon_url: String::new(),
            aliases: String::new(),
        };

        assert_eq!(
            form.add_command().unwrap(),
            CatalogCommand::AddLink {
                name: "Café".to_string(),
                url: "https://example.com/Path?q=1#Frag".to_string(),
                icon_source: Some(PathBuf::from("/tmp/icon file.png")),
                aliases: Vec::new(),
            },
        );

        let with_url = LinkForm {
            icon_url: "https://cdn.example.com/a.png".to_string(),
            ..form.clone()
        };
        assert!(matches!(with_url.add_command(), Err(CatalogError::Icon(_))));

        let without_icon = LinkForm {
            icon_path: "   ".to_string(),
            ..form
        };
        assert_eq!(
            without_icon.add_command().unwrap(),
            CatalogCommand::AddLink {
                name: "Café".to_string(),
                url: "https://example.com/Path?q=1#Frag".to_string(),
                icon_source: None,
                aliases: Vec::new(),
            },
        );
    }

    #[test]
    fn forms_reject_empty_names_and_non_http_urls() {
        let empty_name = LinkForm {
            name: "   ".to_string(),
            url: "https://example.com/a".to_string(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: String::new(),
        };
        assert_eq!(empty_name.add_command(), Err(CatalogError::EmptyName));

        let bad_url = LinkForm {
            name: "Uno".to_string(),
            url: "file:///tmp/a.png".to_string(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: String::new(),
        };
        assert!(matches!(
            bad_url.add_command(),
            Err(CatalogError::InvalidUrl(_)),
        ));
    }

    #[test]
    fn icon_choice_is_explicit_and_mutually_exclusive() {
        let base = LinkForm {
            name: "Uno".to_string(),
            url: "https://example.com/a".to_string(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: String::new(),
        };
        assert_eq!(base.icon_choice().unwrap(), IconChoice::None);

        let file = LinkForm {
            icon_path: " /tmp/a.png ".to_string(),
            ..base.clone()
        };
        assert_eq!(
            file.icon_choice().unwrap(),
            IconChoice::File(PathBuf::from("/tmp/a.png")),
        );

        let remote = LinkForm {
            icon_url: " https://cdn.example.com/a.png#frag ".to_string(),
            ..base.clone()
        };
        assert_eq!(
            remote.icon_choice().unwrap(),
            IconChoice::Url("https://cdn.example.com/a.png".to_string()),
        );

        let both = LinkForm {
            icon_path: "/tmp/a.png".to_string(),
            icon_url: "https://cdn.example.com/a.png".to_string(),
            ..base
        };
        assert!(matches!(both.icon_choice(), Err(CatalogError::Icon(_))));
    }

    #[test]
    fn canonicalizes_direct_icon_urls_and_rejects_unsafe_forms() {
        let base = LinkForm {
            name: "Uno".to_string(),
            url: "https://example.com/a".to_string(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: String::new(),
        };
        let remote = LinkForm {
            icon_url: " HTTPS://CDN.Example.com/icon.png?size=32#frag ".to_string(),
            ..base.clone()
        };
        assert_eq!(
            remote.remote_icon().unwrap(),
            Some(RemoteIconRequest {
                name: "Uno".to_string(),
                url: "https://example.com/a".to_string(),
                icon_url: "https://cdn.example.com/icon.png?size=32".to_string(),
                aliases: Vec::new(),
            }),
        );

        for bad in [
            "file:///tmp/a.png",
            "javascript:alert(1)",
            "https://user:pass@example.com/a.png",
            "https://example.com:0/a.png",
            "not a url",
            "ftp://example.com/a.png",
        ] {
            let form = LinkForm {
                icon_url: bad.to_string(),
                ..base.clone()
            };
            assert!(
                matches!(form.remote_icon(), Err(CatalogError::Icon(_))),
                "input: {bad}",
            );
        }

        let too_long = format!("https://example.com/{}", "a".repeat(MAX_URL_BYTES));
        let form = LinkForm {
            icon_url: too_long,
            ..base
        };
        assert_eq!(form.remote_icon(), Err(CatalogError::UrlTooLong));
    }

    #[test]
    fn edit_and_app_forms_capture_remote_icon_requests() {
        let catalog = catalog_with_links();
        let mut edit = LinkEditForm::from_link(&catalog.links[0]);
        edit.fields.icon_url = "https://cdn.example.com/a.png".to_string();
        assert_eq!(
            edit.remote_icon().unwrap(),
            Some(RemoteIconRequest {
                name: "Café Uno".to_string(),
                url: "https://example.com/one?q=1#f".to_string(),
                icon_url: "https://cdn.example.com/a.png".to_string(),
                aliases: Vec::new(),
            }),
        );

        let app = AppForm {
            desktop_id: "editor.desktop".to_string(),
            icon_path: String::new(),
            icon_url: "https://cdn.example.com/app.png".to_string(),
            aliases: String::new(),
        };
        assert_eq!(
            app.remote_icon().unwrap(),
            Some(RemoteAppIcon {
                icon_url: "https://cdn.example.com/app.png".to_string(),
                aliases: Vec::new(),
            }),
        );

        let blank = AppForm {
            icon_url: String::new(),
            ..app
        };
        assert_eq!(blank.remote_icon().unwrap(), None);
        assert!(blank.save_command().is_ok());

        let local = AppForm {
            icon_path: "/tmp/app.png".to_string(),
            ..blank
        };
        assert_eq!(local.remote_icon().unwrap(), None);
        assert_eq!(
            local.save_command().unwrap(),
            CatalogCommand::SetAppIcon {
                desktop_id: "editor.desktop".to_string(),
                source: PathBuf::from("/tmp/app.png"),
                aliases: Vec::new(),
            },
        );
    }

    #[test]
    fn edit_form_keeps_the_original_full_url_identity() {
        let catalog = catalog_with_links();
        let form = LinkEditForm::from_link(&catalog.links[0]);
        assert_eq!(form.original_url, "https://example.com/one?q=1#f",);

        let mut edit = form.clone();
        edit.fields.name = "Café editado".to_string();
        edit.fields.url = "https://example.com/uno?x=2".to_string();
        assert_eq!(
            edit.update_command().unwrap(),
            CatalogCommand::UpdateLink {
                original_url: "https://example.com/one?q=1#f".to_string(),
                name: "Café editado".to_string(),
                url: "https://example.com/uno?x=2".to_string(),
                icon_source: None,
                aliases: Some(Vec::new()),
            },
        );
    }

    #[test]
    fn edit_form_removal_targets_the_stored_link_after_draft_edits() {
        let catalog = catalog_with_links();
        let mut form = LinkEditForm::from_link(&catalog.links[0]);
        form.fields = LinkForm {
            name: "Renamed".to_string(),
            url: "https://elsewhere.example/new".to_string(),
            icon_path: "/tmp/new.png".to_string(),
            icon_url: String::new(),
            aliases: String::new(),
        };

        assert_eq!(
            form.remove_command(),
            CatalogCommand::DeleteLink {
                url: "https://example.com/one?q=1#f".to_string(),
            },
        );
    }

    #[test]
    fn app_form_builds_icon_and_restore_commands() {
        let form = AppForm {
            desktop_id: "editor.desktop".to_string(),
            icon_path: " /tmp/app.png ".to_string(),
            icon_url: String::new(),
            aliases: "navegador".to_string(),
        };
        assert_eq!(
            form.save_command().unwrap(),
            CatalogCommand::SetAppIcon {
                desktop_id: "editor.desktop".to_string(),
                source: PathBuf::from("/tmp/app.png"),
                aliases: vec!["navegador".to_string()],
            },
        );
        assert_eq!(
            form.restore_command(),
            CatalogCommand::RestoreAppDefault {
                desktop_id: "editor.desktop".to_string(),
            },
        );

        let blank = AppForm {
            icon_path: "  ".to_string(),
            ..form
        };
        assert_eq!(
            blank.save_command().unwrap(),
            CatalogCommand::SetAppAliases {
                desktop_id: "editor.desktop".to_string(),
                aliases: vec!["navegador".to_string()],
            },
        );
    }

    #[test]
    fn manage_rows_show_links_in_order_and_observable_pin_state() {
        let mut catalog = catalog_with_links();
        catalog.set_app_pin("editor.desktop", true).unwrap();
        catalog
            .set_app_icon("editor.desktop", Some("icon-b.png".to_string()))
            .unwrap();

        let items = manage_items(&catalog, &apps());
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].label, "Café Uno");
        assert_eq!(items[0].kind, ManageKind::Link);
        assert_eq!(items[1].label, "Dos");
        assert!(items[1].detail.contains("Custom icon"));
        assert_eq!(items[2].label, "Editor");
        assert!(items[2].pinned);
        assert!(items[2].detail.contains("Pinned"));
        assert!(items[2].has_icon);
        assert_eq!(items[3].label, "Other");
        assert!(!items[3].pinned);
        assert!(items[3].detail.contains("Not pinned"));
    }

    #[test]
    fn manage_actions_route_edit_toggle_restore_and_two_step_delete() {
        let mut catalog = catalog_with_links();
        catalog.set_app_pin("editor.desktop", true).unwrap();
        catalog
            .set_app_icon("editor.desktop", Some("icon-b.png".to_string()))
            .unwrap();
        let items = manage_items(&catalog, &apps());

        assert_eq!(
            enter_action(&items[0]),
            ManageAction::EditLink {
                url: "https://example.com/one?q=1#f".to_string(),
            },
        );
        assert_eq!(
            enter_action(&items[2]),
            ManageAction::EditApp {
                desktop_id: "editor.desktop".to_string(),
            },
        );
        assert_eq!(
            space_action(&items[2]),
            ManageAction::TogglePin {
                desktop_id: "editor.desktop".to_string(),
                pinned: false,
            },
        );
        assert_eq!(space_action(&items[0]), ManageAction::None);
        assert_eq!(
            delete_action(&items[2], &mut None),
            ManageAction::RestoreDefault {
                desktop_id: "editor.desktop".to_string(),
            },
        );

        let mut pending = None;
        assert_eq!(
            delete_action(&items[0], &mut pending),
            ManageAction::ConfirmDelete {
                url: "https://example.com/one?q=1#f".to_string(),
            },
        );
        assert_eq!(pending.as_deref(), Some("https://example.com/one?q=1#f"));
        assert_eq!(
            delete_action(&items[0], &mut pending),
            ManageAction::DeleteLink {
                url: "https://example.com/one?q=1#f".to_string(),
            },
        );
        assert!(pending.is_none());
    }

    #[test]
    fn manage_filter_is_normalized_and_matches_domains() {
        let catalog = catalog_with_links();
        let items = manage_items(&catalog, &apps());

        let accented = filter_manage_items(&items, " CAFÉ ");
        assert_eq!(accented.len(), 1);
        assert_eq!(accented[0].label, "Café Uno");

        let domain = filter_manage_items(&items, "docs.example.org");
        assert_eq!(domain.len(), 1);
        assert_eq!(domain[0].label, "Dos");

        assert!(filter_manage_items(&items, "missing").is_empty());
        assert_eq!(filter_manage_items(&items, "").len(), items.len());
    }

    #[test]
    fn empty_catalog_manage_rows_keep_apps() {
        let items = manage_items(&Catalog::empty(), &apps());
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| item.kind == ManageKind::App));
        assert!(!items.iter().any(|item| item.pinned));
        let _ = AppOverride {
            desktop_id: "ignored.desktop".to_string(),
            pinned: false,
            icon: None,
            aliases: Vec::new(),
        };
        let _ = normalize("ignored");
    }

    #[test]
    fn add_and_edit_forms_clean_hidden_aliases_for_the_same_commit() {
        let form = LinkForm {
            name: "Café".to_string(),
            url: "https://example.com/a".to_string(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: "  Marina \n\n cafe \nMARINA \npuerto ".to_string(),
        };
        assert_eq!(
            form.add_command().unwrap(),
            CatalogCommand::AddLink {
                name: "Café".to_string(),
                url: "https://example.com/a".to_string(),
                icon_source: None,
                aliases: vec![
                    "Marina".to_string(),
                    "cafe".to_string(),
                    "puerto".to_string()
                ],
            },
        );

        let catalog = catalog_with_links();
        let mut edit = LinkEditForm::from_link(&catalog.links[0]);
        assert!(edit.fields.aliases.is_empty());
        edit.fields.aliases = "Marina".to_string();
        assert_eq!(
            edit.update_command().unwrap(),
            CatalogCommand::UpdateLink {
                original_url: "https://example.com/one?q=1#f".to_string(),
                name: "Café Uno".to_string(),
                url: "https://example.com/one?q=1#f".to_string(),
                icon_source: None,
                aliases: Some(vec!["Marina".to_string()]),
            },
        );

        edit.fields.aliases = "   ".to_string();
        assert!(matches!(
            edit.update_command().unwrap(),
            CatalogCommand::UpdateLink {
                aliases: Some(aliases),
                ..
            } if aliases.is_empty()
        ));

        edit.fields.icon_url = "https://cdn.example.com/a.png".to_string();
        edit.fields.aliases = "marina".to_string();
        assert_eq!(
            edit.remote_icon().unwrap(),
            Some(RemoteIconRequest {
                name: "Café Uno".to_string(),
                url: "https://example.com/one?q=1#f".to_string(),
                icon_url: "https://cdn.example.com/a.png".to_string(),
                aliases: vec!["marina".to_string()],
            }),
        );

        edit.fields.icon_url = String::new();
        edit.fields.aliases = "a".repeat(crate::catalog::MAX_ALIAS_CHARS + 1);
        assert_eq!(edit.update_command(), Err(CatalogError::AliasTooLong));
    }

    #[test]
    fn accepted_launch_commands_cover_only_apps_and_saved_links() {
        let app = Entry::new("editor.desktop", "Editor", SectionKind::Openable);
        assert_eq!(
            accepted_launch_command(&app, true),
            Some(CatalogCommand::RecordAppLaunch {
                desktop_id: "editor.desktop".to_string(),
            }),
        );
        assert_eq!(
            accepted_launch_command(&app, false),
            None,
            "a refused app launch never counts",
        );

        let url = "https://example.com/one?q=1#f";
        let link = Entry::new(
            "link:https://example.com/one?q=1#f",
            "Café Uno",
            SectionKind::Openable,
        )
        .with_action(EntryAction::OpenUrl(url.to_string()));
        assert_eq!(
            accepted_launch_command(&link, true),
            Some(CatalogCommand::RecordLinkLaunch {
                url: url.to_string(),
            }),
        );

        let window = Entry::new("window:1", "Window", SectionKind::OpenWindows).with_action(
            EntryAction::ActivateWindow(WindowTarget {
                xid: 1,
                wm_instance: "editor".to_string(),
                wm_class: "Editor".to_string(),
            }),
        );
        assert_eq!(accepted_launch_command(&window, true), None);

        let tab = Entry::new("tab:1:2", "Tab", SectionKind::Browser).with_action(
            EntryAction::ActivateTab(TabTarget {
                generation: 1,
                tab_id: 2,
                window_id: 3,
                url: "https://example.com/tab".to_string(),
            }),
        );
        assert_eq!(accepted_launch_command(&tab, true), None);
    }

    #[test]
    fn a_new_tab_counts_only_for_a_currently_saved_exact_url() {
        let url = "https://example.com/one?q=1#f";
        let mut catalog = Catalog::empty();
        catalog.insert_link("Uno", url, None).unwrap();

        assert_eq!(
            saved_link_launch_command(&catalog, url),
            Some(CatalogCommand::RecordLinkLaunch {
                url: url.to_string(),
            }),
        );
        assert_eq!(
            saved_link_launch_command(&catalog, "https://example.com/one?q=2#f"),
            None,
            "a different URL never inherits a count",
        );
        assert_eq!(
            saved_link_launch_command(&Catalog::empty(), url),
            None,
            "an unsaved tab never creates a link",
        );
    }

    #[test]
    fn settings_rows_mark_the_stored_order_and_confirm_reset_before_clearing() {
        let catalog = Catalog::empty();
        let items = settings_items(&catalog);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].label, "Most opened");
        assert_eq!(items[1].label, "Current order");
        assert_eq!(items[2].label, "Reset launch counts");
        assert_eq!(items[0].kind, SettingsKind::Order(LaunchOrder::MostOpened));
        assert_eq!(
            items[1].kind,
            SettingsKind::Order(LaunchOrder::CurrentOrder)
        );
        assert_eq!(items[2].kind, SettingsKind::ResetCounts);
        assert!(items[0].detail.contains("Selected"));
        assert!(!items[1].detail.contains("Selected"));
        assert_eq!(
            settings_action(&items[0], false),
            SettingsAction::SetOrder(LaunchOrder::MostOpened),
        );
        assert_eq!(
            settings_action(&items[1], false),
            SettingsAction::SetOrder(LaunchOrder::CurrentOrder),
        );
        assert_eq!(
            settings_action(&items[2], false),
            SettingsAction::ConfirmReset,
        );
        assert_eq!(
            settings_action(&items[2], true),
            SettingsAction::ResetCounts,
            "reset needs a second confirmation",
        );

        let mut current = Catalog::empty();
        current.launch_order = LaunchOrder::CurrentOrder;
        let items = settings_items(&current);
        assert!(!items[0].detail.contains("Selected"));
        assert!(items[1].detail.contains("Selected"));
    }

    #[test]
    fn app_form_saves_aliases_alone_or_with_a_new_icon() {
        let alias_only = AppForm {
            desktop_id: "editor.desktop".to_string(),
            icon_path: String::new(),
            icon_url: String::new(),
            aliases: "  navegador \nNAVEGADOR\neditor ".to_string(),
        };
        assert_eq!(
            alias_only.save_command().unwrap(),
            CatalogCommand::SetAppAliases {
                desktop_id: "editor.desktop".to_string(),
                aliases: vec!["navegador".to_string(), "editor".to_string()],
            },
        );

        let with_file = AppForm {
            icon_path: "/tmp/app.png".to_string(),
            ..alias_only.clone()
        };
        assert_eq!(
            with_file.save_command().unwrap(),
            CatalogCommand::SetAppIcon {
                desktop_id: "editor.desktop".to_string(),
                source: PathBuf::from("/tmp/app.png"),
                aliases: vec!["navegador".to_string(), "editor".to_string()],
            },
        );

        let remote = AppForm {
            icon_url: "https://cdn.example.com/app.png".to_string(),
            ..alias_only
        };
        assert_eq!(
            remote.remote_icon().unwrap(),
            Some(RemoteAppIcon {
                icon_url: "https://cdn.example.com/app.png".to_string(),
                aliases: vec!["navegador".to_string(), "editor".to_string()],
            }),
        );

        let blank = AppForm::for_desktop("editor.desktop");
        assert_eq!(
            blank.save_command().unwrap(),
            CatalogCommand::SetAppAliases {
                desktop_id: "editor.desktop".to_string(),
                aliases: Vec::new(),
            },
        );
        let invalid = AppForm {
            aliases: "a".repeat(crate::catalog::MAX_ALIAS_CHARS + 1),
            ..blank
        };
        assert_eq!(invalid.save_command(), Err(CatalogError::AliasTooLong));
    }
}
