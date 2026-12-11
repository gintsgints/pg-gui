//! Connections: the title-bar picker, the new/edit dialog and its live test,
//! and switching — which parks one connection's tabs, sessions and output
//! and brings back the next one's.

use std::fmt::Write as _;
use std::rc::Rc;

use gpui::Subscription;
use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, Hsla, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, IconName, IndexPath, WindowExt as _,
    button::{Button, ButtonVariants as _},
    combobox::{ComboboxEvent, ComboboxState},
    h_flex,
    input::{Input, InputEvent, InputState},
    searchable_list::{SearchableListItem, SearchableVec},
    v_flex,
};

use crate::app::{
    Activity, PgGuiApp, Workspace, default_conn, mask_credentials, percent_decode, percent_encode,
    record_recent,
};
use crate::{Connect, CopyConnection, EditConnection, NewConnection, config, db};

/// One entry of the title-bar connection combobox: a recent connection,
/// shown by its saved name (or masked url when unnamed) and identified by
/// its [`config::connection_key`], so two entries pointing at the same
/// server stay distinguishable.
#[derive(Clone)]
pub(super) struct ConnectionItem {
    key: SharedString,
    label: SharedString,
}

impl SearchableListItem for ConnectionItem {
    type Value = SharedString;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &SharedString {
        &self.key
    }
}

/// The combobox items for the current recent-connections list, most recent
/// first — the same order as the Connection ▸ Recent menu. A connection in
/// `marks` carries its mark after the name, so a parked connection with work
/// going on shows it in the list.
fn connection_items(
    recents: &[config::RecentConnection],
    marks: &[(String, &'static str)],
) -> SearchableVec<ConnectionItem> {
    SearchableVec::new(
        recents
            .iter()
            .map(|c| {
                let name = if c.name.is_empty() {
                    mask_credentials(&c.url)
                } else {
                    c.name.clone()
                };
                let label = match marks.iter().find(|(key, _)| key == c.key()) {
                    Some((_, mark)) => format!("{name}  {mark}"),
                    None => name,
                };
                ConnectionItem {
                    key: c.key().to_string().into(),
                    label: label.into(),
                }
            })
            .collect::<Vec<_>>(),
    )
}

/// The picker's mark for a parked connection's activity: work in flight,
/// or an open transaction. A finished run leaves no mark there — the status
/// bar reports it.
fn activity_mark(activity: Activity) -> Option<&'static str> {
    match activity {
        Activity::Running(_) => Some("⟳ running"),
        Activity::Txn(_) => Some("● open transaction"),
        Activity::Finished(_) => None,
    }
}

/// The Test Connection outcome, shown inline in the New Connection dialog
/// as green ("succeeded") or red ("failed: …") text.
enum ConnectionTest {
    /// No test run yet — nothing is shown.
    Idle,
    Testing,
    Ok,
    Failed(SharedString),
}

/// The connection string the dialog's fields add up to: shown with the
/// password starred, and copied in full by the button beside it.
struct ConnectionPreview {
    url: String,
    masked: SharedString,
}

impl ConnectionPreview {
    fn new(parts: &ConnectionParts) -> Self {
        Self {
            url: parts.to_url(),
            masked: parts.to_masked_url().into(),
        }
    }
}

impl Render for ConnectionPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let url = self.url.clone();
        h_flex()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_sm()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(self.masked.clone()),
            )
            .child(
                Button::new("copy-connection-string")
                    .ghost()
                    .icon(IconName::Copy)
                    .tooltip("Copy connection string")
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                    }),
            )
    }
}

impl Render for ConnectionTest {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (text, color): (SharedString, Hsla) = match self {
            ConnectionTest::Idle => return div(),
            ConnectionTest::Testing => ("Testing connection…".into(), cx.theme().muted_foreground),
            ConnectionTest::Ok => ("Connection succeeded".into(), cx.theme().green),
            ConnectionTest::Failed(message) => (message.clone(), cx.theme().red),
        };
        // `w_full` keeps a long failure message wrapping within the dialog
        // instead of stretching it wider than the window.
        div().w_full().text_sm().text_color(color).child(text)
    }
}

/// The individual pieces of a `PostgreSQL` connection, edited as separate
/// fields in the New Connection dialog and recombined into a URL.
#[derive(Default, Debug, PartialEq)]
struct ConnectionParts {
    host: String,
    port: String,
    database: String,
    user: String,
    password: String,
    /// The session's `search_path`, comma-separated (`app,public`); empty
    /// leaves the server's default. Carried in the URL as the libpq
    /// `options=-c search_path=…` parameter, so every connection opened
    /// from the string — query sessions, the browser, the language server's
    /// search-path probe, the debugger — starts on it.
    schema: String,
    /// The `options` tokens other than the `search_path` setting, kept so an
    /// edit through the fields does not drop them.
    options: Vec<String>,
    /// The URL's other query parameters (`sslmode=require`, …), still
    /// percent-encoded, kept verbatim for the same reason.
    params: Vec<String>,
}

