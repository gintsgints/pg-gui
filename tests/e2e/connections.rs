//! Connections: creating one through the New Connection dialog and switching
//! between saved ones from the Connection ▸ Recent menu.
//!
//! Every tab belongs to the connection it was opened under, untitled and
//! file-backed alike: switching away parks the whole tab bar (in
//! config.json's `parked_tabs`, under the outgoing connection's name) and
//! switching back brings it home with the same tab selected. No database
//! needed — both connections point at a port nothing listens on, which is
//! all a switch needs.

use serde_json::Value;

use crate::harness::{self, App, Field, Key, Mod};

const FIRST_URL: &str = "postgres://e2e@127.0.0.1:1/first";
const SECOND_URL: &str = "postgres://e2e@127.0.0.1:1/second";
const FIRST_SCRIPT: &str = "select 1 as on_first;";

/// Every tab's text, in tab-bar order.
fn scripts(config: &Value) -> Vec<&str> {
    config["tabs"]
        .as_array()
        .map(|tabs| tabs.iter().filter_map(|t| t["script"].as_str()).collect())
        .unwrap_or_default()
}

/// The scripts parked under the connection named `name`, in tab order.
fn parked(config: &Value, name: &str) -> Vec<String> {
    config["parked_tabs"][name]["tabs"]
        .as_array()
        .map(|tabs| {
            tabs.iter()
                .filter_map(|t| t["script"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Names of the saved connections, most recent first.
fn recent_names(config: &Value) -> Vec<&str> {
    config["recent_connections"]
        .as_array()
        .map(|c| c.iter().filter_map(|c| c["name"].as_str()).collect())
        .unwrap_or_default()
}

#[test]
fn recent_menu_switches_tabs() {
    let mut kept = String::new();
    let mut app = App::launch_prepared(|dir, seed| {
        let file = dir.join("kept.sql");
        std::fs::write(&file, "select 'kept';\n").expect("write seeded script");
        kept = file
            .canonicalize()
            .expect("canonicalize seeded script")
            .to_str()
            .expect("utf-8 temp path")
            .to_string();
        seed["connection_string"] = Value::from(FIRST_URL);
        seed["recent_connections"] = serde_json::json!([
            { "name": "first", "url": FIRST_URL },
            { "name": "second", "url": SECOND_URL },
        ]);
        seed["tabs"] = serde_json::json!([
            { "script": FIRST_SCRIPT, "file": null },
            { "script": "select 'kept';\n", "file": kept },
        ]);
        seed["active_tab"] = Value::from(1);
    });

    // Away from first: both its tabs, the file one included, are parked
    // under its name, and second starts on a blank tab.
    app.click_submenu("Connection", "Recent", "second");
    app.wait_for_config("first's tabs parked", |c| {
        c["connection_string"] == SECOND_URL
            && scripts(c) == [""]
            && parked(c, "first") == [FIRST_SCRIPT, "select 'kept';\n"]
    });
    assert_eq!(
        app.config()["parked_tabs"]["first"]["tabs"][1]["file"],
        kept.as_str(),
        "the file tab is parked with its file"
    );

    // Second's own script, typed into its blank tab.
    app.type_text("select 2 as on_second;");
    app.press(&[], Key::Escape);
    app.wait_for_config("the typed text on second", |c| {
        scripts(c) == ["select 2 as on_second;"]
    });

    // Back to first: its tabs return in order with the file tab selected,
    // and second's is parked.
    app.click_submenu("Connection", "Recent", "first");
    let config = app.wait_for_config("first's tabs restored", |c| {
        c["connection_string"] == FIRST_URL
            && scripts(c) == [FIRST_SCRIPT, "select 'kept';\n"]
            && parked(c, "second") == ["select 2 as on_second;"]
    });
    assert_eq!(config["active_tab"], 1, "the selected tab comes back");
    assert!(
        config["parked_tabs"].get("first").is_none(),
        "the active connection holds no park: {}",
        config["parked_tabs"]
    );

    // And second's comes back in turn.
    app.click_submenu("Connection", "Recent", "second");
    app.wait_for_config("second's tab restored", |c| {
        c["connection_string"] == SECOND_URL
            && scripts(c) == ["select 2 as on_second;"]
            && parked(c, "first") == [FIRST_SCRIPT, "select 'kept';\n"]
    });

    app.quit();
}

/// A park written before whole tab bars were parked — config.json's old
/// list of untitled scripts — still comes back when its connection is
/// selected.
#[test]
fn legacy_park_is_restored() {
    let mut app = App::launch_prepared(|_, seed| {
        seed["connection_string"] = Value::from(SECOND_URL);
        seed["recent_connections"] = serde_json::json!([
            { "name": "second", "url": SECOND_URL },
            { "name": "first", "url": FIRST_URL },
        ]);
        seed["tabs"] = serde_json::json!([{ "script": "select 2;", "file": null }]);
        seed["parked_tabs"] = serde_json::json!({
            "first": [{ "script": FIRST_SCRIPT, "index": 0 }],
        });
    });

    app.click_submenu("Connection", "Recent", "first");
    app.wait_for_config("first's legacy park restored", |c| {
        c["connection_string"] == FIRST_URL
            && scripts(c) == [FIRST_SCRIPT]
            && parked(c, "second") == ["select 2;"]
    });

    app.quit();
}

/// Work left running on a parked connection shows in the status bar, which
/// then reports how it ended and switches back there when clicked. The
/// "server" is a local socket that accepts connections and never answers, so
/// the run stays in its connection handshake until the socket is closed —
/// which fails it.
#[test]
fn background_run_shows_in_status_bar() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a silent listener");
    let port = listener.local_addr().expect("listener address").port();
    let slow_url = format!("postgres://e2e@127.0.0.1:{port}/slow");
    let mut app = App::launch_prepared(|_, seed| {
        seed["connection_string"] = Value::from(slow_url.as_str());
        seed["recent_connections"] = serde_json::json!([
            { "name": "slow", "url": slow_url },
            { "name": "second", "url": SECOND_URL },
        ]);
        seed["tabs"] = serde_json::json!([{ "script": "select 1;", "file": null }]);
    });

    app.press(&[Mod::Cmd], Key::Return);
    app.click_submenu("Connection", "Recent", "second");
    app.wait_for_config("switched to second", |c| {
        c["connection_string"] == SECOND_URL
    });
    app.wait_for(
        "the background run in the status bar",
        harness::REACT_TIMEOUT,
        |app| app.status_bar_text().contains("running on slow"),
    );

    // Closing the socket resets the pending connection, failing the run.
    drop(listener);
    app.wait_for(
        "the background failure in the status bar",
        harness::REACT_TIMEOUT,
        |app| app.status_bar_text().contains("slow: failed"),
    );

    app.click_text("the background segment", |text| {
        text.contains("slow: failed")
    });
    app.wait_for_config("back on slow", |c| {
        c["connection_string"] == slow_url.as_str()
    });

    app.quit();
}

#[test]
fn new_connection_dialog_creates_and_switches() {
    let mut app = App::launch_prepared(|_, seed| {
        seed["connection_string"] = Value::from(FIRST_URL);
        seed["recent_connections"] = serde_json::json!([{ "name": "first", "url": FIRST_URL }]);
        seed["tabs"] = serde_json::json!([{ "script": FIRST_SCRIPT, "file": null }]);
    });

    app.click_menu("Connection", "New Connection…");
    app.fill_connection_dialog(
        "second",
        &[
            (Field::Host, "127.0.0.1"),
            (Field::Port, "1"),
            (Field::Database, "second"),
            (Field::Username, "e2e"),
        ],
    );

    // The new connection is saved, selected, and starts on a blank tab;
    // first's script waits in the park.
    let config = app.wait_for_config("the new connection selected", |c| {
        c["connection_string"] == SECOND_URL
            && recent_names(c) == ["second", "first"]
            && parked(c, "first") == [FIRST_SCRIPT]
    });
    assert_eq!(scripts(&config), [""], "a blank tab on the new connection");

    // Switching back restores first's script.
    app.click_submenu("Connection", "Recent", "first");
    app.wait_for_config("first's script restored", |c| {
        c["connection_string"] == FIRST_URL
            && scripts(c) == [FIRST_SCRIPT]
            && c["parked_tabs"].get("first").is_none()
    });

    app.quit();
}

/// The schema travels in the URL's `options`: a connection string in the
/// `--search_path` form is parsed into the dialog's Schema field and saved
/// back from the fields in the `-c search_path=` form, next to the query
/// parameters the dialog has no field for.
#[test]
fn edit_connection_dialog_keeps_schema() {
    const SEEDED: &str =
        "postgres://e2e@127.0.0.1:1/third?sslmode=disable&options=--search_path%3Dapp";
    const SAVED: &str =
        "postgres://e2e@127.0.0.1:1/third?options=-c%20search_path%3Dapp&sslmode=disable";
    let mut app = App::launch_prepared(|_, seed| {
        seed["connection_string"] = Value::from(SEEDED);
        seed["recent_connections"] = serde_json::json!([{ "name": "third", "url": SEEDED }]);
    });

    app.click_menu("Connection", "Edit Connection…");
    app.fill_connection_dialog("third", &[]);

    app.wait_for_config("the connection re-saved from the fields", |c| {
        c["connection_string"] == SAVED
    });
    assert_eq!(recent_names(&app.config()), ["third"]);

    app.quit();
}

/// Copy Connection… seeds the dialog with the current connection, and
/// saving it adds a second entry rather than replacing the first: the seeded
/// name is `<name> (copy)`, and only the edited field differs in the URL.
#[test]
fn copy_connection_dialog_adds_entry() {
    let mut app = App::launch_prepared(|_, seed| {
        seed["connection_string"] = Value::from(FIRST_URL);
        seed["recent_connections"] = serde_json::json!([{ "name": "first", "url": FIRST_URL }]);
    });

    app.click_menu("Connection", "Copy Connection…");
    app.fill_connection_dialog("first (copy)", &[(Field::Database, "copied")]);

    let copied = FIRST_URL.replace("/first", "/copied");
    app.wait_for_config("the copy saved and selected", |c| {
        c["connection_string"] == copied.as_str()
    });
    let config = app.config();
    let mut names = recent_names(&config);
    names.sort_unstable();
    assert_eq!(names, ["first", "first (copy)"]);

    app.quit();
}

/// Every field reaches the saved connection string: the password
/// percent-encoded, the schema as a `search_path` option.
#[test]
fn new_connection_dialog_builds_url_from_fields() {
    const SAVED: &str = "postgres://e2e:s%40cret@127.0.0.1:1/fourth?options=-c%20search_path%3Dapp";
    let mut app = App::launch_prepared(|_, seed| {
        seed["connection_string"] = Value::from(FIRST_URL);
        seed["recent_connections"] = serde_json::json!([{ "name": "first", "url": FIRST_URL }]);
    });

    app.click_menu("Connection", "New Connection…");
    app.fill_connection_dialog(
        "fourth",
        &[
            (Field::Host, "127.0.0.1"),
            (Field::Port, "1"),
            (Field::Database, "fourth"),
            (Field::Schema, "app"),
            (Field::Username, "e2e"),
            (Field::Password, "s@cret"),
        ],
    );

    app.wait_for_config("the new connection selected", |c| {
        c["connection_string"] == SAVED
    });

    app.quit();
}
