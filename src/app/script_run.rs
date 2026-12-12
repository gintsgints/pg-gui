//! Script-run tabs (`docs/workspaces/DESIGN.md` §7): running the scripts
//! picked in the files panel opens a tab of its own listing each script with
//! its status, instead of streaming into whichever editor tab was active.
//!
//! A run tab is an [`EditorTab`] whose `run` is set; its editor is never
//! shown, so the tab bar, parking and closing stay the one code path every
//! tab takes. It runs on a session of its own, autocommitted, stopping at the
//! first failure — `psql -v ON_ERROR_STOP=1`, which is how
//! `sql/00-run-init.sh` applies the same files. Each script keeps its own log
//! lines and result sets; selecting its row shows them in the bottom panel.
//! The selected script's sets live in the tab's [`TabResult`], where the
//! table and its selector read them, and the others wait in their entry.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui::{AppContext as _, Context, SharedString, Window};

use crate::app::tab::{EditorTab, TabResult};
use crate::app::{BottomView, PgGuiApp, output};
use crate::db;

/// Where one script of a run stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScriptStatus {
    Queued,
    Running,
    Ok,
    Failed,
    /// Never ran: an earlier script failed, or the run was stopped.
    Skipped,
}

/// One script of a run.
pub(super) struct ScriptEntry {
    /// The path relative to the working folder, as the files panel shows it.
    pub(super) label: String,
    pub(super) status: ScriptStatus,
    /// When it started, while it runs; the row's clock counts from here.
    started: Option<Instant>,
    /// How long it took, once finished.
    pub(super) elapsed: Option<Duration>,
    /// Statements executed, once finished.
    pub(super) statements: usize,
    /// Its result sets, except while it is the selected entry: those sit in
    /// the tab's `TabResult` (see the module docs).
    results: Vec<db::ResultSet>,
    /// Its log lines: the statements it ran, notices, and its error.
    log: Vec<SharedString>,
}

impl ScriptEntry {
    /// How long it has run, or ran.
    pub(super) fn elapsed(&self) -> Option<Duration> {
        self.elapsed
            .or_else(|| self.started.map(|started| started.elapsed()))
    }
}

/// A run tab's batch: its scripts in run order, which one is shown, and
/// lines that belong to no script (the connection failing, say).
pub(super) struct ScriptRun {
    pub(super) entries: Vec<ScriptEntry>,
    /// The entry whose log and result sets the bottom panel shows.
    pub(super) selected: usize,
    /// The entry the runner is on, from its `File` event to its `FileDone`.
    current: Option<usize>,
    /// Whether the selection follows the running script; cleared once the
    /// user picks a row, so a long run does not pull them away from it.
    follow: bool,
    /// Lines from outside any script, shown above every script's own.
    log: Vec<SharedString>,
    /// The connection the run is against, as the header names it.
    pub(super) connection: String,
    started: Instant,
    /// How long the whole run took, once it is over.
    pub(super) finished: Option<Duration>,
}

impl ScriptRun {
    pub(super) fn new(files: &[(String, PathBuf)], connection: String) -> Self {
        Self {
            entries: files
                .iter()
                .map(|(label, _)| ScriptEntry {
                    label: label.clone(),
                    status: ScriptStatus::Queued,
                    started: None,
                    elapsed: None,
                    statements: 0,
                    results: Vec::new(),
                    log: Vec::new(),
                })
                .collect(),
            selected: 0,
            current: None,
            follow: true,
            log: Vec::new(),
            connection,
            started: Instant::now(),
            finished: None,
        }
    }

    /// How long the run has taken so far, or took.
    pub(super) fn elapsed(&self) -> Duration {
        self.finished.unwrap_or_else(|| self.started.elapsed())
    }

    /// Whether it is still going.
    pub(super) fn is_running(&self) -> bool {
        self.finished.is_none()
    }

    /// How many entries ended with `status`.
    pub(super) fn count(&self, status: ScriptStatus) -> usize {
        self.entries.iter().filter(|e| e.status == status).count()
    }

    /// The runner moved on to the next queued script: mark it running and,
    /// while following, show it. Returns its index.
    fn start_next(&mut self, result: &mut TabResult) -> Option<usize> {
        let ix = self
            .entries
            .iter()
            .position(|e| e.status == ScriptStatus::Queued)?;
        let entry = &mut self.entries[ix];
        entry.status = ScriptStatus::Running;
        entry.started = Some(Instant::now());
        self.current = Some(ix);
        if self.follow {
            self.show(ix, result);
        }
        Some(ix)
    }