/// The six text inputs of the New Connection dialog, grouped so their
/// current values can be read back into [`ConnectionParts`] in one place.
/// The `options` and other query parameters have no field: they ride along
/// in `extra`, taken from the URL the form was seeded from.
#[derive(Clone)]
struct ConnectionFields {
    host: Entity<InputState>,
    port: Entity<InputState>,
    database: Entity<InputState>,
    schema: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    extra: Rc<(Vec<String>, Vec<String>)>,
}

/// Everything the New / Edit Connection dialog is built over: the name box,
/// the connection fields, the read-only connection-string preview, the
/// Test Connection result, and the key of the recent entry being edited
/// (`None` for a new connection).
#[derive(Clone)]
struct ConnectionForm {
    name: Entity<InputState>,
    fields: ConnectionFields,
    preview: Entity<ConnectionPreview>,
    test_status: Entity<ConnectionTest>,
    replacing: Option<String>,
}

impl ConnectionFields {
    fn as_array(&self) -> [Entity<InputState>; 6] {
        [
            self.host.clone(),
            self.port.clone(),
            self.database.clone(),
            self.schema.clone(),
            self.user.clone(),
            self.password.clone(),
        ]
    }

    /// Snapshot the fields; everything but the password is trimmed (a
    /// password may legitimately contain leading/trailing spaces).
    fn read(&self, cx: &App) -> ConnectionParts {
        let (options, params) = (*self.extra).clone();
        ConnectionParts {
            host: self.host.read(cx).value().trim().to_string(),
            port: self.port.read(cx).value().trim().to_string(),
            database: self.database.read(cx).value().trim().to_string(),
            user: self.user.read(cx).value().trim().to_string(),
            password: self.password.read(cx).value().to_string(),
            schema: self.schema.read(cx).value().trim().to_string(),
            options,
            params,
        }
    }
}

impl ConnectionParts {
    /// Split a `postgres://user:password@host:port/database` URL into its
    /// fields. A string that is not in URL form (e.g. key-value) yields
    /// empty fields, leaving the dialog for the user to fill in.
    fn parse(conn: &str) -> Self {
        let Some((_, rest)) = conn.split_once("://") else {
            return Self::default();
        };
        let rest = rest.split('#').next().unwrap_or_default();
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };

        let mut parts = Self {
            database: percent_decode(path),
            ..Self::default()
        };
        for param in query.split('&').filter(|param| !param.is_empty()) {
            match param.split_once('=') {
                Some(("options", value)) => parts.parse_options(&percent_decode(value)),
                _ => parts.params.push(param.to_string()),
            }
        }

        let (userinfo, hostport) = match authority.rfind('@') {
            Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
            None => (None, authority),
        };
        if let Some(userinfo) = userinfo {
            match userinfo.split_once(':') {
                Some((user, password)) => {
                    parts.user = percent_decode(user);
                    parts.password = percent_decode(password);
                }
                None => parts.user = percent_decode(userinfo),
            }
        }
        // A bracketed IPv6 host keeps its own colons; only a trailing
        // `:port` after the closing bracket (or on a bare host) is the port.
        match hostport.rsplit_once(':') {
            Some((host, port)) if !host.ends_with(']') => {
                parts.host = host.to_string();
                parts.port = port.to_string();
            }
            _ => parts.host = hostport.to_string(),
        }
        parts
    }

    /// Split a libpq `options` value into its tokens, lifting a
    /// `search_path` setting (`-c search_path=…`, `-csearch_path=…` or
    /// `--search_path=…`) into [`Self::schema`] and keeping the rest.
    fn parse_options(&mut self, options: &str) {
        let mut tokens = options.split_whitespace();
        while let Some(token) = tokens.next() {
            let setting = match token {
                "-c" => {
                    let Some(next) = tokens.next() else {
                        self.options.push(token.to_string());
                        continue;
                    };
                    next
                }
                _ => token
                    .strip_prefix("--")
                    .or_else(|| token.strip_prefix("-c"))
                    .unwrap_or(token),
            };
            match setting.strip_prefix("search_path=") {
                Some(path) => self.schema = path.to_string(),
                None if token == "-c" => {
                    self.options.push(token.to_string());
                    self.options.push(setting.to_string());
                }
                None => self.options.push(token.to_string()),
            }
        }
    }

    /// Recombine the fields into a `postgres://` URL, percent-encoding the
    /// credential and database segments. The schema goes back into `options`
    /// with the whitespace dropped, since a space would split the setting
    /// into two server arguments (`app, public` becomes `app,public`).
    fn to_url(&self) -> String {
        self.build_url(&percent_encode(&self.password))
    }

    /// [`Self::to_url`] with the password shown as stars, for display.
    fn to_masked_url(&self) -> String {
        self.build_url(if self.password.is_empty() { "" } else { "****" })
    }

    /// The URL, with `password` (already encoded, empty for none) put in
    /// verbatim.
    fn build_url(&self, password: &str) -> String {
        let mut url = String::from("postgres://");
        if !self.user.is_empty() {
            url.push_str(&percent_encode(&self.user));
            if !password.is_empty() {
                url.push(':');
                url.push_str(password);
            }
            url.push('@');
        }
        url.push_str(&self.host);
        if !self.port.is_empty() {
            url.push(':');
            url.push_str(&self.port);
        }
        url.push('/');
        url.push_str(&percent_encode(&self.database));

        let mut options = self.options.clone();
        let schema: String = self.schema.split_whitespace().collect();
        if !schema.is_empty() {
            options.push("-c".to_string());
            options.push(format!("search_path={schema}"));
        }
        let mut params = Vec::new();
        if !options.is_empty() {
            params.push(format!(
                "options={}",
                encode_query_value(&options.join(" "))
            ));
        }
        params.extend(self.params.iter().cloned());
        if !params.is_empty() {
            url.push('?');
            url.push_str(&params.join("&"));
        }
        url
    }
}

