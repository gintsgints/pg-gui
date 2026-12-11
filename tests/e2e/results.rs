//! The results panel: picking and copying from the grid, and the message
//! log. The grid and the log cannot be read from outside the window, so
//! every scenario copies what it selected (cmd-c) and reads the clipboard.
//!
//! The grid scenarios and `log_shows_server_notices` need
//! `PG_GUI_E2E_DATABASE` (they are skipped without it) but no objects of
//! their own: their SQL is over `generate_series` or a `DO` block.
//! `log_shows_failed_run_and_copies` needs no database at all — a run
//! against the seeded dead connection fails, and the failure is what lands
//! in the log.
//!
//! The log view shows the active tab's lines only (`log_is_per_tab`, issue
//! #42), while the log itself belongs to the connection:
//! `log_survives_connection_edit` and `log_follows_connection_switch` check
//! that editing the connection keeps it and switching away and back parks
//! and restores it. `closing_running_tab_stops_run` checks that closing a
//! tab mid-run cancels the run and takes its lines along; it alone needs the
//! database, for a run long enough to close under and a table to tell
//! whether it went on.
//!
//! The cursor scenarios seed a small `fetch_size` so a short
//! `generate_series` takes several batches. One scrolls the grid with
//! `PageDown`, which moves the cell selection and the view with it, so the
//! grid prefetches as it nears its last row; the other leaves the grid at
//! its top and clicks Fetch more, found by its label through
//! [`App::click_text`] since the button has no shortcut.
//!
//! Each launch goes through [`App::launch_for_results`], which pins the
//! layout so the grid's rows and the log's lines sit at known offsets.
//! Within the grid the scenarios click only cell (0, 0) — the first value
//! column starts right of the row-number gutter whatever the columns'
//! widths — and walk from there with the arrows. (Escape then Right is no way to get
//! there: clearing the selection puts the table back in row mode, where
//! Right moves a column selection instead.)

use std::time::{Duration, Instant};

use crate::harness::{self, App, Button, Key, Mod};

/// What the clipboard is set to before each copy, so a copy that never
/// happened cannot pass for one that did.
const SENTINEL: &str = "e2e: nothing copied";

/// A five-row, three-column result: `r<row>c<col>`, 1-based, with a NULL in
/// the third column of every even row.
const GRID_QUERY: &str = "select 'r' || i || 'c1' as c1, 'r' || i || 'c2' as c2, \
     case when i % 2 = 1 then 'r' || i || 'c3' end as c3 \
     from generate_series(1, 5) as i;";

/// The grid's row `row` (1-based) as the grid copies it: cells joined by
/// tabs, a NULL as the empty string.
fn grid_line(row: u32) -> String {
    let c3 = if row % 2 == 1 {
        format!("r{row}c3")
    } else {
        String::new()
    };
    format!("r{row}c1\tr{row}c2\t{c3}")
}

/// Launch on the database with [`GRID_QUERY`] in the tab and run it, or
/// `None` when the database scenarios are off.
fn launch_grid(test: &str) -> Option<App> {
    let url = harness::require_database(test)?;
    let mut app = App::launch_for_results(Some(&url), GRID_QUERY);
    app.press(&[Mod::Cmd], Key::Return);
    Some(app)
}

/// Middle of the grid horizontally: inside some column whatever their
/// widths, never on the row-header gutter at the left.
fn grid_x(app: &App) -> f64 {
    let (_, _, width, _) = app.window_frame();
    width / 2.
}

/// Inside the grid's first value column: past the row-number gutter
/// (about 25 points for a five-row set) and well short of the second column, however the columns are stretched over the
/// window's width.
const FIRST_COLUMN_X: f64 = harness::RESULTS_LEFT + 100.;