    /// The running script finished.
    fn finish_current(&mut self, elapsed: Duration, statements: usize, error: Option<&str>) {
        let Some(ix) = self.current.take() else {
            return;
        };
        let entry = &mut self.entries[ix];
        entry.started = None;
        entry.elapsed = Some(elapsed);
        entry.statements = statements;
        entry.status = if error.is_some() {
            ScriptStatus::Failed
        } else {
            ScriptStatus::Ok
        };
    }

    /// The run is over: whatever never started is skipped, and a script
    /// still marked running (the connection died under it) failed.
    fn finish(&mut self) {
        for entry in &mut self.entries {
            match entry.status {
                ScriptStatus::Queued => entry.status = ScriptStatus::Skipped,
                ScriptStatus::Running => {
                    entry.elapsed = entry.elapsed();
                    entry.started = None;
                    entry.status = ScriptStatus::Failed;
                }
                _ => {}
            }
        }
        self.current = None;
        if self.finished.is_none() {
            self.finished = Some(self.started.elapsed());
        }
    }

    /// File a log line with the running script, or with the run itself
    /// when none is.
    pub(super) fn push_log(&mut self, line: SharedString) {
        match self.current {
            Some(ix) => self.entries[ix].log.push(line),
            None => self.log.push(line),
        }
    }

    /// File a result set with the running script: straight into the shown
    /// output when that is the script, otherwise with its entry.
    fn push_result(&mut self, set: db::ResultSet, result: &mut TabResult) {
        let Some(ix) = self.current else {
            return;
        };
        if ix == self.selected {
            result.selected = result.results.len();
            result.results.push(set);
        } else {
            self.entries[ix].results.push(set);
        }
    }

    /// Show entry `ix`: its sets move into the tab's output, the previously
    /// shown entry's go back to it.
    fn show(&mut self, ix: usize, result: &mut TabResult) {
        if ix == self.selected || ix >= self.entries.len() {
            return;
        }
        self.entries[self.selected].results = std::mem::take(&mut result.results);
        result.results = std::mem::take(&mut self.entries[ix].results);
        result.selected = 0;
        result.has_more = false;
        self.selected = ix;
    }

    /// The user picked row `ix`: show it and stop following the run.
    pub(super) fn select(&mut self, ix: usize, result: &mut TabResult) {
        self.follow = false;
        self.show(ix, result);
    }

    /// What the Log view shows: the run's own lines, then the selected
    /// script's.
    pub(super) fn shown_log(&self) -> Vec<SharedString> {
        let own = self
            .entries
            .get(self.selected)
            .map_or(&[][..], |entry| &entry.log[..]);
        self.log.iter().chain(own).cloned().collect()
    }

    /// Clear what the Log view shows.
    pub(super) fn clear_shown_log(&mut self) {
        self.log.clear();
        if let Some(entry) = self.entries.get_mut(self.selected) {
            entry.log.clear();
        }
    }
}

/// Apply one of the runner's events to a run tab. Returns whether a result
/// set with rows arrived for the shown script, which reveals the table.
pub(super) fn apply_event(tab: &mut EditorTab, event: db::RunEvent) -> bool {
    let EditorTab { run, result, .. } = tab;
    let Some(run) = run.as_mut() else {
        return false;
    };
    match event {
        db::RunEvent::File(_) => {
            run.start_next(result);
        }
        db::RunEvent::FileDone {
            elapsed,
            statements,
            error,
        } => run.finish_current(elapsed, statements, error.as_deref()),
        db::RunEvent::Result(set) => {
            let shown = run.current == Some(run.selected) && !set.rows.is_empty();
            run.push_result(set, result);
            return shown;
        }
        db::RunEvent::Log(line) | db::RunEvent::Notice(line) => {
            run.push_log(output::log_line(&line));
        }
        db::RunEvent::Statement { .. } => {}
    }
    false
}

/// Run `files` in order on `session`, each its own autocommitted
/// `Session::run`, announcing every file before it starts and reporting how
/// it ended after. Stops at the first file that cannot be read or fails.
/// `schema_changed` collects committed DDL across the files that ran,
/// so a batch failing late still reports what was committed before it.
/// Blocking; called on the background executor.
fn run_batch(
    session: &mut db::Session,
    files: Vec<(String, PathBuf)>,
    limits: db::RowLimits,
    progress: &db::Progress,
    schema_changed: &mut bool,
) -> Result<db::RunResult, String> {
    let mut statements = 0;
    for (label, path) in files {
        let _ = progress.unbounded_send(db::RunEvent::File(label.clone()));
        let started = Instant::now();
        let outcome = std::fs::read_to_string(&path)
            .map_err(|err| format!("{label}: {err}"))
            .and_then(|sql| {
                session
                    .run(&sql, limits, true, progress)
                    .map_err(|err| format!("{label}: {err}"))
            });
        let (ran, error) = match &outcome {
            Ok(run) => (run.statements, None),
            Err(err) => (0, Some(err.clone())),
        };
        let _ = progress.unbounded_send(db::RunEvent::FileDone {
            elapsed: started.elapsed(),
            statements: ran,
            error,
        });
        // A file that failed partway still committed the statements before
        // the failing one.
        *schema_changed |= session.take_schema_changed();
        let run = outcome?;
        statements += run.statements;
        *schema_changed |= run.schema_changed;
    }
    Ok(db::RunResult {
        statements,
        more: false,
        schema_changed: *schema_changed,
    })
}

