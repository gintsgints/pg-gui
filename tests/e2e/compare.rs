//! Connection ▸ Compare Schemas…: the dialog, the generated script, and
//! running it. All but the first need `PG_GUI_E2E_DATABASE`, and a role that
//! may create databases; skipped otherwise.
//!
//! A schema cannot differ from itself, so these work on two scratch
//! databases ([`Databases`]): the first is the source, the second the
//! target, which is always the active connection. Both hold only `public`
//! and the schema `s` each scenario builds, so the dialog's schema list is
//! known. The dialog is driven by its labels ([`App::click_text`]), read
//! with some tolerance ([`harness::reads_as`]), and the script read back
//! from `config.json`, which holds every tab's text.

use std::time::{Duration, Instant};

use crate::harness::{self, App, Button, Databases, Key, Mod};

const SOURCE: usize = 0;
const TARGET: usize = 1;

/// An app on the target, with the source saved beside it and the side
/// panels hidden, so the only schema names on screen are the dialog's.
fn launch(databases: &Databases) -> App {
    let mut seed = harness::database_seed(databases.url(TARGET), "");
    seed["recent_connections"] = serde_json::json!([
        { "name": "e2e-target", "url": databases.url(TARGET) },
        { "name": "e2e-source", "url": databases.url(SOURCE) },
    ]);
    seed["db_panel_visible"] = serde_json::Value::from(false);
    App::launch_with(&seed)
}

fn tab_count(config: &serde_json::Value) -> usize {
    config["tabs"].as_array().map_or(0, Vec::len)
}