/// Repeat `attempt`, then cmd-c, until the clipboard holds text `accept`
/// takes; panics after `timeout`. The first attempts may run before the
/// run's output has arrived — nothing outside the window says when it has —
/// so each attempt must be safe to repeat.
fn copy_until(
    app: &mut App,
    what: &str,
    timeout: Duration,
    mut attempt: impl FnMut(&mut App),
    accept: impl Fn(&str) -> bool,
) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        harness::set_clipboard(SENTINEL);
        attempt(app);
        app.send_keys(&[Mod::Cmd], 'c');
        // The copy runs on the app's next frame; give it a moment before
        // reading the clipboard back.
        std::thread::sleep(Duration::from_millis(300));
        let copied = harness::clipboard();
        if accept(&copied) {
            return copied;
        }
        assert!(
            Instant::now() < deadline,
            "timed out copying {what}; clipboard holds {copied:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// [`copy_until`] the clipboard holds exactly `expected`.
fn copy_exact(app: &mut App, what: &str, expected: &str, attempt: impl FnMut(&mut App)) {
    let what = format!("{what} ({expected:?})");
    copy_until(app, &what, harness::DB_TIMEOUT, attempt, |copied| {
        copied == expected
    });
}

/// Select the Log view's text the way a user does: Escape first (it shuts
/// an error dialog, and is harmless once there is none), then a sweep from
/// the first character to the far right of the panel a few lines down.
/// The log's lines are one selectable run, so the sweep takes them all.
fn sweep_log(app: &mut App) {
    let (_, _, width, _) = app.window_frame();
    app.press(&[], Key::Escape);
    app.drag(
        (harness::RESULTS_LEFT + 1., harness::log_line_y(0)),
        (width - harness::RESULTS_LEFT, harness::log_line_y(4)),
    );
}

/// Launch on the database with a one-column `generate_series(1, rows)` in
/// the tab and run it, `fetch_size` rows fetched at a time, or `None` when
/// the database scenarios are off.
fn launch_series(test: &str, rows: u32, fetch_size: u32) -> Option<App> {
    let url = harness::require_database(test)?;
    let script = format!("select i from generate_series(1, {rows}) as i;");
    let mut app = App::launch_for_results_with(Some(&url), &script, |seed| {
        seed["fetch_size"] = fetch_size.into();
    });
    app.press(&[Mod::Cmd], Key::Return);
    Some(app)
}

/// The values `1..=last`, one per line, as the one-column grid copies them.
fn series(last: u32) -> String {
    (1..=last)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// [`copy_exact`] every row the grid holds: the series up to `last`, under
/// the column name a whole-table copy heads it with.
fn expect_rows_to(app: &mut App, last: u32) {
    let expected = format!("i\n{}", series(last));
    copy_exact(app, &format!("rows 1–{last}"), &expected, |app| {
        select_first_cell(app);
        app.send_keys(&[Mod::Cmd], 'a');
    });
}

/// Click cell (0, 0), which gives the grid the keyboard focus and puts the
/// table in cell mode, where the arrows move a cell selection.
fn select_first_cell(app: &mut App) {
    app.click_at(Button::Left, FIRST_COLUMN_X, harness::results_row_y(0));
}

#[test]
fn grid_copies_selected_cell() {
    let Some(mut app) = launch_grid("results::grid_copies_selected_cell") else {
        return;
    };

    copy_exact(&mut app, "the first cell", "r1c1", select_first_cell);

    // The arrows walk from there: one right, two down.
    copy_exact(&mut app, "cell (2, 1)", "r3c2", |app| {
        select_first_cell(app);
        app.press(&[], Key::Right);
        app.press(&[], Key::Down);
        app.press(&[], Key::Down);
    });

    // Left from the first column wraps to the last. A NULL copies as
    // nothing at all, never as the word NULL.
    copy_exact(&mut app, "a NULL cell", "", |app| {
        select_first_cell(app);
        app.press(&[], Key::Left);
        app.press(&[], Key::Down);
    });

    app.quit();
}

#[test]
fn grid_select_all_copies_every_row() {
    let Some(mut app) = launch_grid("results::grid_select_all_copies_every_row") else {
        return;
    };

    // Copying the whole table heads it with the column names (issue #40).
    let expected = std::iter::once("c1\tc2\tc3".to_owned())
        .chain((1..=5).map(grid_line))
        .collect::<Vec<_>>()
        .join("\n");
    copy_exact(&mut app, "every row", &expected, |app| {
        select_first_cell(app);
        app.send_keys(&[Mod::Cmd], 'a');
    });

    // Escape drops the row selection along with the table's own, so cmd-c
    // has nothing in the grid to copy and the rows stay off the clipboard.
    copy_until(
        &mut app,
        "nothing from the grid after Escape",
        harness::REACT_TIMEOUT,
        |app| app.press(&[], Key::Escape),
        |copied| !copied.contains("r1c1"),
    );

    app.quit();
}

#[test]
fn grid_shift_and_cmd_click_select_rows() {
    let Some(mut app) = launch_grid("results::grid_shift_and_cmd_click_select_rows") else {
        return;
    };
    let x = grid_x(&app);

    // A plain click anchors the second row, a shift-click extends to the
    // fourth.
    let range = [2, 3, 4].map(grid_line).join("\n");
    copy_exact(&mut app, "rows 2–4", &range, |app| {
        app.click_at(Button::Left, x, harness::results_row_y(1));
        app.click_with(Button::Left, &[Mod::Shift], x, harness::results_row_y(3));
    });

    // Cmd-click toggles the third row out of that range and the fifth in.
    let expected = [2, 4, 5].map(grid_line).join("\n");
    copy_exact(&mut app, "rows 2, 4 and 5", &expected, |app| {
        app.click_at(Button::Left, x, harness::results_row_y(1));
        app.click_with(Button::Left, &[Mod::Shift], x, harness::results_row_y(3));
        app.click_with(Button::Left, &[Mod::Cmd], x, harness::results_row_y(2));
        app.click_with(Button::Left, &[Mod::Cmd], x, harness::results_row_y(4));
    });

    app.quit();
}

#[test]
fn log_shows_failed_run_and_copies() {
    // The seeded connection points at a port nothing listens on, so the run
    // fails at once. The error goes to the log, which the panel switches
    // to, and to a dialog over the window.
    let mut app = App::launch_for_results(None, "select 1;");
    app.press(&[Mod::Cmd], Key::Return);

    copy_until(
        &mut app,
        "the log's error line",
        harness::REACT_TIMEOUT,
        sweep_log,
        |copied| copied.contains("Connection refused"),
    );

    app.quit();
}

#[test]
fn log_shows_server_notices() {
    let Some(url) = harness::require_database("results::log_shows_server_notices") else {
        return;
    };
    // A DO block returns no result set, so the run's only output is the
    // log, which the panel switches to by itself. The notices come out of
    // band and land there before the statement's own line.
    let script = "do $$ begin raise notice 'e2e first notice'; \
                  raise warning 'e2e second notice'; end $$;";
    let mut app = App::launch_for_results(Some(&url), script);
    app.press(&[Mod::Cmd], Key::Return);

    let copied = copy_until(
        &mut app,
        "the log's notices",
        harness::DB_TIMEOUT,
        sweep_log,
        |copied| copied.contains("e2e second notice"),
    );
    let first = copied.find("e2e first notice");
    let second = copied.find("e2e second notice");
    assert!(
        first.is_some() && first < second,
        "the notices in the order raised: {copied:?}"
    );

    app.quit();
}

#[test]
fn grid_prefetches_while_scrolling() {
    // 300 rows 100 at a time: the run leaves the cursor open after the
    // first batch, and the grid shows far fewer than the 50 rows short of
    // its end at which it prefetches, so nothing more arrives on its own.
    let Some(mut app) = launch_series("results::grid_prefetches_while_scrolling", 300, 100) else {
        return;
    };

    expect_rows_to(&mut app, 100);

    // Paging down through the grid nears its last row, and each batch
    // lands in the same grid, so continuing down reaches the next one,
    // until the cursor is drained.
    copy_exact(
        &mut app,
        "rows 1–300",
        &format!("i\n{}", series(300)),
        |app| {
            select_first_cell(app);
            for _ in 0..40 {
                app.press(&[], Key::PageDown);
            }
            app.send_keys(&[Mod::Cmd], 'a');
        },
    );

    app.quit();
}

/// Whether `text` is the label of the Fetch more button under the grid.
fn is_fetch_more(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("fetch more")
}

#[test]
fn grid_fetch_more_appends_rows() {
    // 250 rows 100 at a time, and the grid is never scrolled, so it stays
    // far from the 50 rows short of its end at which it prefetches: every
    // batch past the first comes from the button.
    let Some(mut app) = launch_series("results::grid_fetch_more_appends_rows", 250, 100) else {
        return;
    };

    expect_rows_to(&mut app, 100);

    // The button has no shortcut and no fixed place, so it is found by its
    // label. Each click appends one batch to the same grid.
    app.click_text("the Fetch more button", is_fetch_more);
    expect_rows_to(&mut app, 200);

    app.click_text("the Fetch more button", is_fetch_more);
    expect_rows_to(&mut app, 250);

    // The short batch drained the cursor, so the button goes away.
    let deadline = Instant::now() + harness::DB_TIMEOUT;
    while app.find_text(is_fetch_more).is_some() {
        assert!(
            Instant::now() < deadline,
            "Fetch more still shown after the cursor drained"
        );
        std::thread::sleep(Duration::from_millis(500));
    }

    app.quit();
}

/// The two dead connections the log-ownership scenarios switch between.
const FIRST_URL: &str = "postgres://e2e@127.0.0.1:1/first";
const SECOND_URL: &str = "postgres://e2e@127.0.0.1:1/second";

/// How long a dialog takes to draw after the key that opens it; nothing
/// outside the window reports it.
const DIALOG_SETTLE: Duration = Duration::from_millis(500);

/// A launch on [`FIRST_URL`], saved as `first` next to [`SECOND_URL`] as
/// `second`, laid out for the results panel with one tab holding `script`.
fn launch_on_first(script: &str) -> App {
    App::launch_for_results_with(None, script, |seed| {
        seed["connection_string"] = FIRST_URL.into();
        seed["recent_connections"] = serde_json::json!([
            { "name": "first", "url": FIRST_URL },
            { "name": "second", "url": SECOND_URL },
        ]);
    })
}

/// The run header a cmd-enter on an untitled tab opens its log block with.
const RUN_HEADER: &str = "── untitled · statement";
/// The one a cmd-e on an untitled tab opens its block with.
const EXPLAIN_HEADER: &str = "── untitled · Explaining statement";

#[test]
fn log_is_per_tab() {
    // Two untitled tabs share the label, so each runs something with its own
    // header: a statement in the first, an EXPLAIN in the second. The seeded
    // connection is dead, so both fail at once and leave the header and the
    // error behind (issue #42).
    let mut app = App::launch_for_results_with(None, "select 1;", |seed| {
        seed["tabs"] = serde_json::json!([
            { "script": "select 1;", "file": null },
            { "script": "select 2;", "file": null },
        ]);
        seed["active_tab"] = 0.into();
    });
    app.press(&[Mod::Cmd], Key::Return);
    copy_until(
        &mut app,
        "the first tab's run",
        harness::REACT_TIMEOUT,
        sweep_log,
        |copied| copied.contains(RUN_HEADER) && copied.contains("Connection refused"),
    );

    // The second tab shows its own run only.
    app.click_menu("File", "Next Tab");
    app.wait_for_config("the second tab active", |c| c["active_tab"] == 1);
    app.send_keys(&[Mod::Cmd], 'e');
    copy_until(
        &mut app,
        "the second tab's run, without the first's",
        harness::REACT_TIMEOUT,
        sweep_log,
        |copied| copied.contains(EXPLAIN_HEADER) && !copied.contains(RUN_HEADER),
    );

    // And the first still shows its own, without the second's.
    app.click_menu("File", "Previous Tab");
    app.wait_for_config("the first tab active again", |c| c["active_tab"] == 0);
    copy_until(
        &mut app,
        "the first tab's run, without the second's",
        harness::REACT_TIMEOUT,
        sweep_log,
        |copied| copied.contains(RUN_HEADER) && !copied.contains(EXPLAIN_HEADER),
    );

    app.quit();
}

#[test]
fn closing_running_tab_stops_run() {
    let Some(mut schema) = harness::Schema::create("results::closing_running_tab_stops_run") else {
        return;
    };
    // A saved file tab, so closing it raises only the still-running prompt,
    // not the unsaved-changes one. The table comes after the sleep, i.e.
    // after the tab is gone: it can only appear if the run went on. The
    // sleep names the schema so `Schema::backends` sees it, and outlasts
    // every wait below, so a cancel that never lands cannot pass for one.
    let script = format!(
        "select pg_sleep(30) as \"{name}\";\ncreate table {name}.after_close (id int);\n",
        name = schema.name()
    );
    // The remaining tab runs a statement without rows, so its run leaves the
    // bottom panel on the log the sweep below reads (a row would switch it to
    // the table).
    let stays = "set application_name = 'stays';";
    let url = schema.url().to_string();
    let mut app = App::launch_for_results_prepared(Some(&url), stays, |dir, seed| {
        let file = dir.join("running.sql");
        std::fs::write(&file, &script).expect("write seeded script");
        let file = file.canonicalize().expect("canonicalize seeded script");
        let file = file.to_str().expect("utf-8 temp path");
        seed["tabs"] = serde_json::json!([
            { "script": stays, "file": null },
            { "script": script, "file": file },
        ]);
        seed["active_tab"] = 1.into();
    });

    // Run both statements, close the tab while the first still sleeps, and
    // take the prompt's Stop & Close.
    app.send_keys(&[Mod::Cmd], 'a');
    app.press(&[Mod::Cmd], Key::Return);
    let sleeping = |schema: &mut harness::Schema| {
        schema
            .backends()
            .iter()
            .any(|(state, query)| state == "active" && query.contains("pg_sleep"))
    };
    app.wait_for("the sleep running", harness::DB_TIMEOUT, |_| {
        sleeping(&mut schema)
    });
    app.send_keys(&[Mod::Cmd], 'w');
    std::thread::sleep(DIALOG_SETTLE);
    app.click_text("the Stop & Close button", |text| {
        text.contains("Stop & Close")
    });
    app.wait_for_config("the running tab closed", |c| {
        c["tabs"].as_array().is_some_and(|tabs| tabs.len() == 1)
    });

    // The remaining tab's log holds its own run and nothing of the closed
    // tab's.
    app.press(&[Mod::Cmd], Key::Return);
    copy_until(
        &mut app,
        "the remaining tab's run alone",
        harness::DB_TIMEOUT,
        sweep_log,
        |copied| copied.contains(RUN_HEADER) && !copied.contains("running.sql"),
    );

    // The cancel ends the sleep long before it would end by itself, and the
    // run stops there: it never reaches its second statement.
    app.wait_for("the sleep cancelled", harness::DB_TIMEOUT, |_| {
        !sleeping(&mut schema)
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !schema.table_exists("after_close"),
        "the closed tab's run went on after Stop & Close"
    );

    app.quit();
}

#[test]
fn log_follows_connection_switch() {
    // The seeded connections are dead, so each run fails at once and leaves
    // its header and the error in the log.
    let mut app = launch_on_first("select 1;");
    app.press(&[Mod::Cmd], Key::Return);
    copy_until(
        &mut app,
        "first's run in the log",
        harness::REACT_TIMEOUT,
        sweep_log,
        |copied| copied.contains(RUN_HEADER) && copied.contains("Connection refused"),
    );

    // Away to second: first's log is parked with its untitled tab, and
    // second starts with a log of its own. An EXPLAIN there gives it a
    // header first's log never had.
    app.click_submenu("Connection", "Recent", "second");
    app.wait_for_config("switched to second", |c| {
        c["connection_string"] == SECOND_URL
    });
    app.type_text("select 2;");
    app.send_keys(&[Mod::Cmd], 'e');
    copy_until(
        &mut app,
        "second's log, without first's run",
        harness::REACT_TIMEOUT,
        sweep_log,
        |copied| copied.contains(EXPLAIN_HEADER) && !copied.contains(RUN_HEADER),
    );

    // Back to first: its log comes back, and second's stays with second.
    app.click_submenu("Connection", "Recent", "first");
    app.wait_for_config("switched back to first", |c| {
        c["connection_string"] == FIRST_URL
    });
    copy_until(
        &mut app,
        "first's log restored",
        harness::REACT_TIMEOUT,
        sweep_log,
        |copied| copied.contains(RUN_HEADER) && !copied.contains(EXPLAIN_HEADER),
    );

    app.quit();
}

#[test]
fn log_survives_connection_edit() {
    let mut app = launch_on_first("select 1;");
    app.press(&[Mod::Cmd], Key::Return);
    copy_until(
        &mut app,
        "the run in the log",
        harness::REACT_TIMEOUT,
        sweep_log,
        |copied| copied.contains(RUN_HEADER) && copied.contains("Connection refused"),
    );
    // The sweep's Escape shut the run's error dialog, so the menu below
    // opens the connection dialog over a clear window.

    // Re-pointing the connection we are on keeps its name, so it is an edit,
    // not a switch: the log stays.
    app.click_menu("Connection", "Edit Connection…");
    app.fill_connection_dialog("first", &[(harness::Field::Database, "edited")]);
    let edited = FIRST_URL.replace("/first", "/edited");
    app.wait_for_config("the connection re-pointed", |c| {
        c["connection_string"] == edited.as_str()
    });
    copy_until(
        &mut app,
        "the run still in the log",
        harness::REACT_TIMEOUT,
        sweep_log,
        |copied| copied.contains(RUN_HEADER) && copied.contains("Connection refused"),
    );

    app.quit();
}
