use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::params;

/// Most remembered parameter values kept across all scopes; the least
/// recently used go first.
const PARAM_VALUES_CAP: usize = 500;

/// A parameter value remembered from a confirmed Run with Parameters dialog
/// (`docs/params/DESIGN.md` §9), with a stamp ordering it for pruning.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedParam {
    pub value: params::Value,
    /// Higher is more recent: one more than the highest stamp so far.
    pub used: u64,
}

/// One editor tab: the buffer text (unsaved edits included) and the file
/// it was opened from or saved to, if any.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ScriptTab {
    #[serde(default)]
    pub script: String,
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// The file's mtime when we last read or wrote it, persisted so the next
    /// launch can tell whether the file changed while the app was closed
    /// (which, combined with unsaved edits, means a save would clobber it).
    /// Excluded from `PartialEq` so a bare mtime change doesn't count as a
    /// tab edit for the config watcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_time: Option<SystemTime>,
}

impl PartialEq for ScriptTab {
    fn eq(&self, other: &Self) -> bool {
        self.script == other.script && self.file == other.file
    }
}

impl Eq for ScriptTab {}

/// The tabs of a connection other than the active one, put back when it is
/// selected again (`docs/workspaces/DESIGN.md`). Every tab belongs to the
/// connection it was opened under, untitled and file-backed alike, so this
/// is a whole tab bar: the scripts (unsaved edits included) in tab order and
/// the one that was selected.
#[derive(Clone, Default, Serialize, PartialEq, Eq)]
pub struct ParkedWorkspace {
    pub tabs: Vec<ScriptTab>,
    pub active_tab: usize,
}

/// What `parked_tabs` held before whole workspaces were parked: the untitled
/// tabs alone, each with the tab-bar slot it was taken from.
#[derive(Deserialize)]
struct LegacyParkedTab {
    #[serde(default)]
    script: String,
    #[serde(default)]
    index: usize,
}

impl<'de> Deserialize<'de> for ParkedWorkspace {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Current {
            #[serde(default)]
            tabs: Vec<ScriptTab>,
            #[serde(default)]
            active_tab: usize,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Current(Current),
            Legacy(Vec<LegacyParkedTab>),
        }
        Ok(match Repr::deserialize(deserializer)? {
            Repr::Current(Current { tabs, active_tab }) => Self { tabs, active_tab },
            // The legacy list is in slot order; the slots themselves only
            // made sense among the file tabs that used to stay behind.
            Repr::Legacy(mut tabs) => {
                tabs.sort_by_key(|tab| tab.index);
                Self {
                    tabs: tabs
                        .into_iter()
                        .map(|tab| ScriptTab {
                            script: tab.script,
                            file: None,
                            disk_time: None,
                        })
                        .collect(),
                    active_tab: 0,
                }
            }
        })
    }
}

/// A remembered connection: an optional user-given name and the connection
/// string it maps to. Shown in the Connection ▸ Recent menu by name, or by
/// the masked connection string when unnamed.
#[derive(Clone, Serialize, PartialEq, Eq)]
pub struct RecentConnection {
    pub name: String,
    pub url: String,
}

impl RecentConnection {
    /// What identifies this connection: see [`connection_key`].
    pub fn key(&self) -> &str {
        connection_key(&self.name, &self.url)
    }
}

/// What identifies a connection: its user-given name, or its connection
/// string when it has none. The url cannot be the identity — editing a saved
/// connection is how its url changes, and the entry (plus the untitled tabs
/// parked under it) has to survive that — so the name is the key wherever one
/// exists. Free-standing so a name/url pair that is not in the recent list
/// yet is keyed the same way.
pub fn connection_key<'a>(name: &'a str, url: &'a str) -> &'a str {
    if name.is_empty() { url } else { name }
}

impl<'de> Deserialize<'de> for RecentConnection {
    /// Accept both the current object form (`{ "name": …, "url": … }`) and
    /// the legacy bare-string form — older configs stored
    /// `recent_connections` as a plain array of URLs.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Url(String),
            Named {
                #[serde(default)]
                name: String,
                url: String,
            },
        }
        Ok(match Raw::deserialize(deserializer)? {
            Raw::Url(url) => Self {
                name: String::new(),
                url,
            },
            Raw::Named { name, url } => Self { name, url },
        })
    }
}