/// Open Compare Schemas…, let `adjust` change the form, press Compare and
/// return the script the new tab opens with.
///
/// Compare stays disabled until the source's schemas have loaded, which
/// nothing outside the window reports, so it is pressed until the tab
/// appears; once it works the dialog closes, and a later attempt finds no
/// button to press.
fn compare(app: &mut App, adjust: impl FnOnce(&mut App)) -> String {
    let before = tab_count(&app.config());
    app.click_menu("Connection", "Compare Schemas…");
    adjust(app);
    let start = Instant::now();
    loop {
        if let Some((x, y)) = app.find_text(|text| text == "Compare") {
            app.click_at(Button::Left, x, y);
        }
        let pressed = Instant::now();
        while pressed.elapsed() < Duration::from_secs(2) {
            if tab_count(&app.config()) > before {
                return harness::active_script(&app.config())
                    .expect("the script's tab is active")
                    .to_string();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            start.elapsed() < harness::DB_TIMEOUT,
            "no script tab {:?} after pressing Compare; last config.json: {}",
            harness::DB_TIMEOUT,
            app.config()
        );
    }
}

/// Wait until the dialog lists the source's schemas: `public` shows.
fn wait_for_schemas(app: &mut App) {
    app.wait_for(
        "the source's schemas in the dialog",
        harness::DB_TIMEOUT,
        |app| {
            app.find_text(|text| harness::reads_as(text, "public"))
                .is_some()
        },
    );
}

/// Run the whole active tab: select everything, then cmd-enter.
fn run_all(app: &mut App) {
    app.send_keys(&[Mod::Cmd], 'a');
    app.press(&[Mod::Cmd], Key::Return);
}

fn assert_contains(script: &str, needle: &str) {
    assert!(
        script.contains(needle),
        "{needle:?} not in script:\n{script}"
    );
}

#[test]
fn compare_needs_a_second_saved_connection() {
    // The default seed saves no connection, so there is nothing to compare
    // the active one with.
    let mut app = App::launch();
    let items = app.menu_items("Connection");
    assert!(
        items.iter().any(|item| item == "Compare Schemas…"),
        "Connection menu: {items:?}"
    );

    app.click_menu("Connection", "Compare Schemas…");
    app.wait_for(
        "the explanation in the status bar",
        harness::REACT_TIMEOUT,
        |app| app.status_bar_text().contains("second saved connection"),
    );

    // The `:` palette reaches the same action. A new tab changes the status
    // first, so the message showing again is this command's.
    app.send_keys(&[Mod::Cmd], 't');
    app.wait_for("the new tab's status", harness::REACT_TIMEOUT, |app| {
        app.status_bar_text().contains("New script")
    });
    app.palette(":compare schemas", 0);
    app.wait_for("the explanation again", harness::REACT_TIMEOUT, |app| {
        app.status_bar_text().contains("second saved connection")
    });
    assert_eq!(tab_count(&app.config()), 2, "no script tab was opened");

    app.quit();
}

#[test]
fn compare_creates_what_the_target_lacks_and_converges() {
    let Some(databases) = Databases::create(
        "compare::compare_creates_what_the_target_lacks_and_converges",
        2,
    ) else {
        return;
    };
    databases.execute(
        SOURCE,
        "create schema s;
         create table s.customers (id int primary key, name text not null);
         create table s.orders (
             id int primary key,
             customer_id int not null references s.customers (id)
         );
         create index orders_customer on s.orders (customer_id);
         comment on table s.orders is 'Orders';
         create view s.order_counts as
             select c.id, count(o.id) as orders
             from s.customers c left join s.orders o on o.customer_id = c.id
             group by c.id;
         create function s.answer() returns int language sql as 'select 42';",
    );
    databases.execute(
        TARGET,
        "create schema s;
         create table s.customers (id int primary key);",
    );
    let mut app = launch(&databases);

    // Additive, the dialog's default.
    let script = compare(&mut app, |_| {});
    assert_contains(&script, "--   source:    e2e-source");
    assert_contains(&script, "--   target:    e2e-target");
    assert_contains(&script, "--   mode:      Additive");
    assert_contains(
        &script,
        r#"ALTER TABLE "s"."customers" ADD COLUMN "name" text NOT NULL;"#,
    );
    assert_contains(&script, r#"CREATE TABLE "s"."orders""#);
    assert_contains(&script, "CREATE INDEX orders_customer ON s.orders");
    assert_contains(&script, r#"CREATE VIEW "s"."order_counts" AS"#);
    assert_contains(&script, "CREATE OR REPLACE FUNCTION s.answer()");
    assert_contains(&script, r#"COMMENT ON TABLE "s"."orders" IS 'Orders';"#);
    // The orders table exists before its key is added, and the view after
    // the table it reads.
    let at = |needle: &str| script.find(needle).expect("in script");
    assert!(at(r#"CREATE TABLE "s"."orders""#) < at("FOREIGN KEY (customer_id)"));
    assert!(at(r#"CREATE TABLE "s"."orders""#) < at(r#"CREATE VIEW "s"."order_counts""#));

    // The script runs on the target, the active connection.
    run_all(&mut app);
    app.wait_for(
        "the target to gain the source's objects",
        harness::DB_TIMEOUT,
        |_| {
            databases.relation_exists(TARGET, "s.order_counts")
                && databases.column_exists(TARGET, "s.customers", "name")
        },
    );

    // After which the two have nothing left to compare.
    let again = compare(&mut app, |_| {});
    assert_contains(&again, "-- No changes to apply.");

    app.quit();
}

#[test]
fn additive_lists_target_extras_and_full_drops_them() {
    let Some(databases) = Databases::create(
        "compare::additive_lists_target_extras_and_full_drops_them",
        2,
    ) else {
        return;
    };
    databases.execute(
        SOURCE,
        "create schema s;
         create table s.customers (id int primary key);",
    );
    databases.execute(
        TARGET,
        "create schema s;
         create table s.customers (id int primary key, legacy_note text);
         create table s.legacy (id int);",
    );
    let mut app = launch(&databases);

    let additive = compare(&mut app, |_| {});
    assert_contains(&additive, "-- Extra in target, left in place:");
    assert_contains(&additive, "--   table s.legacy");
    assert_contains(&additive, "--   table s.customers: column legacy_note");
    assert!(
        !additive.contains("DROP TABLE"),
        "Additive never drops:\n{additive}"
    );

    let full = compare(&mut app, |app| {
        app.click_text("the Full mode", |text| text.starts_with("Full"));
    });
    assert_contains(&full, "--   mode:      Full");
    assert_contains(&full, r#"DROP TABLE "s"."legacy";"#);
    assert_contains(
        &full,
        "-- DESTRUCTIVE — table s.customers: column legacy_note: dropped",
    );

    run_all(&mut app);
    app.wait_for("the target to lose its extras", harness::DB_TIMEOUT, |_| {
        !databases.relation_exists(TARGET, "s.legacy")
            && !databases.column_exists(TARGET, "s.customers", "legacy_note")
    });

    app.quit();
}

#[test]
fn unticked_schemas_are_left_out() {
    let Some(databases) = Databases::create("compare::unticked_schemas_are_left_out", 2) else {
        return;
    };
    databases.execute(
        SOURCE,
        "create schema s;
         create table s.kept (id int);
         create table public.skipped (id int);",
    );
    databases.execute(TARGET, "create schema s;");
    let mut app = launch(&databases);

    let script = compare(&mut app, |app| {
        wait_for_schemas(app);
        app.click_text("the public schema's checkbox", |text| {
            harness::reads_as(text, "public")
        });
    });
    assert_contains(&script, r#"CREATE TABLE "s"."kept""#);
    assert!(
        !script.contains("skipped"),
        "the unticked schema is not compared:\n{script}"
    );

    app.quit();
}

#[test]
fn unticked_object_types_are_left_out() {
    let Some(databases) = Databases::create("compare::unticked_object_types_are_left_out", 2)
    else {
        return;
    };
    databases.execute(
        SOURCE,
        "create schema s;
         create table s.kept (id int);
         create function s.skipped() returns int language sql as 'select 1';",
    );
    databases.execute(TARGET, "create schema s;");
    let mut app = launch(&databases);

    let script = compare(&mut app, |app| {
        app.click_text("the Functions checkbox", |text| {
            harness::reads_as(text, "Functions")
        });
    });
    assert_contains(&script, "--   objects:   schemas, extensions, types");
    assert_contains(&script, r#"CREATE TABLE "s"."kept""#);
    assert!(
        !script.contains("skipped"),
        "the unticked object type is not compared:\n{script}"
    );

    app.quit();
}