impl PgGuiApp {
    /// Whether the active tab is a run tab, which has no editor to act on.
    pub(in crate::app) fn active_is_run(&self) -> bool {
        self.tabs
            .get(self.active_tab)
            .is_some_and(|tab| tab.run.is_some())
    }

    /// Run a confirmed batch in a new run tab, opened beside the active tab
    /// on the connection the window is on.
    pub(in crate::app) fn start_script_run(
        &mut self,
        files: Vec<(String, PathBuf)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = files.len();
        let scope = format!("{count} script(s)");
        let conn = self.config.connection_string.clone();
        let limits = self.row_limits();
        let ix = self.insert_tab_at(
            self.active_tab + 1,
            crate::config::ScriptTab::default(),
            window,
            cx,
        );
        let mut run = ScriptRun::new(&files, self.connection_label());
        run.log
            .push(format!("── {scope} on {}", run.connection).into());
        self.tabs[ix].run = Some(run);
        // What the batch runs under, so the close prompt describes it right.
        self.tabs[ix].autocommit = true;
        let tab_id = self.tabs[ix].id;
        let epoch = self.tabs[ix].epoch;
        self.note_unsaved_scripts(tab_id, &files);
        self.activate_tab(ix, window, cx);
        self.start_progress(ix, scope.clone(), cx);
        self.reveal_bottom_view(BottomView::Log, cx);
        self.set_status(format!("Running {scope}…"), cx);

        cx.spawn_in(window, async move |this, cx| {
            let started = Instant::now();
            let opened = cx
                .background_spawn(async move {
                    db::Session::connect(&conn)
                        .map_err(|e| format!("connection failed: {}", db::describe(&e)))
                })
                .await;
            let mut session = match opened {
                Ok(session) => session,
                Err(err) => {
                    this.update_in(cx, |this, window, cx| {
                        this.on_query_error(tab_id, epoch, None, &err, window, cx);
                    })
                    .ok();
                    return;
                }
            };
            let token = session.cancel_token();
            this.update(cx, |this, _| this.publish_cancel(tab_id, epoch, token))
                .ok();

            let (tx, mut events) = futures::channel::mpsc::unbounded();
            let running = cx.background_spawn(async move {
                let mut schema_changed = false;
                let result = run_batch(&mut session, files, limits, &tx, &mut schema_changed);
                (session, result, schema_changed)
            });
            while let Some(event) = events.next().await {
                this.update(cx, |this, cx| this.on_run_event(tab_id, epoch, event, cx))
                    .ok();
            }
            let (session, result, schema_changed) = running.await;
            let elapsed = started.elapsed();

            this.update_in(cx, |this, window, cx| {
                // A batch that failed partway still committed the files before
                // the failing one; their DDL counts even though the run errs.
                if result.is_err() && schema_changed {
                    this.invalidate_lsp_schema();
                }
                match result {
                    Ok(run) => this.on_query_ok(tab_id, epoch, session, &run, &scope, elapsed, cx),
                    Err(err) => this.on_query_error(tab_id, epoch, Some(session), &err, window, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Close off a run tab's batch once its work has settled: mark what
    /// never ran skipped and let its session go — a run tab runs one batch,
    /// so an idle connection would only be held for nothing. A no-op on an
    /// editor tab.
    pub(in crate::app) fn finish_script_run(&mut self, tab_id: u64) {
        if let Some(tab) = self.tab_by_id_mut(tab_id)
            && let Some(run) = tab.run.as_mut()
        {
            run.finish();
            tab.session = None;
        }
    }

    /// Apply a runner event to run tab `tab_id` — at `ix` on the tab bar, or
    /// parked — keeping its status-bar progress current like any run's.
    pub(in crate::app) fn on_script_run_event(
        &mut self,
        tab_id: u64,
        ix: Option<usize>,
        event: db::RunEvent,
        cx: &mut Context<Self>,
    ) {
        let shown = ix.is_some_and(|ix| ix == self.active_tab);
        let follow = shown && self.log_at_bottom();
        let Some(tab) = self.tab_by_id_mut(tab_id) else {
            return;
        };
        if let Some(progress) = tab.progress.as_mut() {
            match &event {
                db::RunEvent::Statement { n, total } => progress.statement = Some((*n, *total)),
                db::RunEvent::File(label) => {
                    progress.file = Some(SharedString::from(label.clone()));
                    progress.statement = None;
                }
                _ => {}
            }
        }
        let rows = apply_event(tab, event);
        let Some(ix) = ix.filter(|_| shown) else {
            // Parked or in the background: nothing on screen to update.
            return;
        };
        if rows {
            self.reveal_bottom_view(BottomView::Data, cx);
        }
        self.show_tab_result(ix, cx);
        if follow {
            self.log_scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// Show row `ix` of the active run tab in the bottom panel.
    pub(in crate::app) fn select_script_entry(&mut self, ix: usize, cx: &mut Context<Self>) {
        let active = self.active_tab;
        let Some(tab) = self.tabs.get_mut(active) else {
            return;
        };
        let EditorTab { run, result, .. } = tab;
        let Some(run) = run.as_mut() else {
            return;
        };
        run.select(ix, result);
        // A script with rows to show shows them; otherwise its log.
        let view = if result.results.is_empty() {
            BottomView::Log
        } else {
            BottomView::Data
        };
        self.reveal_bottom_view(view, cx);
        self.show_tab_result(active, cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{ScriptRun, ScriptStatus};
    use crate::app::tab::TabResult;
    use crate::db;
    use std::path::PathBuf;
    use std::time::Duration;

    fn run(n: usize) -> ScriptRun {
        let files: Vec<(String, PathBuf)> = (0..n)
            .map(|i| (format!("{i}.sql"), PathBuf::from(format!("/w/{i}.sql"))))
            .collect();
        ScriptRun::new(&files, "test".into())
    }

    fn set(name: &str) -> db::ResultSet {
        db::ResultSet {
            statement: 1,
            label: name.to_string(),
            columns: Vec::new(),
            rows: db::Rows::new(),
            truncated_from: None,
        }
    }

    fn statuses(run: &ScriptRun) -> Vec<ScriptStatus> {
        run.entries.iter().map(|e| e.status).collect()
    }

    /// A failure stops the run: the failed script is marked, the rest are
    /// skipped once the run is over.
    #[test]
    fn failure_skips_the_rest() {
        let mut run = run(3);
        let mut result = TabResult::default();
        run.start_next(&mut result);
        run.finish_current(Duration::from_millis(5), 2, None);
        run.start_next(&mut result);
        run.finish_current(Duration::from_millis(5), 0, Some("boom"));
        run.finish();
        assert_eq!(
            statuses(&run),
            [
                ScriptStatus::Ok,
                ScriptStatus::Failed,
                ScriptStatus::Skipped
            ]
        );
        assert_eq!(run.entries[0].statements, 2);
        assert!(!run.is_running());
    }

    /// While following, each script is shown as it starts and its sets go
    /// straight to the shown output; once the user picks a row, sets of the
    /// running script wait in its entry and come back when it is shown.
    #[test]
    fn results_follow_the_shown_script() {
        let mut run = run(2);
        let mut result = TabResult::default();
        run.start_next(&mut result);
        run.push_result(set("a"), &mut result);
        assert_eq!(result.results.len(), 1);
        run.finish_current(Duration::ZERO, 1, None);

        run.select(0, &mut result);
        run.start_next(&mut result);
        assert_eq!(run.selected, 0, "a picked row is not followed away from");
        run.push_result(set("b"), &mut result);
        assert_eq!(result.results[0].label, "a");
        assert_eq!(result.results.len(), 1);

        run.select(1, &mut result);
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0].label, "b");
        run.select(0, &mut result);
        assert_eq!(result.results[0].label, "a");
    }

    /// Lines go to the running script, or to the run when none is; the Log
    /// view shows the run's lines above the selected script's.
    #[test]
    fn log_lines_are_filed_by_script() {
        let mut run = run(2);
        let mut result = TabResult::default();
        run.push_log("header".into());
        run.start_next(&mut result);
        run.push_log("first".into());
        run.finish_current(Duration::ZERO, 1, None);
        run.start_next(&mut result);
        run.push_log("second".into());
        assert_eq!(run.shown_log(), ["header", "second"]);
        run.select(0, &mut result);
        assert_eq!(run.shown_log(), ["header", "first"]);
    }

    /// A script still marked running when the run ends — its connection
    /// died under it — counts as failed.
    #[test]
    fn interrupted_script_fails() {
        let mut run = run(2);
        let mut result = TabResult::default();
        run.start_next(&mut result);
        run.finish();
        assert_eq!(
            statuses(&run),
            [ScriptStatus::Failed, ScriptStatus::Skipped]
        );
    }
}