/// Persisted app settings, stored as JSON in the platform config directory
/// (`~/Library/Application Support/pg-gui/config.json` on macOS).
// The bools are independent, persisted on/off UI preferences (panel
// visibility, format-on-save); a state machine or enums would not model them
// any better, so the excessive-bools lint is a false positive here.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub connection_string: String,
    /// Default autocommit mode for new editor tabs. ON (each Run commits
    /// immediately); OFF starts a transaction that Commit/Rollback ends.
    /// Each tab keeps its own live toggle; this only seeds a fresh tab.
    #[serde(default = "default_true")]
    pub autocommit: bool,
    /// Previously used connections, most recent first, shown in the
    /// Connection ▸ Recent application menu.
    #[serde(default)]
    pub recent_connections: Vec<RecentConnection>,
    /// Pre-tabs single-script fields; read once to seed `tabs` in
    /// [`try_load`] and no longer written.
    #[serde(default, skip_serializing)]
    script: String,
    #[serde(default, skip_serializing)]
    script_file: Option<PathBuf>,
    /// The open editor tabs, restored on the next launch.
    #[serde(default)]
    pub tabs: Vec<ScriptTab>,
    /// Index of the selected tab.
    #[serde(default)]
    pub active_tab: usize,
    /// The tabs of connections other than the active one, keyed by
    /// [`connection_key`] — the connection's name, or its url when unnamed —
    /// so re-pointing or renaming a saved connection doesn't strand them.
    /// The active connection's tabs sit in `tabs`; they move here when the
    /// connection changes and come back when it is selected again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parked_tabs: BTreeMap<String, ParkedWorkspace>,
    /// Parameter values remembered from the Run with Parameters dialog, by
    /// scope (`file:<path>` for a file-backed tab, `untitled:<connection
    /// key>` for untitled ones) and then by [`params::memory_key`]. Capped
    /// at [`PARAM_VALUES_CAP`] entries in all.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub param_values: BTreeMap<String, BTreeMap<String, RememberedParam>>,
    /// Height of the SQL editor panel in pixels; `None` until the divider
    /// is first dragged (both panels then split the window evenly).
    #[serde(default)]
    pub editor_height: Option<f32>,
    /// Rows pulled from the server per fetch: a SELECT is run through a
    /// server-side cursor and only this many rows are transferred at a
    /// time; scrolling near the end of the grid (or Fetch More) pulls the
    /// next batch.
    #[serde(default = "default_fetch_size")]
    pub fetch_size: usize,
    /// Most rows kept from a result set that is not paged through a cursor
    /// (DML with `RETURNING`, a statement inside a block, a SELECT the cursor
    /// rejects); the rest are dropped and the log says so. `0` keeps every
    /// row.
    #[serde(default = "default_max_result_rows")]
    pub max_result_rows: usize,
    /// Anthropic API key for AI completion; when empty, the
    /// `ANTHROPIC_API_KEY` environment variable is used instead.
    #[serde(default)]
    pub ai_api_key: String,
    /// Model used for AI completion; when empty, the `PG_GUI_AI_MODEL`
    /// environment variable is used, falling back to the built-in default.
    #[serde(default)]
    pub ai_model: String,
    /// Extra instructions appended to the AI completion system prompt,
    /// e.g. schema hints or style preferences.
    #[serde(default)]
    pub ai_prompt: String,
    /// Whether cmd-s formats the script through the language server before
    /// writing it to disk. On by default; toggled from the `fmt:` segment
    /// in the status bar or Edit ▸ Format on Save.
    #[serde(default = "default_true")]
    pub format_on_save: bool,
    /// Casing the formatter applies to keywords (SELECT, FROM, WHERE).
    #[serde(default)]
    pub keyword_case: CaseStyle,
    /// Casing the formatter applies to constants (NULL, TRUE, FALSE).
    #[serde(default)]
    pub constant_case: CaseStyle,
    /// Glob matched against `.sql` filenames when a database-browser object
    /// is clicked, deciding which file (if any) to open instead of fetching
    /// the object's definition. `{object}` is replaced with the object name;
    /// `*` matches any run of characters, `?` any single one; matching is
    /// case-insensitive. Default `*_{object}.sql`, which matches both
    /// single- and double-underscore separators (e.g. `R__001_add.sql`
    /// and `R.0.07.04.1__place_order.sql`). When several files match, their bodies pick
    /// between them first: the file carrying the object's own `CREATE`
    /// statement wins, and one defining some *other* object of the same kind
    /// loses to one that defines nothing at all. Files their bodies cannot
    /// separate are then ranked by the object's schema: a file the schema
    /// itself qualifies (`order_utils__place_order.sql`,
    /// `order_utils/place_order.sql`) wins over an unqualified one, which in
    /// turn wins over one qualified by something else
    /// (`test__order_utils__place_order.sql`).
    #[serde(default = "default_definition_file_mask")]
    pub definition_file_mask: String,
    /// Directory the file dialogs (Open, Save As, Export) start in; set to
    /// the parent of the last file chosen in any of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dir: Option<PathBuf>,
    /// Folder shown in the files side panel; set by File ▸ Open Folder….
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<PathBuf>,
    /// Previously opened working folders, most recent first, shown in the
    /// File ▸ Open Recent Folder submenu.
    #[serde(default)]
    pub recent_folders: Vec<PathBuf>,
    /// Whether the files side panel is shown (toggled with cmd-shift-e).
    #[serde(default = "default_true")]
    pub files_panel_visible: bool,
    /// Width of the files side panel in pixels; `None` until its divider
    /// is first dragged.
    #[serde(default)]
    pub files_panel_width: Option<f32>,
    /// Whether the results panel is shown (toggled with cmd-3).
    #[serde(default = "default_true")]
    pub results_panel_visible: bool,
    /// Whether the database object browser (left panel) is shown (toggled
    /// with cmd-1).
    #[serde(default = "default_true")]
    pub db_panel_visible: bool,
    /// Width of the database object browser in pixels; `None` until its
    /// divider is first dragged.
    #[serde(default)]
    pub db_panel_width: Option<f32>,
    /// The pane maximized to fill the window (View ▸ Maximize Editor /
    /// Maximize Results, cmd-shift-m), hiding every other panel without
    /// changing their own visibility flags, so restoring brings back the
    /// layout as it was. `None` while nothing is maximized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximized: Option<Maximized>,
    /// UI zoom factor (cmd +/-, cmd-0 to reset); 1.0 means 100%.
    #[serde(default = "default_zoom")]
    pub zoom: f32,
    /// Color theme, selected from the View ▸ Theme menu.
    #[serde(default)]
    pub theme: ThemeSelection,
}

