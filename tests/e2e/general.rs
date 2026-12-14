//! The app as a whole: launch, menus, tabs, panel toggles.

use serde_json::Value;

use crate::harness::{self, App, Mod};

fn tab_count(config: &Value) -> usize {
    config["tabs"].as_array().map_or(0, Vec::len)
}

#[test]
fn launches_with_main_window_and_menus() {
    let app = App::launch();

    assert_eq!(app.window_titles(), ["pg-gui"]);
    let menus = app.menu_bar();
    for menu in ["Connection", "File", "Edit", "Session", "Debug", "View"] {
        assert!(
            menus.iter().any(|m| m == menu),
            "missing {menu:?} menu: {menus:?}"
        );
    }

    let status = app.quit();
    assert!(status.success(), "pg-gui exited with {status}");
}

#[test]
fn new_tab_and_close_tab() {
    let mut app = App::launch();
    assert_eq!(tab_count(&app.config()), 1);

    app.send_keys(&[Mod::Cmd], 't');
    let config = app.wait_for_config("a second tab", |c| tab_count(c) == 2);
    assert_eq!(config["active_tab"], 1, "the new tab becomes active");

    // A blank untitled tab loses nothing, so it closes without a prompt.
    app.send_keys(&[Mod::Cmd], 'w');
    app.wait_for_config("the tab to close", |c| tab_count(c) == 1);

    app.quit();
}

/// A window too narrow for every tab clips some off the strip; the "» N"
/// button lists those, and picking one activates it.
#[test]
fn hidden_tabs_menu_activates_a_clipped_tab() {
    let mut app = App::launch_for_results_with(None, "", |seed| {
        seed["tabs"] = (0..10)
            .map(|n| serde_json::json!({ "script": format!("select {n};"), "file": null }))
            .collect();
        seed["active_tab"] = Value::from(9);
    });
    app.set_window_size(700., 600.);

    // The strip reveals the active last tab, so the first tabs are the
    // clipped ones and the menu's top item is the first tab.
    app.retry_until(
        "the hidden-tabs menu to activate the first tab",
        harness::REACT_TIMEOUT,
        |app| app.pick_hidden_tab(0),
        |c| c["active_tab"] == 0,
    );

    // Now the strip sits at its start, so the menu lists tabs from its end.
    app.retry_until(
        "the hidden-tabs menu to activate a tab at the end",
        harness::REACT_TIMEOUT,
        |app| app.pick_hidden_tab(0),
        |c| c["active_tab"].as_u64().is_some_and(|ix| ix > 0),
    );

    app.quit();
}

#[test]
fn panel_shortcuts_toggle_panels() {
    let mut app = App::launch();

    for (key, field) in [
        ('1', "db_panel_visible"),
        ('2', "files_panel_visible"),
        ('3', "results_panel_visible"),
    ] {
        let before = app.config()[field].as_bool().unwrap_or(true);
        app.send_keys(&[Mod::Cmd], key);
        app.wait_for_config(&format!("cmd-{key} to flip {field}"), |c| {
            c[field].as_bool() == Some(!before)
        });
        app.send_keys(&[Mod::Cmd], key);
        app.wait_for_config(&format!("cmd-{key} to restore {field}"), |c| {
            c[field].as_bool() == Some(before)
        });
    }

    app.quit();
}

#[test]
fn maximize_hides_panels_and_restores_layout() {
    let mut app = App::launch();
    let not_maximized = |c: &Value| c["maximized"].is_null();
    let flags = |c: &Value| {
        [
            "db_panel_visible",
            "files_panel_visible",
            "results_panel_visible",
        ]
        .map(|field| c[field].as_bool().unwrap_or(true))
    };
    let before = flags(&app.config());

    // The menu entry maximizes, check-marks itself, and leaves the panels'
    // own flags alone so restoring can bring them back.
    app.click_menu("View", "Maximize Results");
    let c = app.wait_for_config("View ▸ Maximize Results", |c| c["maximized"] == "results");
    assert_eq!(flags(&c), before);
    assert!(app.menu_checked("View", "Maximize Results"));
    assert!(!app.menu_checked("View", "Maximize Editor"));

    // cmd-shift-m restores whatever is maximized.
    app.send_keys(&[Mod::Cmd, Mod::Shift], 'm');
    let c = app.wait_for_config("cmd-shift-m to restore", not_maximized);
    assert_eq!(flags(&c), before);
    assert!(!app.menu_checked("View", "Maximize Results"));

    // With the editor focused (as it is on launch) it maximizes the editor.
    app.send_keys(&[Mod::Cmd, Mod::Shift], 'm');
    app.wait_for_config("cmd-shift-m to maximize the editor", |c| {
        c["maximized"] == "editor"
    });
    assert!(app.menu_checked("View", "Maximize Editor"));

    // A panel toggle restores first; a panel the maximize was hiding comes
    // back rather than being switched off.
    app.send_keys(&[Mod::Cmd], '1');
    let c = app.wait_for_config("cmd-1 to restore", not_maximized);
    assert_eq!(flags(&c), before);

    app.quit();
}

#[test]
fn format_on_save_menu_toggles_check_mark() {
    let mut app = App::launch();
    assert!(app.menu_checked("Edit", "Format on Save"));

    app.click_menu("Edit", "Format on Save");
    app.wait_for_config("format_on_save off", |c| c["format_on_save"] == false);
    assert!(!app.menu_checked("Edit", "Format on Save"));

    app.click_menu("Edit", "Format on Save");
    app.wait_for_config("format_on_save on", |c| c["format_on_save"] == true);
    assert!(app.menu_checked("Edit", "Format on Save"));

    app.quit();
}

/// Brightness of the results panel's empty background, well clear of the
/// side panels and the panel's placeholder icon.
fn background_brightness(app: &App) -> f64 {
    let (_, _, width, height) = app.window_frame();
    app.brightness_at(width * 0.3, height * 0.85)
}

#[test]
fn theme_menu_switches_theme() {
    let mut app = App::launch();
    let checked = |app: &App| -> Vec<String> {
        ["Light", "Dark", "System"]
            .into_iter()
            .filter(|theme| app.submenu_checked("View", "Theme", theme))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(checked(&app), ["System"], "the default follows the OS");

    app.click_submenu("View", "Theme", "Dark");
    app.wait_for_config("theme dark", |c| c["theme"] == "dark");
    assert_eq!(checked(&app), ["Dark"]);
    app.wait_for("a dark window", harness::REACT_TIMEOUT, |app| {
        background_brightness(app) < 0.35
    });

    app.click_submenu("View", "Theme", "Light");
    app.wait_for_config("theme light", |c| c["theme"] == "light");
    assert_eq!(checked(&app), ["Light"]);
    app.wait_for("a light window", harness::REACT_TIMEOUT, |app| {
        background_brightness(app) > 0.65
    });

    app.click_submenu("View", "Theme", "System");
    app.wait_for_config("theme system", |c| c["theme"] == "system");
    assert_eq!(checked(&app), ["System"]);

    app.quit();
}
