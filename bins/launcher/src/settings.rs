// SPDX-License-Identifier: GPL-3.0-or-later
//! Saved launcher settings (M2 spec section 6): the saved servers (a name, an address and the
//! launcher token of each), the selected server, theme and launch options. The same file and
//! rules on Windows and Linux. The file is readable only by the user on Unix. On Windows the
//! launcher tokens are not in the file: they are kept in the Windows Credential Manager
//! ([`TokenVault`], `crate::credential_vault`).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::options::LaunchOptions;
use crate::server::api_base_url;

/// Folder under the user config folder.
pub const SETTINGS_DIR: &str = "blighted-launcher";
/// Settings file name.
pub const SETTINGS_FILE: &str = "settings.json";
/// File mode of the settings file on Unix: owner read and write only.
#[cfg(unix)]
const OWNER_ONLY_MODE: u32 = 0o600;

/// The theme the player picked; night is the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    /// The website's dark violet theme.
    #[default]
    Night,
    /// A light theme of the same colours.
    Day,
}

/// One saved server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerProfile {
    /// The name the player sees; at first the server's own name.
    pub name: String,
    /// The server address as typed.
    pub server: String,
    /// Launcher session token of this server, when logged in. A token belongs to one server
    /// (review finding 5), so each saved server keeps its own.
    pub launcher_token: Option<String>,
}

/// What the launcher remembers. Keys of older launchers (`steam_path`, from when the game started
/// through Steam's launcher) are ignored; their one `server` and `launcher_token` become the
/// first saved server ([`Settings::load`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The saved servers, in the order they were saved.
    pub profiles: Vec<ServerProfile>,
    /// The address of the selected saved server.
    pub selected: Option<String>,
    /// The page theme; files of older launchers have none and give night.
    pub theme: ThemeChoice,
    /// How the game starts; files of older launchers have none and give empty options.
    pub options: LaunchOptions,
    /// The one server of an older launcher's file; read, never written.
    #[serde(skip_serializing)]
    server: String,
    /// The token of an older launcher's server; read, never written.
    #[serde(skip_serializing)]
    launcher_token: Option<String>,
    /// Saved servers removed since the load: their token is deleted from the vault at the next
    /// save.
    #[serde(skip)]
    forgotten: Vec<String>,
}

/// A store of launcher tokens outside the settings file, one per saved server. `Send` so the
/// launcher session, which the shared state moves between threads, can hold one.
pub trait TokenVault: Send {
    /// The token saved for `server`, if any.
    fn read(&self, server: &str) -> Result<Option<String>, String>;
    /// Saves `token` for `server`, replacing an older one.
    fn write(&self, server: &str, token: &str) -> Result<(), String>;
    /// Deletes the token of `server`; deleting a missing token is not an error.
    fn forget(&self, server: &str) -> Result<(), String>;
}

/// The vault key of a typed server address: its launcher API base URL, so two addresses of one
/// server ([`same_server`]) share one token.
fn vault_key(server: &str) -> String {
    api_base_url(server).unwrap_or_else(|_| server.trim().to_owned())
}