/// Percent-encode a URL query value: everything but the unreserved
/// characters (and `,`, which a search path is full of and a query value
/// may hold as-is).
fn encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b',') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// A connection-dialog input under its muted label.
fn labeled_input(label: &str, input: &Entity<InputState>, cx: &App) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(label.to_string()),
        )
        .child(Input::new(input))
}

impl PgGuiApp {
    /// The [`config::connection_key`] the active connection is filed under:
    /// the name of its recent entry, or the connection string when it has no
    /// entry (or an unnamed one). The head of the list wins, which is the
    /// entry last connected to, so two connections sharing a url resolve to
    /// the one the user actually picked.
    pub(in crate::app) fn active_key(config: &config::Config) -> String {
        config
            .recent_connections
            .iter()
            .find(|c| c.url == config.connection_string)
            .map_or_else(|| config.connection_string.clone(), |c| c.key().to_string())
    }

    /// Create the title-bar connection combobox, selecting the active
    /// connection (at the head of the recent list), and the subscription
    /// that connects to whatever gets picked from it.
    pub(in crate::app) fn build_connection_combo(
        config: &config::Config,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        Entity<ComboboxState<SearchableVec<ConnectionItem>>>,
        Subscription,
    ) {
        let connections = cx.new(|cx| {
            ComboboxState::new(
                connection_items(&config.recent_connections, &[]),
                vec![IndexPath::default()],
                window,
                cx,
            )
            .searchable(true)
        });
        let subscription = cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ComboboxEvent<SearchableVec<ConnectionItem>>, window, cx| {
                if let ComboboxEvent::Confirm(values) = event
                    && let Some(key) = values.first()
                    && let Some((url, name)) = this
                        .config
                        .recent_connections
                        .iter()
                        .find(|c| c.key() == key.as_ref())
                        .map(|c| (c.url.clone(), c.name.clone()))
                {
                    this.apply_connection(&url, &name, None, window, cx);
                }
            },
        );
        (connections, subscription)
    }

    /// Mirror `config.recent_connections` into the title-bar combobox and
    /// mark the active connection selected.
    pub(in crate::app) fn sync_connection_combo(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let marks = self.connection_marks();
        let items = connection_items(&self.config.recent_connections, &marks);
        self.combo_marks = marks;
        let active = Self::active_key(&self.config);
        let selected = self
            .config
            .recent_connections
            .iter()
            .position(|c| c.key() == active)
            .map(|row| IndexPath::default().row(row));
        self.connections.update(cx, |state, cx| {
            state.set_items(items, window, cx);
            state.set_selected_indices(selected, window, cx);
        });
    }

    /// Connection ▸ New Connection…: open the connection form on a fresh
    /// default connection to fill in.
    pub(in crate::app) fn new_connection(
        &mut self,
        _: &NewConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_connection_form("New connection", &default_conn(), "", None, window, cx);
    }

    /// Connection ▸ Edit Connection…: open the connection form seeded with
    /// the current connection's details, to update it in place.
    pub(in crate::app) fn edit_connection(
        &mut self,
        _: &EditConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = self.config.connection_string.clone();
        // Seed the name from the matching recent entry, so an already-named
        // connection shows its name. Its key goes along as the entry being
        // edited, so a new name replaces that entry rather than adding one.
        let key = Self::active_key(&self.config);
        let name = self
            .config
            .recent_connections
            .iter()
            .find(|c| c.key() == key)
            .map_or(String::new(), |c| c.name.clone());
        self.open_connection_form("Edit connection", &url, &name, Some(key), window, cx);
    }

    /// Connection ▸ Copy Connection…: open the connection form seeded with
    /// the current connection's details, saved as a new entry. A named
    /// connection's copy is seeded `<name> (copy)`, since connections are
    /// keyed by name and the original name would overwrite the original.
    pub(in crate::app) fn copy_connection(
        &mut self,
        _: &CopyConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = self.config.connection_string.clone();
        let key = Self::active_key(&self.config);
        let name = self
            .config
            .recent_connections
            .iter()
            .find(|c| c.key() == key && !c.name.is_empty())
            .map_or(String::new(), |c| format!("{} (copy)", c.name));
        self.open_connection_form("Copy connection", &url, &name, None, window, cx);
    }

    /// Build the field inputs seeded from `seed_url`/`seed_name`, wire up the
    /// live connection-string preview, and show the connection dialog titled
    /// `title`. Shared by New, Edit and Copy Connection; `replacing` is
    /// the key of the entry being edited, `None` for a new connection.
    fn open_connection_form(
        &mut self,
        title: &'static str,
        seed_url: &str,
        seed_name: &str,
        replacing: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let parts = ConnectionParts::parse(seed_url);
        let mut field = |value: String, placeholder: &str, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let name = field(seed_name.to_string(), "My database (optional)", cx);
        let fields = ConnectionFields {
            host: field(parts.host, "localhost", cx),
            port: field(parts.port, "5432", cx),
            database: field(parts.database, "postgres", cx),
            schema: field(parts.schema, "server default", cx),
            user: field(parts.user, "postgres", cx),
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .default_value(parts.password)
            }),
            extra: Rc::new((parts.options, parts.params)),
        };
        let preview = cx.new(|cx| ConnectionPreview::new(&fields.read(cx)));
        let test_status = cx.new(|_| ConnectionTest::Idle);

        self.connection_dialog_subs =
            Self::wire_connection_sync(&fields, &preview, &test_status, window, cx);

        Self::open_connection_dialog(
            title,
            ConnectionForm {
                name,
                fields,
                preview,
                test_status,
                replacing,
            },
            window,
            cx,
        );
    }

    /// Keep the connection-string preview in step with the fields: every
    /// field edit recomputes it and drops a stale Test Connection result.
    /// Returns the subscriptions, which the caller keeps alive for the
    /// dialog's lifetime.
    fn wire_connection_sync(
        fields: &ConnectionFields,
        preview: &Entity<ConnectionPreview>,
        test_status: &Entity<ConnectionTest>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        fields
            .as_array()
            .iter()
            .map(|input| {
                let (fields, preview, test_status) =
                    (fields.clone(), preview.clone(), test_status.clone());
                cx.subscribe_in(input, window, move |_, _, event: &InputEvent, _, cx| {
                    if !matches!(event, InputEvent::Change) {
                        return;
                    }
                    let parts = fields.read(cx);
                    preview.update(cx, |preview, cx| {
                        *preview = ConnectionPreview::new(&parts);
                        cx.notify();
                    });
                    test_status.update(cx, |status, cx| {
                        if !matches!(status, ConnectionTest::Idle) {
                            *status = ConnectionTest::Idle;
                            cx.notify();
                        }
                    });
                })
            })
            .collect()
    }

    /// Build and show the connection dialog for the given title over the
    /// state in `form`.
    fn open_connection_dialog(
        title: &'static str,
        form: ConnectionForm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let ConnectionForm {
                name,
                fields,
                preview,
                test_status,
                replacing,
            } = form.clone();
            let connect = {
                let (app, name, fields) = (app.clone(), name.clone(), fields.clone());
                move |window: &mut Window, cx: &mut App| {
                    let url = fields.read(cx).to_url();
                    let name = name.read(cx).value().trim().to_string();
                    window.close_dialog(cx);
                    app.update(cx, |this, cx| {
                        this.apply_connection(&url, &name, replacing.as_deref(), window, cx);
                    })
                    .ok();
                }
            };
            let test = {
                let (app, fields, test_status) = (app.clone(), fields.clone(), test_status.clone());
                move |cx: &mut App| {
                    let url = fields.read(cx).to_url();
                    let status = test_status.clone();
                    app.update(cx, |_, cx| Self::run_connection_test(url, status, cx))
                        .ok();
                }
            };
            let labeled = labeled_input;
            dialog.title(title).w(px(520.)).child(
                v_flex()
                    .gap_4()
                    .pb_2()
                    .child(labeled("Name", &name, cx))
                    .child(
                        h_flex()
                            .gap_3()
                            .child(div().flex_1().child(labeled("Host", &fields.host, cx)))
                            .child(div().w(px(120.)).child(labeled("Port", &fields.port, cx))),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .child(labeled("Database", &fields.database, cx)),
                            )
                            .child(div().flex_1().child(labeled(
                                "Schema (search_path)",
                                &fields.schema,
                                cx,
                            ))),
                    )
                    .child(labeled("Username", &fields.user, cx))
                    .child(labeled("Password", &fields.password, cx))
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Connection string"),
                            )
                            .child(preview),
                    )
                    .child(test_status)
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(Button::new("cancel").label("Cancel").on_click(
                                |_, window, cx| {
                                    window.close_dialog(cx);
                                },
                            ))
                            .child(
                                Button::new("test")
                                    .outline()
                                    .label("Test Connection")
                                    .on_click(move |_, _, cx| test(cx)),
                            )
                            .child(
                                Button::new("connect")
                                    .primary()
                                    .label("Connect")
                                    .on_click(move |_, window, cx| connect(window, cx)),
                            ),
                    ),
            )
        });
    }

    /// Try to open a connection with `url` in the background and report the
    /// outcome through `status`, which the New Connection dialog renders as
    /// green ("succeeded") or red ("failed: …") text — feedback without
    /// leaving the dialog.
    fn run_connection_test(url: String, status: Entity<ConnectionTest>, cx: &mut Context<Self>) {
        status.update(cx, |status, cx| {
            *status = ConnectionTest::Testing;
            cx.notify();
        });
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_spawn(async move { db::test_connection(&url) })
                .await;
            status.update(cx, |status, cx| {
                *status = match result {
                    Ok(()) => ConnectionTest::Ok,
                    Err(err) => ConnectionTest::Failed(
                        format!(
                            "Connection failed: {}",
                            err.lines().next().unwrap_or_default()
                        )
                        .into(),
                    ),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Connection ▸ Recent ▸ …: reconnect to a previously used connection.
    pub(in crate::app) fn connect_recent(
        &mut self,
        action: &Connect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_connection(&action.url, &action.name, None, window, cx);
    }

    /// Park the tabs of `previous` whole — editors, sessions, output and the
    /// connection's log — and bring back whatever `key` last had. Both are
    /// [`config::connection_key`]s, not urls. Nothing is torn down: a run in
    /// flight on a parked tab keeps going and reports into it, and an open
    /// transaction stays open for Commit or Rollback on return.
    pub(in crate::app) fn swap_connection_tabs(
        &mut self,
        previous: &str,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_id = self.tabs.get(self.active_tab).map(|tab| tab.id);
        // An empty previous connection has no park to be filed under (and
        // could never be selected again to get them back), so its tabs simply
        // carry over and keep the selection.
        let carried = previous.is_empty();
        if !carried {
            self.park_workspace(previous);
        }
        let restored = self.restore_workspace(key, window, cx);
        if self.tabs.is_empty() {
            self.add_tab(String::new(), None, window, cx);
        }
        let ix = if carried {
            active_id.and_then(|id| self.tab_index_by_id(id))
        } else {
            restored
        };
        // A tab parked across a save of its file — from the same file's tab
        // on another connection, or another editor — is behind the disk now.
        self.check_tab_files(window, cx);
        self.activate_tab(ix.unwrap_or(0), window, cx);
    }

    /// Take every tab off the tab bar, with the connection's log, and file
    /// them under `key`; their scripts go to `config.parked_tabs`.
    fn park_workspace(&mut self, key: &str) {
        // The mirror's mtimes are otherwise only synced on save.
        for (cfg, tab) in self.config.tabs.iter_mut().zip(&self.tabs) {
            cfg.disk_time = tab.disk_time;
        }
        let mut tabs = std::mem::take(&mut self.tabs);
        let mut scripts = std::mem::take(&mut self.config.tabs);
        let mut log = std::mem::take(&mut self.conn_log);
        let mut active_tab = self.active_tab.min(tabs.len().saturating_sub(1));
        self.active_tab = 0;
        // The active connection never holds a park, so there is normally
        // nothing here; should there be, its tabs go first rather than lost.
        if let Some(stale) = self.workspaces.remove(key) {
            let stale_scripts = self.config.parked_tabs.remove(key).map(|p| p.tabs);
            if let Some(mut stale_scripts) = stale_scripts.filter(|s| s.len() == stale.tabs.len()) {
                active_tab += stale.tabs.len();
                stale_scripts.append(&mut scripts);
                scripts = stale_scripts;
                let mut stale_tabs = stale.tabs;
                stale_tabs.append(&mut tabs);
                tabs = stale_tabs;
                log.extend(stale.log);
            }
        }
        self.config.parked_tabs.insert(
            key.to_string(),
            config::ParkedWorkspace {
                tabs: scripts,
                active_tab,
            },
        );
        self.workspaces.insert(
            key.to_string(),
            Workspace {
                tabs,
                active_tab,
                log,
                outcome: None,
            },
        );
    }

    /// Append the tabs parked under `key` to the tab bar: the live ones when
    /// the connection was parked during this run, otherwise new tabs built
    /// from the scripts in `config.parked_tabs`. Returns the index of the tab
    /// that was selected when they were parked.
    fn restore_workspace(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let parked = self.config.parked_tabs.remove(key);
        let offset = self.tabs.len();
        if let Some(workspace) = self.workspaces.remove(key) {
            if workspace.tabs.is_empty() {
                return None;
            }
            // The mirror is index-aligned with the live tabs; should an
            // external edit have broken that, the live buffers are the truth.
            let scripts = match parked {
                Some(parked) if parked.tabs.len() == workspace.tabs.len() => parked.tabs,
                _ => workspace
                    .tabs
                    .iter()
                    .map(|tab| config::ScriptTab {
                        script: tab.editor.read(cx).value().to_string(),
                        file: tab.path.clone(),
                        disk_time: tab.disk_time,
                    })
                    .collect(),
            };
            let active = workspace.active_tab.min(workspace.tabs.len() - 1);
            self.tabs.extend(workspace.tabs);
            self.config.tabs.extend(scripts);
            self.conn_log.extend(workspace.log);
            return Some(offset + active);
        }
        let parked = parked.filter(|parked| !parked.tabs.is_empty())?;
        let active = parked.active_tab.min(parked.tabs.len() - 1);
        for mut script in parked.tabs {
            // A file deleted meanwhile leaves its text in an untitled tab,
            // as at launch.
            if script.file.as_ref().is_some_and(|path| !path.exists()) {
                script.file = None;
            }
            let id = self.next_tab_id;
            self.next_tab_id += 1;
            let tab = Self::build_tab(
                &script,
                Self::launch_baseline(&script),
                id,
                self.config.autocommit,
                window,
                cx,
            );
            if let Some(client) = &self.lsp {
                Self::set_sql_features(&tab.editor, tab.is_sql(), Some(client), cx);
            }
            self.tabs.push(tab);
            self.config.tabs.push(script);
        }
        Some(offset + active)
    }

    /// Bring the tabs parked under `key` onto the tab bar without touching
    /// the tabs already there. Renaming the connection we are on onto a name
    /// some other entry held takes that name's park over, and the active
    /// connection never holds one — so those tabs have to come home or they
    /// become unreachable. Their sessions were opened on the other entry's
    /// server, so they are dropped.
    fn adopt_parked_tabs(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let first = self.tabs.len();
        if self.restore_workspace(key, window, cx).is_none() {
            return;
        }
        self.drop_sessions(first..self.tabs.len(), window, cx);
        cx.notify();
    }

    /// Drop the sessions of the tabs in `range`, cancelling whatever runs on
    /// them; open transactions roll back as their connections close. The
    /// bumped epoch makes work still in flight discard its session when it
    /// returns, since that session belongs to a server the tab has left.
    pub(in crate::app) fn drop_sessions(
        &mut self,
        range: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for ix in range {
            let tab = &mut self.tabs[ix];
            if let Some(token) = tab.cancel.take() {
                Self::cancel_in_background(token, window, cx);
            }
            tab.epoch += 1;
            tab.session = None;
            tab.running = false;
            tab.progress = None;
            tab.result.has_more = false;
        }
    }

    /// The parked connections with something to report, in the order of the
    /// recent list (the picker's), then any it no longer holds by key.
    pub(in crate::app) fn background_activity(&self) -> Vec<(String, Activity)> {
        let mut found: Vec<(String, Activity)> = self
            .workspaces
            .iter()
            .filter_map(|(key, workspace)| Some((key.clone(), workspace.activity()?)))
            .collect();
        let rank = |key: &str| {
            self.config
                .recent_connections
                .iter()
                .position(|c| c.key() == key)
                .unwrap_or(usize::MAX)
        };
        found.sort_by(|(a, _), (b, _)| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
        found
    }

    /// The picker marks the parked connections' activity calls for.
    pub(in crate::app) fn connection_marks(&self) -> Vec<(String, &'static str)> {
        self.background_activity()
            .into_iter()
            .filter_map(|(key, activity)| Some((key, activity_mark(activity)?)))
            .collect()
    }

    /// Switch to the saved connection with `key`, as picking it from the
    /// Recent menu does. A key no longer in the recent list is a no-op.
    pub(in crate::app) fn switch_to_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((url, name)) = self
            .config
            .recent_connections
            .iter()
            .find(|c| c.key() == key)
            .map(|c| (c.url.clone(), c.name.clone()))
        else {
            return;
        };
        self.apply_connection(&url, &name, None, window, cx);
    }

    /// How a connection key reads in a message: the saved name, or the
    /// masked url of an unnamed connection (whose key is its url).
    pub(in crate::app) fn key_label(&self, key: &str) -> String {
        if self.config.recent_connections.iter().any(|c| c.name == key) {
            key.to_string()
        } else {
            mask_credentials(key)
        }
    }

    /// How many tabs on the tab bar have work in flight or an open
    /// transaction — what re-pointing the connection would end.
    fn tabs_busy(&self) -> usize {
        self.tabs
            .iter()
            .filter(|tab| tab.running || tab.session.as_ref().is_some_and(db::Session::in_txn))
            .count()
    }

    /// Switch to `url` (saved under `name`, which may be empty). Selecting a
    /// different connection parks this one's tabs with their sessions; an
    /// edit of the connection we are on (`replacing` is the recent entry it
    /// started from) keeps the tabs, but when it changes the url their
    /// sessions point at the old server and have to go — so that asks first
    /// if any of them is running or inside a transaction.
    fn apply_connection(
        &mut self,
        url: &str,
        name: &str,
        replacing: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if url.is_empty() {
            return;
        }
        let previous = Self::active_key(&self.config);
        let key = record_recent(
            &mut self.config.recent_connections.clone(),
            url,
            name,
            replacing,
        );
        let switching = key != previous && replacing != Some(previous.as_str());
        let repointing = !switching && url != self.config.connection_string;
        let busy = self.tabs_busy();
        if repointing && busy > 0 {
            Self::prompt_repoint(busy, url, name, replacing, window, cx);
        } else {
            self.commit_connection(url, name, replacing, window, cx);
        }
    }

    /// Ask before re-pointing the connection we are on while `busy` of its
    /// tabs are running or holding a transaction open: the new url means new
    /// sessions, so those runs stop and those transactions roll back.
    fn prompt_repoint(
        busy: usize,
        url: &str,
        name: &str,
        replacing: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let message = if busy == 1 {
            "A tab is still running or has an open transaction. Applying the new connection \
             settings stops the run and rolls the transaction back."
                .to_string()
        } else {
            format!(
                "{busy} tabs are still running or have open transactions. Applying the new \
                 connection settings stops the runs and rolls the transactions back."
            )
        };
        let (url, name, replacing) = (
            url.to_string(),
            name.to_string(),
            replacing.map(str::to_string),
        );
        let app = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let apply = app.clone();
            let (url, name, replacing) = (url.clone(), name.clone(), replacing.clone());
            dialog.title("Connection in use").w(px(460.)).child(
                v_flex()
                    .gap_4()
                    .pb_2()
                    .child(div().text_sm().child(message.clone()))
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(Button::new("cancel").label("Cancel").on_click(
                                |_, window, cx| {
                                    window.close_dialog(cx);
                                },
                            ))
                            .child(
                                Button::new("apply")
                                    .danger()
                                    .label("Stop & Apply")
                                    .on_click(move |_, window, cx| {
                                        window.close_dialog(cx);
                                        apply
                                            .update(cx, |this, cx| {
                                                this.commit_connection(
                                                    &url,
                                                    &name,
                                                    replacing.as_deref(),
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                    }),
                            ),
                    ),
            )
        });
    }

    /// The switch itself: remember the connection, move the tabs, persist,
    /// and restart the language server so completions follow the new
    /// database's schema.
    fn commit_connection(
        &mut self,
        url: &str,
        name: &str,
        replacing: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = Self::active_key(&self.config);
        let repointed = url != self.config.connection_string;
        self.config.connection_string = url.to_string();
        let key = record_recent(&mut self.config.recent_connections, url, name, replacing);
        // Tabs belong to the connection they were opened under, so they
        // travel with it rather than with the window. The connection is
        // identified by its key: re-pointing or renaming the one we are on
        // leaves the tabs where they are.
        if key != previous && replacing != Some(previous.as_str()) {
            self.swap_connection_tabs(&previous, &key, window, cx);
        } else {
            if repointed {
                self.drop_sessions(0..self.tabs.len(), window, cx);
            }
            if key != previous {
                self.adopt_parked_tabs(&key, window, cx);
            }
        }
        self.save_config();
        self.refresh_menus(cx);
        self.sync_connection_combo(window, cx);
        self.restart_lsp(cx);
        if self.config.db_panel_visible {
            self.load_db_schemas(cx);
        } else {
            self.db_nodes.clear();
            self.db_expanded.clear();
        }
        let label = if name.is_empty() {
            mask_credentials(url)
        } else {
            name.to_string()
        };
        self.set_status(format!("Connecting to {label}"), cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnectionParts, connection_items};
    use crate::config::RecentConnection;
    use gpui_component::IndexPath;
    use gpui_component::searchable_list::{SearchableListDelegate as _, SearchableListItem as _};

    /// A marked connection carries its mark after its name; the item's
    /// value stays the bare key, so picking it still finds the connection.
    #[test]
    fn marked_connection_items_keep_their_key() {
        let recents = [
            RecentConnection {
                name: "prod".to_string(),
                url: "postgres://a@prod/db".to_string(),
            },
            RecentConnection {
                name: String::new(),
                url: "postgres://a:secret@dev/db".to_string(),
            },
        ];
        let items = connection_items(&recents, &[("prod".to_string(), "⟳ running")]);
        let items: Vec<_> = (0..2)
            .filter_map(|row| items.item(IndexPath::default().row(row)))
            .collect();
        assert_eq!(items[0].title().as_ref(), "prod  ⟳ running");
        assert_eq!(items[0].value().as_ref(), "prod");
        assert_eq!(items[1].title().as_ref(), "postgres://****:****@dev/db");
        assert_eq!(items[1].value().as_ref(), "postgres://a:secret@dev/db");
    }

    #[test]
    fn masked_url_stars_only_the_password() {
        let parts = ConnectionParts::parse("postgres://pgui:s%40cret@localhost:5433/pgui_test");
        assert_eq!(
            parts.to_masked_url(),
            "postgres://pgui:****@localhost:5433/pgui_test"
        );
        assert_eq!(
            parts.to_url(),
            "postgres://pgui:s%40cret@localhost:5433/pgui_test"
        );
        let no_password = ConnectionParts::parse("postgres://pgui@localhost/db");
        assert_eq!(no_password.to_masked_url(), "postgres://pgui@localhost/db");
    }

    #[test]
    fn schema_round_trips_through_options() {
        let parts = ConnectionParts::parse(
            "postgres://u:p@h:5433/db?options=-c%20search_path%3Dapp,public",
        );
        assert_eq!(parts.schema, "app,public");
        assert_eq!(parts.options, Vec::<String>::new());
        assert_eq!(
            parts.to_url(),
            "postgres://u:p@h:5433/db?options=-c%20search_path%3Dapp,public"
        );
    }

    #[test]
    fn schema_whitespace_is_dropped() {
        let parts = ConnectionParts {
            host: "h".into(),
            database: "db".into(),
            schema: " app, public ".into(),
            ..ConnectionParts::default()
        };
        assert_eq!(
            parts.to_url(),
            "postgres://h/db?options=-c%20search_path%3Dapp,public"
        );
    }

    #[test]
    fn no_schema_adds_no_query() {
        let url = "postgres://u@h:5432/db";
        assert_eq!(ConnectionParts::parse(url).to_url(), url);
    }

    /// Other options and query parameters survive an edit of the schema.
    #[test]
    fn other_options_and_params_are_kept() {
        let mut parts = ConnectionParts::parse(
            "postgres://h/db?sslmode=require&options=--search_path%3Dold%20-c%20work_mem%3D64MB",
        );
        assert_eq!(parts.schema, "old");
        assert_eq!(parts.options, ["-c", "work_mem=64MB"]);
        assert_eq!(parts.params, ["sslmode=require"]);

        parts.schema = "new".into();
        assert_eq!(
            parts.to_url(),
            "postgres://h/db?options=-c%20work_mem%3D64MB%20-c%20search_path%3Dnew&sslmode=require"
        );
        parts.schema.clear();
        assert_eq!(
            parts.to_url(),
            "postgres://h/db?options=-c%20work_mem%3D64MB&sslmode=require"
        );
    }

    /// The driver reads the options back as the server setting.
    #[test]
    fn driver_sees_search_path_option() {
        let parts = ConnectionParts {
            host: "h".into(),
            database: "db".into(),
            schema: "app".into(),
            ..ConnectionParts::default()
        };
        let config: postgres::Config = parts.to_url().parse().expect("valid url");
        assert_eq!(config.get_options(), Some("-c search_path=app"));
    }
}
