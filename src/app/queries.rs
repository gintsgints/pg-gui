//! Running SQL: the statement under the cursor, batches of script files and
//! EXPLAIN, on the tab's own session — plus the event stream, settle and
//! error paths every run shares, cancel, and Fetch More.

use std::path::{Path, PathBuf};

use futures::StreamExt as _;
use gpui::{
    AppContext as _, Context, EntityInputHandler as _, ParentElement as _, SharedString,
    Styled as _, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};

use crate::app::params::Action;
use crate::app::{BottomView, Outcome, PgGuiApp, mask_credentials};
use crate::{
    CancelQuery, Commit, ExplainAnalyze, ExplainPlan, Rollback, RunQuery, RunScripts,
    ToggleAutocommit, db, params, plan, statement,
};

/// Where a finished run's tab is, as [`PgGuiApp::settle_session`] found it.
#[derive(Clone, Copy)]
enum Settled {
    /// On the tab bar, at this index.
    Shown(usize),
    /// Parked with a connection other than the active one.
    Parked,
}

impl PgGuiApp {
    /// The SQL an action should operate on, with a scope label for status
    /// messages: the selected block when there is a selection, otherwise
    /// the statement the cursor is on (or, when the cursor sits after a
    /// statement, the one to its left), which gets selected so it's clear
    /// which one was used.
    pub(in crate::app) fn sql_under_cursor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(String, &'static str)> {
        let selection = self.editor().update(cx, |state, cx| {
            state
                .selected_text_range(false, window, cx)
                .filter(|sel| !sel.range.is_empty())
                .and_then(|sel| state.text_for_range(sel.range, &mut None, window, cx))
                .filter(|text| !text.trim().is_empty())
        });
        if let Some(sql) = selection {
            return Some((sql, "selection"));
        }
        let sql = self.editor().update(cx, |state, cx| {
            let text = state.value();
            let range = statement::at(&text, state.cursor())?;
            let sql = text[range.clone()].to_string();
            state.set_selected_range(range, cx);
            Some(sql)
        })?;
        Some((sql, "statement"))
    }

    /// Run the SQL under the cursor (cmd-enter), asking for its `$n`
    /// parameters first when its comments do not supply them.
    pub(in crate::app) fn run_query(
        &mut self,
        _: &RunQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_parameterized(Action::Run, false, window, cx);
    }