/// The token vault of this system: the Windows Credential Manager on Windows; none elsewhere,
/// where the tokens stay in the owner-only settings file. Boxed, so the session can hold it and
/// its tests can put a vault in memory in its place.
pub(crate) fn platform_vault() -> Option<Box<dyn TokenVault>> {
    #[cfg(windows)]
    {
        Some(Box::new(crate::credential_vault::CredentialVault))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// A token vault in memory, as the Windows Credential Manager is to the launcher. The tests of
/// the launcher and the session use it so they never touch the real credential store.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemoryVault(std::cell::RefCell<std::collections::HashMap<String, String>>);

#[cfg(test)]
impl TokenVault for MemoryVault {
    fn read(&self, server: &str) -> Result<Option<String>, String> {
        Ok(self.0.borrow().get(server).cloned())
    }

    fn write(&self, server: &str, token: &str) -> Result<(), String> {
        self.0
            .borrow_mut()
            .insert(server.to_owned(), token.to_owned());
        Ok(())
    }

    fn forget(&self, server: &str) -> Result<(), String> {
        self.0.borrow_mut().remove(server);
        Ok(())
    }
}

/// Whether two typed addresses name the same server: the same launcher API base URL
/// (`Example.org` and `example.org:443` are one server).
pub fn same_server(one: &str, other: &str) -> bool {
    match (api_base_url(one), api_base_url(other)) {
        (Ok(one), Ok(other)) => one == other,
        _ => one.trim() == other.trim(),
    }
}

/// The settings file could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// No user config folder is known on this system.
    #[error("no user config folder found")]
    NoConfigDir,
    /// The file could not be read or written.
    #[error("cannot access {}: {source}", .path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The token vault refused a read, write or delete.
    #[error("the token store failed for {server}: {message}")]
    Vault {
        /// The vault key of the server.
        server: String,
        /// The vault's error.
        message: String,
    },
    /// The file is not valid JSON settings.
    #[error("settings file {} is not valid: {source}", .path.display())]
    Parse {
        /// The file.
        path: PathBuf,
        /// The JSON error.
        #[source]
        source: serde_json::Error,
    },
}

/// Environment variable of the user config folder on Windows.
#[cfg(windows)]
const CONFIG_DIR_ENV: &str = "APPDATA";
/// Environment variable of the user config folder on Linux (XDG base directories).
#[cfg(not(windows))]
const CONFIG_DIR_ENV: &str = "XDG_CONFIG_HOME";
/// Home folder variable; the XDG default config folder is `$HOME/.config`.
#[cfg(not(windows))]
const HOME_ENV: &str = "HOME";
#[cfg(not(windows))]
const XDG_DEFAULT_CONFIG_DIR: &str = ".config";

/// The user config folder from environment variables.
fn config_dir(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| {
        lookup(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    {
        set(CONFIG_DIR_ENV)
    }
    #[cfg(not(windows))]
    {
        set(CONFIG_DIR_ENV).or_else(|| set(HOME_ENV).map(|home| home.join(XDG_DEFAULT_CONFIG_DIR)))
    }
}

/// `<user config folder>/blighted-launcher/settings.json`.
pub fn default_settings_path() -> Result<PathBuf, SettingsError> {
    config_dir(|name| std::env::var(name).ok())
        .map(|dir| dir.join(SETTINGS_DIR).join(SETTINGS_FILE))
        .ok_or(SettingsError::NoConfigDir)
}

impl Settings {
    /// The saved server with address `server`.
    fn profile_mut(&mut self, server: &str) -> Option<&mut ServerProfile> {
        self.profiles
            .iter_mut()
            .find(|profile| same_server(&profile.server, server))
    }

    /// The selected saved server.
    pub fn selected_profile(&self) -> Option<&ServerProfile> {
        let selected = self.selected.as_deref()?;
        self.profiles
            .iter()
            .find(|profile| same_server(&profile.server, selected))
    }

    /// The launcher token of the selected server, when logged in.
    pub fn token(&self) -> Option<&str> {
        self.selected_profile()?.launcher_token.as_deref()
    }

    /// Sets the launcher token of the selected server (`None`: logged out).
    pub fn set_token(&mut self, token: Option<String>) {
        if let Some(selected) = self.selected.clone()
            && let Some(profile) = self.profile_mut(&selected)
        {
            profile.launcher_token = token;
        }
    }

    /// The launcher connected to `server`, whose own name is `server_name`: it is saved, when it
    /// is new, under that name, and selected. A server saved under its address alone (from an
    /// older launcher's file) takes the server's name.
    pub fn connected(&mut self, server: &str, server_name: &str) {
        match self.profile_mut(server) {
            Some(profile) => {
                if profile.name == profile.server {
                    profile.name = server_name.to_owned();
                }
            }
            None => self.profiles.push(ServerProfile {
                name: server_name.to_owned(),
                server: server.to_owned(),
                launcher_token: None,
            }),
        }
        self.selected = self
            .profile_mut(server)
            .map(|profile| profile.server.clone());
    }

    /// Renames the saved server `server`; an empty name keeps the old one.
    pub fn rename(&mut self, server: &str, name: &str) {
        let name = name.trim();
        if let Some(profile) = self.profile_mut(server)
            && !name.is_empty()
        {
            profile.name = name.to_owned();
        }
    }

    /// Forgets the saved server `server` and its login; when it was selected, none is.
    pub fn remove(&mut self, server: &str) {
        let (removed, kept) = std::mem::take(&mut self.profiles)
            .into_iter()
            .partition(|profile| same_server(&profile.server, server));
        self.profiles = kept;
        self.forgotten.extend(
            removed
                .into_iter()
                .map(|profile: ServerProfile| profile.server),
        );
        if self
            .selected
            .as_deref()
            .is_some_and(|selected| same_server(selected, server))
        {
            self.selected = None;
        }
    }

    /// The one server of an older launcher's file becomes the first saved server, named by its
    /// address until the launcher connects ([`Self::connected`]).
    fn adopt_older_server(&mut self) {
        let server = std::mem::take(&mut self.server);
        let token = self.launcher_token.take();
        if server.is_empty() || self.profile_mut(&server).is_some() {
            return;
        }
        self.profiles.push(ServerProfile {
            name: server.clone(),
            server: server.clone(),
            launcher_token: token,
        });
        self.selected.get_or_insert(server);
    }

    /// Reads the settings; a missing file gives the defaults. On Windows the tokens come from the
    /// Windows Credential Manager.
    pub fn load(path: &Path) -> Result<Self, SettingsError> {
        Self::load_with(path, platform_vault().as_deref())
    }

    /// Reads the settings, with the tokens from `vault` when there is one. A token still in the
    /// file (from an older launcher) is kept, and moves to the vault at the next save.
    pub(crate) fn load_with(
        path: &Path,
        vault: Option<&dyn TokenVault>,
    ) -> Result<Self, SettingsError> {
        let mut settings = Self::read_file(path)?;
        if let Some(vault) = vault {
            for profile in &mut settings.profiles {
                if profile.launcher_token.is_none() {
                    let key = vault_key(&profile.server);
                    profile.launcher_token =
                        vault.read(&key).map_err(|message| SettingsError::Vault {
                            server: key,
                            message,
                        })?;
                }
            }
        }
        Ok(settings)
    }

    /// Writes the settings, creating the folder. On Unix only the owner can read the file. With a
    /// `vault` (the Windows Credential Manager), every saved server's token is written to it (a
    /// server with no token, or a removed one, has its token deleted) and the file holds no token.
    pub(crate) fn save_with(
        &self,
        path: &Path,
        vault: Option<&dyn TokenVault>,
    ) -> Result<(), SettingsError> {
        let Some(vault) = vault else {
            return self.write_file(path);
        };
        let vault_error = |server: String| move |message| SettingsError::Vault { server, message };
        for server in &self.forgotten {
            if self
                .profiles
                .iter()
                .any(|profile| same_server(&profile.server, server))
            {
                continue;
            }
            let key = vault_key(server);
            vault.forget(&key).map_err(vault_error(key))?;
        }
        let mut without_tokens = self.clone();
        for profile in &mut without_tokens.profiles {
            let key = vault_key(&profile.server);
            match profile.launcher_token.take() {
                Some(token) => vault.write(&key, &token).map_err(vault_error(key))?,
                None => vault.forget(&key).map_err(vault_error(key))?,
            }
        }
        without_tokens.write_file(path)
    }

    /// Reads and parses the settings file; a missing file gives the defaults.
    fn read_file(path: &Path) -> Result<Self, SettingsError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(source) => {
                return Err(SettingsError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let mut settings: Self =
            serde_json::from_str(&text).map_err(|source| SettingsError::Parse {
                path: path.to_path_buf(),
                source,
            })?;
        settings.adopt_older_server();
        Ok(settings)
    }

    /// Writes the settings file, creating the folder. On Unix only the owner can read the file.
    fn write_file(&self, path: &Path) -> Result<(), SettingsError> {
        let io_error = |source| SettingsError::Io {
            path: path.to_path_buf(),
            source,
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|source| SettingsError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.mode(OWNER_ONLY_MODE);
            // An older file may have wider rights; narrow them before writing the token.
            if path.exists() {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(OWNER_ONLY_MODE))
                    .map_err(io_error)?;
            }
        }
        let mut file = options.open(path).map_err(io_error)?;
        file.write_all(text.as_bytes()).map_err(io_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, server: &str, token: Option<&str>) -> ServerProfile {
        ServerProfile {
            name: name.to_owned(),
            server: server.to_owned(),
            launcher_token: token.map(str::to_owned),
        }
    }

    fn sample() -> Settings {
        Settings {
            profiles: vec![profile("Test world", "example.org", Some("token"))],
            selected: Some("example.org".to_owned()),
            theme: ThemeChoice::Day,
            options: LaunchOptions {
                game_exe: "/g/BlightedNewWorld.exe".to_owned(),
                environment: "DXVK_HUD=fps".to_owned(),
                ..LaunchOptions::default()
            },
            ..Settings::default()
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn config_dir_follows_xdg() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(
            config_dir(lookup(&[("XDG_CONFIG_HOME", "/cfg"), ("HOME", "/home/a")])),
            Some(PathBuf::from("/cfg"))
        );
        assert_eq!(
            config_dir(lookup(&[("HOME", "/home/a")])),
            Some(PathBuf::from("/home/a/.config"))
        );
        assert_eq!(config_dir(lookup(&[])), None);
    }

    #[test]
    fn each_server_is_saved_once_under_its_name_with_its_own_login() {
        let mut settings = sample();
        settings.connected("Example.org:443", "Renamed world");
        assert_eq!(
            settings,
            sample(),
            "the same server: no new entry, its name kept"
        );
        settings.connected("local.example.org", "Test world");
        assert_eq!(settings.profiles.len(), 2);
        assert_eq!(settings.selected.as_deref(), Some("local.example.org"));
        assert_eq!(settings.token(), None, "the new server has no login yet");
        settings.set_token(Some("local token".to_owned()));
        settings.connected("example.org", "Test world");
        assert_eq!(
            settings.token(),
            Some("token"),
            "the first server kept its login"
        );
        settings.connected("local.example.org", "Test world");
        assert_eq!(settings.token(), Some("local token"));
    }

    #[test]
    fn a_saved_server_is_renamed_and_removed() {
        let mut settings = sample();
        settings.rename("example.org", "  ");
        assert_eq!(
            settings.profiles[0].name, "Test world",
            "an empty name keeps the old one"
        );
        settings.rename("example.org", " Main ");
        assert_eq!(settings.profiles[0].name, "Main");
        settings.connected("local.example.org", "Test world");
        settings.remove("example.org");
        assert_eq!(settings.selected.as_deref(), Some("local.example.org"));
        settings.remove("local.example.org");
        assert!(settings.profiles.is_empty());
        assert_eq!(settings.selected, None);
        assert_eq!(settings.token(), None);
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(
            Settings::load(&dir.path().join("none.json")).expect("load"),
            Settings::default()
        );
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_DIR).join(SETTINGS_FILE);
        sample().save_with(&path, None).expect("save");
        assert_eq!(Settings::load(&path).expect("load"), sample());
    }

    /// Mode of a file that others can read.
    #[cfg(unix)]
    const WORLD_READABLE_MODE: u32 = 0o644;
    /// Permission bits of a mode.
    #[cfg(unix)]
    const PERMISSION_BITS: u32 = 0o777;

    #[cfg(unix)]
    #[test]
    fn settings_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(&path, "{}").expect("old file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(WORLD_READABLE_MODE))
            .expect("open rights");
        sample().save_with(&path, None).expect("save");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & PERMISSION_BITS, OWNER_ONLY_MODE);
    }

    #[test]
    fn an_older_file_s_server_becomes_the_first_saved_server() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(
            &path,
            r#"{"server":"example.org","launcher_token":"token","steam_path":null}"#,
        )
        .expect("write");
        let mut loaded = Settings::load(&path).expect("load");
        assert_eq!(
            loaded,
            Settings {
                profiles: vec![profile("example.org", "example.org", Some("token"))],
                theme: ThemeChoice::Night,
                options: LaunchOptions::default(),
                ..sample()
            }
        );
        loaded.connected("example.org", "Test world");
        assert_eq!(
            loaded.profiles[0].name, "Test world",
            "it takes the server's name"
        );
        loaded.save_with(&path, None).expect("save");
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        for older in ["server", "launcher_token"] {
            assert!(written.get(older).is_none(), "{older} is not written again");
        }
        assert_eq!(Settings::load(&path).expect("load"), loaded);
    }

    #[test]
    fn broken_file_is_an_error() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(&path, "not json").expect("write");
        assert!(matches!(
            Settings::load(&path),
            Err(SettingsError::Parse { .. })
        ));
    }

    /// A vault that refuses every call.
    struct BrokenVault;

    const BROKEN_VAULT_MESSAGE: &str = "the store is locked";

    impl TokenVault for BrokenVault {
        fn read(&self, _: &str) -> Result<Option<String>, String> {
            Err(BROKEN_VAULT_MESSAGE.to_owned())
        }

        fn write(&self, _: &str, _: &str) -> Result<(), String> {
            Err(BROKEN_VAULT_MESSAGE.to_owned())
        }

        fn forget(&self, _: &str) -> Result<(), String> {
            Err(BROKEN_VAULT_MESSAGE.to_owned())
        }
    }

    #[test]
    fn with_a_vault_the_token_is_in_the_vault_and_not_in_the_file() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        let vault = MemoryVault::default();
        sample().save_with(&path, Some(&vault)).expect("save");
        let text = std::fs::read_to_string(&path).expect("file");
        assert!(
            !text.contains("\"token\""),
            "the file holds no token: {text}"
        );
        assert_eq!(
            vault.read(&vault_key("example.org")).expect("read"),
            Some("token".to_owned())
        );
        assert_eq!(
            Settings::load_with(&path, Some(&vault)).expect("load"),
            sample()
        );
    }

    #[test]
    fn with_a_vault_a_token_of_an_older_file_moves_to_the_vault() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        sample()
            .write_file(&path)
            .expect("older file with its token");
        let vault = MemoryVault::default();
        let loaded = Settings::load_with(&path, Some(&vault)).expect("load");
        assert_eq!(loaded.token(), Some("token"), "the file's token is kept");
        loaded.save_with(&path, Some(&vault)).expect("save");
        assert!(
            !std::fs::read_to_string(&path)
                .expect("file")
                .contains("\"token\"")
        );
        assert_eq!(
            vault.read(&vault_key("example.org")).expect("read"),
            Some("token".to_owned())
        );
    }

    #[test]
    fn with_a_vault_log_out_and_remove_delete_the_token() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        let vault = MemoryVault::default();
        let mut settings = sample();
        settings.save_with(&path, Some(&vault)).expect("save");
        settings.set_token(None);
        settings.save_with(&path, Some(&vault)).expect("log out");
        assert_eq!(vault.read(&vault_key("example.org")).expect("read"), None);

        settings.set_token(Some("again".to_owned()));
        settings.save_with(&path, Some(&vault)).expect("log in");
        settings.remove("example.org");
        settings.save_with(&path, Some(&vault)).expect("remove");
        assert_eq!(vault.read(&vault_key("example.org")).expect("read"), None);
    }

    #[test]
    fn two_addresses_of_one_server_share_one_vault_token() {
        assert_eq!(vault_key("Example.org"), vault_key("example.org:443"));
    }

    #[test]
    fn a_vault_error_is_reported_with_the_server() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        assert!(matches!(
            sample().save_with(&path, Some(&BrokenVault)),
            Err(SettingsError::Vault { message, .. }) if message == BROKEN_VAULT_MESSAGE
        ));
        let mut without_token = sample();
        without_token.set_token(None);
        without_token
            .write_file(&path)
            .expect("file without a token");
        assert!(matches!(
            Settings::load_with(&path, Some(&BrokenVault)),
            Err(SettingsError::Vault { .. })
        ));
    }
}