/// A pane maximized to fill the window; stored in config.json as
/// `"editor"` or `"results"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Maximized {
    /// The editor with its tab bar; the bottom panel and both side panels
    /// are hidden.
    Editor,
    /// The bottom panel (results, log, plan, model, debugger); the editor
    /// and both side panels are hidden.
    Results,
}

/// Which color theme the app uses; stored in config.json as `"light"`,
/// `"dark"`, or `"system"`.
#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeSelection {
    Light,
    Dark,
    /// Follow the OS appearance, switching live when it changes.
    #[default]
    System,
}

impl ThemeSelection {
    /// The menu / status-message label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Light => "Light",
            Self::Dark => "Dark",
            Self::System => "System",
        }
    }
}

/// Casing style used by the language-server formatter; stored in
/// config.json as `"lower"` or `"upper"`.
#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseStyle {
    /// The server's default.
    #[default]
    Lower,
    Upper,
}

impl Config {
    /// The value remembered for `key` in `scope`.
    pub fn remembered_param(&self, scope: &str, key: &str) -> Option<params::Value> {
        self.param_values
            .get(scope)?
            .get(key)
            .map(|remembered| remembered.value.clone())
    }

    /// Remember `values` (keyed by [`params::memory_key`]) in `scope` as the
    /// most recent ones, then drop the least recently used past the cap.
    pub fn remember_params(
        &mut self,
        scope: &str,
        values: impl IntoIterator<Item = (String, params::Value)>,
    ) {
        let latest = self
            .param_values
            .values()
            .flat_map(BTreeMap::values)
            .map(|remembered| remembered.used)
            .max()
            .unwrap_or(0);
        let entries = self.param_values.entry(scope.to_string()).or_default();
        for ((key, value), used) in values.into_iter().zip(latest + 1..) {
            entries.insert(key, RememberedParam { value, used });
        }
        let total: usize = self.param_values.values().map(BTreeMap::len).sum();
        if total > PARAM_VALUES_CAP {
            let mut stamps: Vec<u64> = self
                .param_values
                .values()
                .flat_map(BTreeMap::values)
                .map(|remembered| remembered.used)
                .collect();
            stamps.sort_unstable();
            let oldest_kept = stamps[total - PARAM_VALUES_CAP];
            for entries in self.param_values.values_mut() {
                entries.retain(|_, remembered| remembered.used >= oldest_kept);
            }
            self.param_values.retain(|_, entries| !entries.is_empty());
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connection_string: String::new(),
            autocommit: default_true(),
            recent_connections: Vec::new(),
            script: String::new(),
            script_file: None,
            tabs: Vec::new(),
            active_tab: 0,
            parked_tabs: BTreeMap::new(),
            param_values: BTreeMap::new(),
            editor_height: None,
            fetch_size: default_fetch_size(),
            max_result_rows: default_max_result_rows(),
            ai_api_key: String::new(),
            ai_model: String::new(),
            ai_prompt: String::new(),
            format_on_save: default_true(),
            keyword_case: CaseStyle::default(),
            constant_case: CaseStyle::default(),
            definition_file_mask: default_definition_file_mask(),
            last_dir: None,
            working_dir: None,
            recent_folders: Vec::new(),
            files_panel_visible: default_true(),
            files_panel_width: None,
            results_panel_visible: default_true(),
            db_panel_visible: default_true(),
            db_panel_width: None,
            maximized: None,
            zoom: default_zoom(),
            theme: ThemeSelection::default(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_zoom() -> f32 {
    1.0
}

fn default_fetch_size() -> usize {
    500
}

fn default_max_result_rows() -> usize {
    100_000
}

fn default_definition_file_mask() -> String {
    "*_{object}.sql".to_string()
}

/// The app's config directory (`~/Library/Application Support/pg-gui` on
/// macOS); `None` when the platform has no config directory. Also hosts
/// the single-instance socket (see [`crate::instance`]).
///
/// `PG_GUI_CONFIG_DIR` replaces it outright. The end-to-end tests set it to a
/// scratch directory, so a test run neither reads nor rewrites the user's
/// config.json, and its instance socket does not find the user's own running
/// pg-gui (which would otherwise be activated, and the test launch exit).
pub fn dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(CONFIG_DIR_VAR).filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    dirs::config_dir().map(|dir| dir.join("pg-gui"))
}

/// Environment variable overriding [`dir`].
pub const CONFIG_DIR_VAR: &str = "PG_GUI_CONFIG_DIR";

/// Where the config file lives; `None` when the platform has no config
/// directory.
pub fn path() -> Option<PathBuf> {
    dir().map(|dir| dir.join("config.json"))
}

pub fn load() -> Config {
    try_load().unwrap_or_default()
}

/// Like [`load`], but `None` when the file is missing or doesn't parse
/// (e.g. a half-saved external edit), so the caller can keep the current
/// in-memory config instead of falling back to defaults.
pub fn try_load() -> Option<Config> {
    let text = std::fs::read_to_string(path()?).ok()?;
    let mut config: Config = serde_json::from_str(&text).ok()?;
    // Migrate a pre-tabs config: its single script becomes the only tab.
    if config.tabs.is_empty() && (!config.script.is_empty() || config.script_file.is_some()) {
        config.tabs.push(ScriptTab {
            script: std::mem::take(&mut config.script),
            file: config.script_file.take(),
            disk_time: None,
        });
    }
    Some(config)
}

/// The config file's last modification time; `None` when it doesn't
/// exist. Used to detect external edits.
pub fn modified_time() -> Option<std::time::SystemTime> {
    path()?.metadata().ok()?.modified().ok()
}

pub fn save(config: &Config) {
    let Some(path) = path() else { return };
    // Write to a sibling temp file and rename it into place, so a crash
    // mid-write can't leave a truncated config.json (which `try_load`
    // would silently replace with defaults on the next launch).
    let tmp = path.with_extension("json.tmp");
    let result = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            std::fs::write(
                &tmp,
                serde_json::to_string_pretty(config).unwrap_or_default(),
            )
        })
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(err) = result {
        tracing::error!("failed to save config to {}: {err}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_params_round_trip_and_prune_oldest() {
        let mut config = Config::default();
        config.remember_params(
            "file:/a.sql",
            [
                (
                    "name:status".to_string(),
                    params::Value::Text("shipped".into()),
                ),
                ("$2@00ff".to_string(), params::Value::Null),
            ],
        );
        config.remember_params(
            "untitled:Prod",
            [("name:since".to_string(), params::Value::Sql("now()".into()))],
        );
        let json = serde_json::to_string(&config).unwrap();
        assert!(
            json.contains(r#"{"mode":"text","text":"shipped"}"#),
            "{json}"
        );
        assert!(json.contains(r#"{"mode":"null"}"#), "{json}");
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.param_values, config.param_values);
        assert_eq!(
            back.remembered_param("untitled:Prod", "name:since"),
            Some(params::Value::Sql("now()".into()))
        );
        assert_eq!(back.remembered_param("file:/b.sql", "name:status"), None);

        // Re-remembering refreshes a value's stamp, so it outlives older ones.
        config.remember_params(
            "file:/a.sql",
            [(
                "name:status".to_string(),
                params::Value::Text("open".into()),
            )],
        );
        let filler = (0..PARAM_VALUES_CAP - 1)
            .map(|n| (format!("name:p{n}"), params::Value::Null))
            .collect::<Vec<_>>();
        config.remember_params("file:/big.sql", filler);
        let total: usize = config.param_values.values().map(BTreeMap::len).sum();
        assert_eq!(total, PARAM_VALUES_CAP);
        assert_eq!(config.remembered_param("file:/a.sql", "$2@00ff"), None);
        assert_eq!(config.remembered_param("untitled:Prod", "name:since"), None);
        assert!(!config.param_values.contains_key("untitled:Prod"));
        assert_eq!(
            config.remembered_param("file:/a.sql", "name:status"),
            Some(params::Value::Text("open".into()))
        );
    }

    #[test]
    fn recent_connections_accept_legacy_strings_and_named_objects() {
        let json = r#"{
            "recent_connections": [
                "postgres://a@localhost/db",
                { "name": "Prod", "url": "postgres://b@remote/db" }
            ]
        }"#;
        let config: Config = serde_json::from_str(json).unwrap();
        assert_eq!(config.recent_connections.len(), 2);
        assert_eq!(config.recent_connections[0].name, "");
        assert_eq!(
            config.recent_connections[0].url,
            "postgres://a@localhost/db"
        );
        assert_eq!(config.recent_connections[1].name, "Prod");
        assert_eq!(config.recent_connections[1].url, "postgres://b@remote/db");
    }

    #[test]
    fn maximized_round_trips_and_is_omitted_when_none() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.maximized, None);
        let json = serde_json::to_value(&config).unwrap();
        assert!(json.get("maximized").is_none());

        let config: Config = serde_json::from_str(r#"{"maximized": "results"}"#).unwrap();
        assert_eq!(config.maximized, Some(Maximized::Results));
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["maximized"], "results");
    }

    #[test]
    fn format_on_save_defaults_on_when_absent() {
        // The flag used to default off; a config written before the flip
        // (or by anyone who never touched it) must come back formatting.
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(config.format_on_save);
        // An explicit value is respected.
        let off: Config = serde_json::from_str(r#"{"format_on_save": false}"#).unwrap();
        assert!(!off.format_on_save);
    }

    #[test]
    fn parked_tabs_round_trip_and_default_empty() {
        // A config written before the field existed loads with no parks.
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(config.parked_tabs.is_empty());
        // An empty map is left out of the file entirely.
        assert!(
            !serde_json::to_string(&config)
                .unwrap()
                .contains("parked_tabs")
        );

        let mut config = Config::default();
        config.parked_tabs.insert(
            "Prod".to_string(),
            ParkedWorkspace {
                tabs: vec![
                    ScriptTab {
                        script: "select 1;".to_string(),
                        file: None,
                        disk_time: None,
                    },
                    ScriptTab {
                        script: "select 2;".to_string(),
                        file: Some(PathBuf::from("/tmp/two.sql")),
                        disk_time: None,
                    },
                ],
                active_tab: 1,
            },
        );
        let back: Config = serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert!(back.parked_tabs == config.parked_tabs);
    }

    /// A park written before whole workspaces were parked — a list of
    /// untitled scripts with their slots — loads as untitled tabs in slot
    /// order.
    #[test]
    fn legacy_parked_tabs_migrate() {
        let config: Config = serde_json::from_str(
            r#"{"parked_tabs": {"Prod": [
                {"script": "select 2;", "index": 3},
                {"script": "select 1;", "index": 0}
            ]}}"#,
        )
        .unwrap();
        let parked = &config.parked_tabs["Prod"];
        let scripts: Vec<&str> = parked.tabs.iter().map(|t| t.script.as_str()).collect();
        assert_eq!(scripts, ["select 1;", "select 2;"]);
        assert!(parked.tabs.iter().all(|t| t.file.is_none()));
        assert_eq!(parked.active_tab, 0);
    }

    #[test]
    fn connection_key_is_the_name_when_there_is_one() {
        let named = RecentConnection {
            name: "Prod".to_string(),
            url: "postgres://a@localhost/db".to_string(),
        };
        assert_eq!(named.key(), "Prod");
        let unnamed = RecentConnection {
            name: String::new(),
            url: "postgres://a@localhost/db".to_string(),
        };
        assert_eq!(unnamed.key(), "postgres://a@localhost/db");
    }

    #[test]
    fn autocommit_defaults_on_when_absent() {
        // A config from before the field existed must come back autocommit ON.
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(config.autocommit);
        // An explicit value is respected.
        let off: Config = serde_json::from_str(r#"{"autocommit": false}"#).unwrap();
        assert!(!off.autocommit);
    }
}