    /// Run `sql` on tab `ix`; `bindings` holds the parameter values per
    /// statement ([`db::Session::run_bound`]).
    pub(in crate::app) fn execute_run(
        &mut self,
        ix: usize,
        sql: String,
        scope: &'static str,
        bindings: Vec<Option<params::Binding>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The input may be showing the masked value; the config always
        // holds the real connection string.
        let conn = self.config.connection_string.clone();
        let tab_id = self.tabs[ix].id;
        let autocommit = self.tabs[ix].autocommit;
        let limits = self.row_limits();
        let epoch = self.tabs[ix].epoch;
        // Move the tab's live session into the worker (opened lazily below on
        // the first Run). A single SELECT-style statement pages through a
        // server-side cursor on that connection; scripts and DML run directly.
        let session = self.tabs[ix].session.take();
        self.start_progress(ix, scope, cx);
        self.log_run_header(ix, scope);
        // The run streams its own result sets in; drop the previous Run's so
        // the selector only ever shows this one's.
        self.tabs[ix].result.results.clear();
        self.tabs[ix].result.selected = 0;
        self.tabs[ix].result.has_more = false;
        if ix == self.active_tab {
            self.show_tab_result(ix, cx);
        }
        self.set_status(format!("Running {scope}…"), cx);

        cx.spawn_in(window, async move |this, cx| {
            let started = std::time::Instant::now();
            // Open the session on the first Run, off the UI thread.
            let opened = cx
                .background_spawn(async move {
                    match session {
                        Some(session) => Ok(session),
                        None => db::Session::connect(&conn)
                            .map_err(|e| format!("connection failed: {}", db::describe(&e))),
                    }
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
            // Publish the cancel token so Cancel can abort the query below.
            let token = session.cancel_token();
            this.update(cx, |this, _| this.publish_cancel(tab_id, epoch, token))
                .ok();

            // The run pushes a log line (and a result set) per statement as
            // it goes; apply them here while the block keeps running, then
            // wait for the run itself to finish.
            let (tx, mut events) = futures::channel::mpsc::unbounded();
            let running = cx.background_spawn(async move {
                let result = session.run_bound(&sql, &bindings, limits, autocommit, &tx);
                (session, result)
            });
            while let Some(event) = events.next().await {
                this.update(cx, |this, cx| this.on_run_event(tab_id, epoch, event, cx))
                    .ok();
            }
            let (session, result) = running.await;
            let elapsed = started.elapsed();

            this.update_in(cx, |this, window, cx| match result {
                Ok(run) => this.on_query_ok(tab_id, epoch, session, &run, scope, elapsed, cx),
                Err(err) => this.on_query_error(tab_id, epoch, Some(session), &err, window, cx),
            })
            .ok();
        })
        .detach();
    }

    /// Explain the statement under the cursor and draw its plan as a flame
    /// graph (cmd-e).
    pub(in crate::app) fn explain_plan(
        &mut self,
        _: &ExplainPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_explain(false, window, cx);
    }

    /// The same, with `ANALYZE` (cmd-shift-e): the widths are then the time
    /// actually spent per node rather than the planner's estimate — at the
    /// price of really executing the statement, inside the tab's transaction
    /// when autocommit is off.
    pub(in crate::app) fn explain_analyze(
        &mut self,
        _: &ExplainAnalyze,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_explain(true, window, cx);
    }

    /// Run an `EXPLAIN` on the active tab's session and hand the plan to the
    /// Plan view. Mirrors [`Self::run_query`] — same session, same
    /// autocommit/transaction, same cancel token — but the statement's output
    /// is one JSON document rather than a stream of result sets, so it takes
    /// no progress channel.
    fn start_explain(&mut self, analyze: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.start_parameterized(Action::Explain { analyze }, false, window, cx);
    }

    /// Explain `sql` on tab `ix`, with `binding`'s values substituted for its
    /// `$n` — Postgres cannot plan a statement whose parameters are unbound.
    #[allow(clippy::too_many_arguments)] // One run's worth of context, passed straight through.
    pub(in crate::app) fn execute_explain(
        &mut self,
        ix: usize,
        sql: String,
        scope: &'static str,
        analyze: bool,
        binding: Option<&params::Binding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let explained = match binding.map(|b| b.apply(&sql)).transpose() {
            Ok(substituted) => substituted.map_or_else(|| sql.clone(), |s| s.sql),
            Err(err) => {
                self.set_status(format!("Explain failed: {err}"), cx);
                return;
            }
        };
        let conn = self.config.connection_string.clone();
        let tab_id = self.tabs[ix].id;
        let autocommit = self.tabs[ix].autocommit;
        let epoch = self.tabs[ix].epoch;
        let session = self.tabs[ix].session.take();
        let verb = if analyze {
            "Explaining (analyze)"
        } else {
            "Explaining"
        };
        self.start_progress(ix, format!("{verb} {scope}"), cx);
        self.log_run_header(ix, &format!("{verb} {scope}"));
        if let Some(binding) = binding {
            self.push_log(tab_id, format!("   params: {}", binding.notation()));
        }
        self.set_status(format!("{verb} {scope}…"), cx);

        cx.spawn_in(window, async move |this, cx| {
            let started = std::time::Instant::now();
            let opened = cx
                .background_spawn(async move {
                    match session {
                        Some(session) => Ok(session),
                        None => db::Session::connect(&conn)
                            .map_err(|e| format!("connection failed: {}", db::describe(&e))),
                    }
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
            // `EXPLAIN (ANALYZE)` runs the statement for real, so it is as
            // cancellable as a Run.
            let token = session.cancel_token();
            this.update(cx, |this, _| this.publish_cancel(tab_id, epoch, token))
                .ok();

            let (session, result) = cx
                .background_spawn(async move {
                    let result = session.explain(&explained, analyze, autocommit);
                    (session, result)
                })
                .await;
            let elapsed = started.elapsed();

            this.update_in(cx, |this, window, cx| match result {
                Ok(json) => {
                    this.on_plan_ok(tab_id, epoch, session, &json, &sql, analyze, elapsed, cx);
                }
                Err(err) => this.on_query_error(tab_id, epoch, Some(session), &err, window, cx),
            })
            .ok();
        })
        .detach();
    }

    /// Settle a finished `EXPLAIN`: put its session back, parse the plan onto
    /// the tab and show it. A plan that will not parse is reported in the log
    /// rather than thrown away silently — the JSON came from the server, so a
    /// failure here is pg-gui's problem to see.
    #[allow(clippy::too_many_arguments)]
    fn on_plan_ok(
        &mut self,
        tab_id: u64,
        epoch: u64,
        session: db::Session,
        json: &str,
        sql: &str,
        analyze: bool,
        elapsed: std::time::Duration,
        cx: &mut Context<Self>,
    ) {
        // `EXPLAIN (ANALYZE)` really runs the statement, so it raises whatever
        // notices the statement does; they belong in the log like a Run's,
        // whether or not the tab is still there to show the plan. A superseded
        // run's notices describe the previous server.
        let mut session = session;
        if self.is_current(tab_id, epoch) {
            for notice in session.take_notices() {
                self.push_log(tab_id, notice);
            }
        }
        let Some(settled) = self.settle_session(tab_id, epoch, session) else {
            return;
        };

        let parsed = plan::parse(json, analyze, sql);
        let plan = match parsed {
            Ok(plan) => plan,
            Err(err) => {
                self.push_log(tab_id, format!("EXPLAIN: {err}"));
                let Settled::Shown(ix) = settled else {
                    self.note_background(tab_id, "could not read the plan", Outcome::Failed, cx);
                    return;
                };
                self.bottom_view = BottomView::Log;
                self.show_tab_result(ix, cx);
                self.set_status("Could not read the plan — see the log", cx);
                return;
            }
        };

        let verb = if analyze {
            "explain analyze"
        } else {
            "explain"
        };
        let status = format!(
            "{verb}: {} node(s), {} deep — {} in {elapsed:.0?}",
            plan.nodes, plan.depth, plan.summary,
        );
        self.push_log(tab_id, status.clone());
        if let Some(tab) = self.tab_by_id_mut(tab_id) {
            tab.result.plan = Some(plan);
            // A new plan starts unzoomed; the old focus is a path into a tree
            // that no longer exists.
            tab.result.plan_focus = None;
        }
        let Settled::Shown(ix) = settled else {
            self.note_background(tab_id, &status, Outcome::Done, cx);
            return;
        };
        self.bottom_view = BottomView::Plan;
        if !self.config.results_panel_visible {
            self.config.results_panel_visible = true;
            self.schedule_save(cx);
        }
        self.show_tab_result(ix, cx);
        self.set_status(status, cx);
    }

    /// The picked scripts as `(label, path)`, in run order. The label is
    /// the path relative to the working folder — what the panel shows —
    /// since the absolute path is mostly noise in a log line.
    fn selected_script_batch(&self) -> Vec<(String, PathBuf)> {
        self.selected_script_paths()
            .into_iter()
            .map(|path| {
                let label = self.script_label(&path);
                (label, path)
            })
            .collect()
    }

    /// How a script is named in a log line and in the run confirmation: its
    /// path relative to the working folder — what the panel shows — since
    /// the absolute path is mostly noise.
    pub(in crate::app) fn script_label(&self, path: &Path) -> String {
        self.config
            .working_dir
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path)
            .display()
            .to_string()
    }

    /// A batch reads its scripts from disk, so a tab still holding unsaved
    /// edits to one of them would run something other than what its editor
    /// shows; note that in the log rather than silently running the old
    /// text.
    fn note_unsaved_scripts(&mut self, tab_id: u64, files: &[(String, PathBuf)]) {
        let unsaved: Vec<String> = files
            .iter()
            .filter(|(_, path)| {
                self.tabs
                    .iter()
                    .any(|tab| tab.dirty && tab.path.as_deref() == Some(path.as_path()))
            })
            .map(|(label, _)| label.clone())
            .collect();
        for label in unsaved {
            self.push_log(
                tab_id,
                format!("note: {label} has unsaved edits in a tab — the file on disk is what runs"),
            );
        }
    }

    /// Run the scripts picked in the files panel, in tree order, on the
    /// active tab's session — so they see that tab's autocommit setting,
    /// its open transaction, and report into the connection's log next to
    /// ordinary Runs.
    /// Each file is a separate `Session::run`, headed by its own log line,
    /// and the batch stops at the first file that fails (like
    /// `psql -v ON_ERROR_STOP=1`, which is how `sql/00-run-init.sh` applies
    /// the same files). Files that already ran stay committed unless the
    /// tab is holding a transaction open.
    pub(in crate::app) fn run_scripts(
        &mut self,
        _: &RunScripts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        if tab.running {
            return;
        }
        let files = self.selected_script_batch();
        if files.is_empty() {
            self.set_status("No scripts selected", cx);
            return;
        }
        self.prompt_run_scripts(files, window, cx);
    }

    /// Run one script picked from the files panel's context menu. Goes
    /// through the same confirmation as a batch: it is still a file the user
    /// is not necessarily looking at, run against whatever connection the
    /// window happens to be on.
    pub(in crate::app) fn run_one_script(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        if tab.running {
            return;
        }
        let label = self.script_label(&path);
        self.prompt_run_scripts(vec![(label, path)], window, cx);
    }

    /// The name the current connection goes by in the UI — its saved name,
    /// or its URL with the password masked when it has none.
    pub(in crate::app) fn connection_label(&self) -> String {
        self.config
            .recent_connections
            .iter()
            .find(|c| c.url == self.config.connection_string && !c.name.is_empty())
            .map_or_else(
                || mask_credentials(&self.config.connection_string),
                |c| c.name.clone(),
            )
    }

    /// Confirm a batch before it runs. A batch is the one action here that
    /// executes files the user is not looking at — several of them, against
    /// whatever connection the window happens to be on — so it names the
    /// target and lists the files rather than starting on a stray
    /// cmd-shift-enter.
    fn prompt_run_scripts(
        &mut self,
        files: Vec<(String, PathBuf)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A long selection would push the buttons off-screen; the tail is
        // summarised instead.
        const SHOWN: usize = 12;

        if window.has_active_dialog(cx) {
            return;
        }
        let count = files.len();
        let target = self.connection_label();
        let listed: Vec<String> = files
            .iter()
            .take(SHOWN)
            .map(|(label, _)| label.clone())
            .collect();
        let rest = count.saturating_sub(listed.len());
        let app = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let (run, files) = (app.clone(), files.clone());
            let mut list = v_flex().gap_0p5();
            for label in listed.clone() {
                list = list.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(label),
                );
            }
            if rest > 0 {
                list = list.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("…and {rest} more")),
                );
            }
            dialog
                .title("Run scripts")
                // Enter runs, Escape cancels (the dialog's own binding).
                .on_ok({
                    let (run, files) = (run.clone(), files.clone());
                    move |_, window, cx| {
                        let files = files.clone();
                        run.update(cx, |this, cx| this.start_script_run(files, window, cx))
                            .is_ok()
                    }
                })
                .w(px(480.))
                .child(
                    v_flex()
                        .gap_4()
                        .pb_2()
                        .child(
                            div()
                                .text_sm()
                                .child(format!("Run {count} script(s) on “{target}”?")),
                        )
                        .child(list)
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
                                    Button::new("run")
                                        .primary()
                                        .label(format!("Run {count} script(s)"))
                                        .on_click(move |_, window, cx| {
                                            window.close_dialog(cx);
                                            let files = files.clone();
                                            run.update(cx, |this, cx| {
                                                this.start_script_run(files, window, cx);
                                            })
                                            .ok();
                                        }),
                                ),
                        ),
                )
        });
    }

    /// Run a confirmed batch: see [`PgGuiApp::run_scripts`].
    fn start_script_run(
        &mut self,
        files: Vec<(String, PathBuf)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        if tab.running {
            return;
        }
        let count = files.len();

        let conn = self.config.connection_string.clone();
        let ix = self.active_tab;
        let tab_id = self.tabs[ix].id;
        let autocommit = self.tabs[ix].autocommit;
        let limits = self.row_limits();
        let epoch = self.tabs[ix].epoch;
        let session = self.tabs[ix].session.take();
        self.start_progress(ix, format!("{count} script(s)"), cx);
        self.log_run_header(ix, &format!("{count} script(s)"));
        self.tabs[ix].result.results.clear();
        self.tabs[ix].result.selected = 0;
        self.tabs[ix].result.has_more = false;
        self.note_unsaved_scripts(tab_id, &files);
        // The per-file lines are the point of a batch; show the log rather
        // than whatever table the tab was left on, and reveal the panel if
        // it was hidden — otherwise the run reports into nothing visible.
        self.bottom_view = BottomView::Log;
        if !self.config.results_panel_visible {
            self.config.results_panel_visible = true;
            self.schedule_save(cx);
        }
        self.show_tab_result(ix, cx);
        self.set_status(format!("Running {count} script(s)…"), cx);

        cx.spawn_in(window, async move |this, cx| {
            let started = std::time::Instant::now();
            let opened = cx
                .background_spawn(async move {
                    match session {
                        Some(session) => Ok(session),
                        None => db::Session::connect(&conn)
                            .map_err(|e| format!("connection failed: {}", db::describe(&e))),
                    }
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
                let result = run_files(
                    &mut session,
                    files,
                    limits,
                    autocommit,
                    &tx,
                    &mut schema_changed,
                );
                (session, result, schema_changed)
            });
            while let Some(event) = events.next().await {
                this.update(cx, |this, cx| this.on_run_event(tab_id, epoch, event, cx))
                    .ok();
            }
            let (session, result, schema_changed) = running.await;
            let elapsed = started.elapsed();
            let scope = format!("{count} script(s)");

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

    /// Put a finished query's session back on its tab and clear the running
    /// state. Returns where the tab is — on the tab bar, or parked with its
    /// connection — or `None` when the tab was closed, its connection was
    /// re-pointed underneath it, or the connection died (session discarded
    /// so the next Run reconnects).
    fn settle_session(&mut self, tab_id: u64, epoch: u64, session: db::Session) -> Option<Settled> {
        let shown = self.tab_index_by_id(tab_id);
        let tab = self.tab_by_id_mut(tab_id)?;
        // A re-pointed tab already cleared its running state, and may have
        // started new work since; the old server's session just goes.
        if epoch != tab.epoch {
            return None;
        }
        tab.running = false;
        tab.progress = None;
        tab.cancel = None;
        if session.is_closed() {
            tab.session = None;
            tab.result.has_more = false;
            return None;
        }
        tab.session = Some(session);
        Some(shown.map_or(Settled::Parked, Settled::Shown))
    }

    /// Whether work started on tab `tab_id` at `epoch` still belongs to it:
    /// the tab is open (on the tab bar or parked) and its session was not
    /// torn down since.
    fn is_current(&self, tab_id: u64, epoch: u64) -> bool {
        self.tab_index_by_id(tab_id)
            .map(|ix| &self.tabs[ix])
            .or_else(|| {
                self.workspaces
                    .values()
                    .flat_map(|workspace| workspace.tabs.iter())
                    .find(|tab| tab.id == tab_id)
            })
            .is_some_and(|tab| tab.epoch == epoch)
    }

    /// Hand a run's cancel token to its tab, wherever it is, so Cancel (or
    /// closing the tab) can abort it.
    fn publish_cancel(&mut self, tab_id: u64, epoch: u64, token: postgres::CancelToken) {
        if let Some(tab) = self.tab_by_id_mut(tab_id).filter(|tab| tab.epoch == epoch) {
            tab.cancel = Some(token);
        }
    }

    /// Report work that finished on a tab parked with another connection:
    /// a status line naming the connection, since it is not on screen, and
    /// the outcome on its workspace, which the status bar keeps showing
    /// until the connection is selected again. The details are in that
    /// tab's log.
    fn note_background(
        &mut self,
        tab_id: u64,
        what: &str,
        outcome: Outcome,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.parked_key_of(tab_id).map(str::to_string) else {
            return;
        };
        if let Some(workspace) = self.workspaces.get_mut(&key) {
            // A failure stays reported until it is seen, whatever finishes
            // after it.
            if workspace.outcome != Some(Outcome::Failed) {
                workspace.outcome = Some(outcome);
            }
        }
        cx.notify();
        let summary = what.lines().next().unwrap_or_default();
        self.set_status(
            format!("{} (background): {summary}", self.key_label(&key)),
            cx,
        );
    }

    /// Apply one streamed run event: a log line for the connection's log, or
    /// progress or a result set for its tab — a set joins the selector and is
    /// shown right away, so a long block's output appears statement by
    /// statement instead of all at the end.
    fn on_run_event(
        &mut self,
        tab_id: u64,
        epoch: u64,
        event: db::RunEvent,
        cx: &mut Context<Self>,
    ) {
        if !self.is_current(tab_id, epoch) {
            return;
        }
        // `ix` is set only for a tab on the tab bar; a parked one still
        // collects its progress and result sets, just without the UI.
        let ix = self.tab_index_by_id(tab_id);
        let mut rows = false;
        let mut logged = false;
        match event {
            // The log belongs to the connection, so a line still lands when
            // the tab that started the run has been closed.
            db::RunEvent::Log(line) | db::RunEvent::Notice(line) => {
                self.push_log(tab_id, line);
                logged = true;
            }
            // Progress, not output: these move the status bar's indicator on
            // and stay out of the message log.
            db::RunEvent::Statement { n, total } => {
                if let Some(progress) = self
                    .tab_by_id_mut(tab_id)
                    .and_then(|tab| tab.progress.as_mut())
                {
                    progress.statement = Some((n, total));
                }
            }
            db::RunEvent::File(label) => {
                if let Some(progress) = self
                    .tab_by_id_mut(tab_id)
                    .and_then(|tab| tab.progress.as_mut())
                {
                    progress.file = Some(SharedString::from(label));
                    // Each file numbers its statements from 1 again; drop the
                    // previous file's count until this one announces its first.
                    progress.statement = None;
                }
            }
            db::RunEvent::Result(set) => {
                let Some(tab) = self.tab_by_id_mut(tab_id) else {
                    return;
                };
                rows = !set.rows.is_empty();
                let result = &mut tab.result;
                result.selected = result.results.len();
                result.results.push(set);
            }
        }
        let Some(ix) = ix else {
            // Parked: nothing on screen to update.
            return;
        };
        // A log line leaves the table as it was; the Log view reads the
        // connection's log directly.
        if ix == self.active_tab && !logged {
            self.show_tab_result(ix, cx);
        }
        // Reveal the results panel (cmd-3) when a statement returns rows so
        // the output isn't silently hidden, and switch the panel back to the
        // table in case the log was left showing from an earlier run.
        if rows {
            self.reveal_bottom_view(BottomView::Data, cx);
        } else if logged && ix == self.active_tab && self.show_log_for_run(ix) {
            // Nothing to put on the table: a script of DDL and DML returns no
            // result set at all, so the run's only output is the log. Show it,
            // or the whole run plays out behind an empty table.
            self.reveal_bottom_view(BottomView::Log, cx);
        }
        cx.notify();
    }

    /// Whether this log line should pull the bottom panel over to the log:
    /// the run has produced no result set, so the table has nothing to show,
    /// and it has not already done so once (see [`RunProgress::log_shown`]).
    fn show_log_for_run(&mut self, ix: usize) -> bool {
        if !self.tabs[ix].result.results.is_empty() {
            return false;
        }
        match self.tabs[ix].progress.as_mut() {
            // No progress entry: the line comes from outside a run, which has
            // its own idea of which view to show.
            None => false,
            Some(progress) => !std::mem::replace(&mut progress.log_shown, true),
        }
    }

    /// Switch the bottom panel to `view` and open the panel (cmd-3) if it is
    /// closed, so a run's output is never produced into a hidden panel.
    pub(in crate::app) fn reveal_bottom_view(&mut self, view: BottomView, cx: &mut Context<Self>) {
        self.bottom_view = view;
        if !self.config.results_panel_visible {
            self.config.results_panel_visible = true;
            self.schedule_save(cx);
        }
    }

    /// Settle a finished run: put its session back on the tab and report what
    /// it did. The rows and log lines already arrived through
    /// [`Self::on_run_event`].
    #[allow(clippy::too_many_arguments)]
    fn on_query_ok(
        &mut self,
        tab_id: u64,
        epoch: u64,
        session: db::Session,
        run: &db::RunResult,
        scope: &str,
        elapsed: std::time::Duration,
        cx: &mut Context<Self>,
    ) {
        if self.tab_index_by_id(tab_id).is_none() && self.parked_key_of(tab_id).is_none() {
            // Its tab was closed and the run finished before the cancel
            // reached it; the session and the log go with the tab.
            if run.schema_changed {
                self.invalidate_lsp_schema();
            }
            self.set_status(
                format!("{scope} finished in {elapsed:.0?} after its tab was closed"),
                cx,
            );
            return;
        }
        let Some(settled) = self.settle_session(tab_id, epoch, session) else {
            return;
        };
        let db::RunResult {
            statements,
            more,
            schema_changed,
        } = *run;
        if let Some(tab) = self.tab_by_id_mut(tab_id) {
            tab.result.has_more = more;
        }
        let Settled::Shown(ix) = settled else {
            // The language server follows the active connection only, and
            // reloads its schema when this one is selected again.
            self.note_background(
                tab_id,
                &format!("{scope} finished in {elapsed:.0?}, {statements} statement(s)"),
                Outcome::Done,
                cx,
            );
            return;
        };
        if schema_changed {
            self.invalidate_lsp_schema();
        }
        let result = &self.tabs[ix].result;
        let row_count = result.selected().map_or(0, |set| set.rows.len());
        // A capped set says how far short of the server's count it stops, so
        // missing rows are never a surprise.
        let of_txt = result
            .selected()
            .and_then(|set| set.truncated_from)
            .map_or(String::new(), |total| format!(" of {total}"));
        let sets = result.results.len();
        if ix == self.active_tab {
            cx.notify();
        }
        let more_txt = if more { ", more available" } else { "" };
        let sets_txt = if sets > 1 {
            format!(" of {sets} result sets")
        } else {
            String::new()
        };
        self.set_status(
            format!(
                "{scope}: {statements} statement(s) executed in {elapsed:.0?} — showing {row_count}{of_txt} row(s){sets_txt}{more_txt}"
            ),
            cx,
        );
    }

    /// Record a failed query on its tab: keep a live session (so an aborted
    /// transaction can still be rolled back), discard a dead or superseded
    /// one, clear the tab's result, and surface the error.
    fn on_query_error(
        &mut self,
        tab_id: u64,
        epoch: u64,
        session: Option<db::Session>,
        err: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let summary = err.lines().next().unwrap_or_default();
        let shown = self.tab_index_by_id(tab_id);
        if shown.is_none() && self.parked_key_of(tab_id).is_none() {
            // Its tab was closed mid-run, which cancels it; a dialog over a
            // tab that is no longer there would only puzzle.
            self.set_status(format!("Error after its tab was closed: {summary}"), cx);
            return;
        }
        if !self.is_current(tab_id, epoch) {
            // Its connection was re-pointed underneath it, which already
            // reset the tab: the error is about a server the tab has left.
            self.set_status(format!("Error from the previous server: {summary}"), cx);
            return;
        }
        // The statements that did run were logged as they went; the error
        // closes the log off. Their result sets stay on the selector.
        self.push_log(tab_id, err.to_string());
        if let Some(tab) = self.tab_by_id_mut(tab_id) {
            tab.running = false;
            tab.progress = None;
            tab.cancel = None;
            tab.session = session.filter(|s| !s.is_closed());
            tab.result.has_more = false;
        }
        let Some(ix) = shown else {
            // Parked: no dialog over a connection the error has nothing to do
            // with; the full error waits in the tab's log.
            self.note_background(tab_id, &format!("error: {summary}"), Outcome::Failed, cx);
            return;
        };
        if ix == self.active_tab {
            // Switch to the log so the error line the run just appended is
            // visible instead of hiding behind the table.
            self.reveal_bottom_view(BottomView::Log, cx);
            self.show_tab_result(ix, cx);
        }
        self.show_query_error(err, window, cx);
    }

    /// Cancel the query in flight on the active tab, over a side connection.
    /// The in-flight Run reports the cancellation and clears its own running
    /// state when it returns.
    pub(in crate::app) fn cancel_query(
        &mut self,
        _: &CancelQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        if !tab.running {
            return;
        }
        let Some(token) = tab.cancel.clone() else {
            return;
        };
        self.set_status("Cancelling…", cx);
        Self::cancel_in_background(token, window, cx);
    }

    /// Cancel the query `token` belongs to, over a side connection opened off
    /// the UI thread. A failure is reported in the status bar.
    pub(in crate::app) fn cancel_in_background(
        token: postgres::CancelToken,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move { db::cancel(&token) }).await;
            if let Err(err) = result {
                this.update(cx, |this, cx| {
                    this.set_status(format!("Cancel failed: {err}"), cx);
                })
                .ok();
            }
        })
        .detach();
    }

    /// Surface a failed execution in a dialog — the status bar alone is
    /// easy to miss, and postgres errors are often too long to fit there.
    pub(in crate::app) fn show_query_error(
        &mut self,
        error: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The dialog gets the full multi-line cause; the single-line
        // status bar keeps just the summary.
        let summary = error.lines().next().unwrap_or_default();
        self.set_status(format!("Error: {summary}"), cx);
        let message = SharedString::from(error.to_string());
        window.open_dialog(cx, move |dialog, _, cx| {
            dialog.title("Query failed").w(px(520.)).child(
                div()
                    .pb_2()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(message.clone()),
            )
        });
    }

    /// The row limits a Run takes from config: `fetch_size` per cursor batch
    /// and `max_result_rows` for everything else (`0` means no cap).
    fn row_limits(&self) -> db::RowLimits {
        db::RowLimits {
            batch_size: self.config.fetch_size.max(1),
            max_rows: (self.config.max_result_rows > 0).then_some(self.config.max_result_rows),
        }
    }

    /// Fetch More: pull the next batch from the active tab's open cursor and
    /// append it to the results table.
    pub(in crate::app) fn fetch_more_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.active_tab;
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        if tab.running || !tab.result.has_more {
            return;
        }
        let Some(mut session) = tab.session.take() else {
            return;
        };
        let tab_id = tab.id;
        let epoch = tab.epoch;
        let batch_size = self.config.fetch_size.max(1);
        self.start_progress(ix, "more rows", cx);
        self.set_status("Fetching more rows…", cx);

        cx.spawn_in(window, async move |this, cx| {
            let started = std::time::Instant::now();
            let (mut session, result) = cx
                .background_spawn(async move {
                    let result = session.fetch_more(batch_size);
                    (session, result)
                })
                .await;
            // The fetch runs outside the Run path's progress channel, so its
            // notices are drained here instead.
            let notices = session.take_notices();
            let elapsed = started.elapsed();

            this.update_in(cx, |this, window, cx| match result {
                Ok((rows, more)) => {
                    let Some(settled) = this.settle_session(tab_id, epoch, session) else {
                        return;
                    };
                    for notice in notices {
                        this.push_log(tab_id, notice);
                    }
                    let fetched = rows.len();
                    let Some(tab) = this.tab_by_id_mut(tab_id) else {
                        return;
                    };
                    let result = &mut tab.result;
                    // Only a lone statement pages, so the cursor's rows
                    // belong to the one result set the run produced.
                    let total = match result.results.last_mut() {
                        Some(set) => {
                            set.rows.extend(rows.iter().cloned());
                            set.rows.len()
                        }
                        None => 0,
                    };
                    result.has_more = more;
                    let Settled::Shown(ix) = settled else {
                        return;
                    };
                    if ix == this.active_tab {
                        this.results.update(cx, |table, cx| {
                            table.delegate_mut().append_rows(rows, cx);
                            table.refresh(cx);
                        });
                    }
                    let more_txt = if more { ", more available" } else { "" };
                    this.set_status(
                        format!(
                            "Fetched {fetched} more row(s) in {elapsed:.0?} — {total} row(s) total{more_txt}"
                        ),
                        cx,
                    );
                }
                Err(err) => {
                    this.on_query_error(tab_id, epoch, Some(session), &err, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Toggle the active tab's autocommit mode. Turning it ON commits any
    /// transaction the tab left open while it was OFF.
    pub(in crate::app) fn toggle_autocommit(
        &mut self,
        _: &ToggleAutocommit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ix = self.active_tab;
        if self.tabs.get(ix).is_none_or(|tab| tab.running) {
            return;
        }
        let now_on = !self.tabs[ix].autocommit;
        self.tabs[ix].autocommit = now_on;
        // Remember the toggle as the default that seeds future tabs and
        // survives restart; without this the change is lost on exit.
        self.config.autocommit = now_on;
        self.save_config();
        if now_on && self.active_in_txn() {
            self.end_txn(true, window, cx);
        } else {
            self.set_status(
                format!("Autocommit {}", if now_on { "on" } else { "off" }),
                cx,
            );
            cx.notify();
        }
    }

    pub(in crate::app) fn commit_txn(
        &mut self,
        _: &Commit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_txn(true, window, cx);
    }

    pub(in crate::app) fn rollback_txn(
        &mut self,
        _: &Rollback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_txn(false, window, cx);
    }

    /// Commit or roll back the active tab's open transaction on its session.
    fn end_txn(&mut self, commit: bool, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.active_tab;
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        // Nothing to do without an open transaction, and never mid-query.
        if tab.running || !tab.session.as_ref().is_some_and(db::Session::in_txn) {
            return;
        }
        let Some(mut session) = tab.session.take() else {
            return;
        };
        let tab_id = tab.id;
        let epoch = tab.epoch;
        let verb = if commit { "Commit" } else { "Rollback" };
        self.start_progress(ix, verb, cx);
        self.set_status(
            if commit {
                "Committing…"
            } else {
                "Rolling back…"
            },
            cx,
        );

        cx.spawn_in(window, async move |this, cx| {
            let (session, result) = cx
                .background_spawn(async move {
                    // Only a commit can publish DDL to other connections.
                    let result = if commit {
                        session.commit()
                    } else {
                        session.rollback().map(|()| false)
                    };
                    (session, result)
                })
                .await;

            this.update_in(cx, |this, window, cx| match result {
                Ok(schema_changed) => {
                    if schema_changed {
                        this.invalidate_lsp_schema();
                    }
                    if this.settle_session(tab_id, epoch, session).is_some()
                        && let Some(tab) = this.tab_by_id_mut(tab_id)
                    {
                        // Ending the transaction closed any cursor with it.
                        tab.result.has_more = false;
                    }
                    this.set_status(if commit { "Committed" } else { "Rolled back" }, cx);
                    cx.notify();
                }
                Err(err) => {
                    this.on_query_error(tab_id, epoch, Some(session), &err, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }
}

/// Run `files` in order on `session`, stopping at the first failure.
/// `schema_changed` collects [`db::RunResult::schema_changed`] across the
/// files that finished, so the caller learns of committed DDL even when a
/// later file fails and the whole call returns `Err`.
fn run_files(
    session: &mut db::Session,
    files: Vec<(String, PathBuf)>,
    limits: db::RowLimits,
    autocommit: bool,
    progress: &db::Progress,
    schema_changed: &mut bool,
) -> Result<db::RunResult, String> {
    let mut statements = 0;
    let mut more = false;
    for (label, path) in files {
        let sql = std::fs::read_to_string(&path).map_err(|err| format!("{label}: {err}"))?;
        let _ = progress.unbounded_send(db::RunEvent::File(label.clone()));
        let _ = progress.unbounded_send(db::RunEvent::Log(format!("▶ {label}")));
        let run = session
            .run(&sql, limits, autocommit, progress)
            .map_err(|err| format!("{label}: {err}"))?;
        statements += run.statements;
        more = run.more;
        *schema_changed |= run.schema_changed;
    }
    Ok(db::RunResult {
        statements,
        more,
        schema_changed: *schema_changed,
    })
}
