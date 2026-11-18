//! Commands on the shown output: the connection's message log, switching
//! result sets, paging, selecting and copying cells/rows, and exporting to
//! CSV or INSERTs.

use std::collections::{HashMap, VecDeque};

use gpui::{AppContext as _, ClipboardItem, Context, SharedString, Window};
use gpui_component::table::{TableDelegate as _, TableSelection};

use crate::app::{LogLine, PgGuiApp};
use crate::{ClearRowSelection, CopyCell, ExportCsv, ExportInserts, SelectAllRows, db, export};

/// Most lines a connection's log keeps; the oldest go as new ones arrive.
/// The log outlives tabs and collects every run, so without a cap a long
/// session would grow it — and the Log view, which joins it per frame —
/// without bound.
pub(in crate::app) const LOG_CAP: usize = 10_000;

/// Which part of the connection's log the Log view shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum LogScope {
    /// Every tab's lines, including those of tabs closed since.
    AllTabs,
    /// Only the lines written for the active tab.
    ActiveTab,
}

impl LogScope {
    /// The other scope; the Log view's scope button flips between the two.
    pub(in crate::app) fn toggled(self) -> Self {
        match self {
            Self::AllTabs => Self::ActiveTab,
            Self::ActiveTab => Self::AllTabs,
        }
    }
}

/// Append `line` to `log`, dropping the oldest line once it holds
/// [`LOG_CAP`].
fn push_capped(log: &mut VecDeque<LogLine>, line: LogLine) {
    if log.len() >= LOG_CAP {
        log.pop_front();
    }
    log.push_back(line);
}

/// Re-tag the lines of tabs that came back from a park under a fresh id.
/// Lines of a tab missing from `ids` keep theirs; they then show only under
/// "All tabs".
pub(in crate::app) fn retag_log(log: &mut VecDeque<LogLine>, ids: &HashMap<u64, u64>) {
    for line in log {
        if let Some(&id) = ids.get(&line.tab) {
            line.tab = id;
        }
    }
}

impl PgGuiApp {
    /// Append a line to the connection's log on behalf of tab `tab_id`, which
    /// may already be closed. Follows the bottom when the view is there and
    /// the line is one it shows, so a long script's log stays live without
    /// yanking a user who scrolled up back down.
    pub(in crate::app) fn push_log(&mut self, tab_id: u64, text: impl Into<SharedString>) {
        let follow = self.log_shows(tab_id) && self.log_at_bottom();
        push_capped(
            &mut self.conn_log,
            LogLine {
                tab: tab_id,
                text: text.into(),
            },
        );
        if follow {
            self.log_scroll.scroll_to_bottom();
        }
    }

    /// Open a run's block in the log with a line naming the tab and what it
    /// runs — the log interleaves every tab's runs, so without it the
    /// statement lines below could not be told apart.
    pub(in crate::app) fn log_run_header(&mut self, ix: usize, scope: &str) {
        let line = format!("── {} · {scope}", self.tab_label(ix));
        self.push_log(self.tabs[ix].id, line);
    }

    /// Whether the Log view shows lines written for `tab_id`.
    fn log_shows(&self, tab_id: u64) -> bool {
        self.log_scope == LogScope::AllTabs
            || self
                .tabs
                .get(self.active_tab)
                .is_some_and(|tab| tab.id == tab_id)
    }

    /// The lines the Log view shows: every tab's, or the active tab's only.
    pub(in crate::app) fn shown_log(&self) -> Vec<SharedString> {
        self.conn_log
            .iter()
            .filter(|line| self.log_shows(line.tab))
            .map(|line| line.text.clone())
            .collect()
    }

    /// Clear what the Log view shows: the whole log, or under "This tab"
    /// only the active tab's lines, leaving the other tabs' alone.
    pub(in crate::app) fn clear_shown_log(&mut self) {
        if self.log_scope == LogScope::AllTabs {
            self.conn_log.clear();
        } else if let Some(id) = self.tabs.get(self.active_tab).map(|tab| tab.id) {
            self.conn_log.retain(|line| line.tab != id);
        }
    }
}

/// Which export the Connection ▸ Export menu items requested; maps onto
/// `db::export_csv` / `db::export_inserts`.
#[derive(Clone, Copy)]
enum ExportFormat {
    Csv,
    Inserts,
}

impl PgGuiApp {
    pub(in crate::app) fn export_csv(
        &mut self,
        _: &ExportCsv,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.export_results(ExportFormat::Csv, window, cx);
    }

    pub(in crate::app) fn export_inserts(
        &mut self,
        _: &ExportInserts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.export_results(ExportFormat::Inserts, window, cx);
    }

    /// Prompt for a destination file, then re-run the selection or the
    /// statement at the cursor in the background and stream its result
    /// there — CSV via server-side `COPY TO STDOUT`, or as generated
    /// INSERT statements.
    fn export_results(
        &mut self,
        format: ExportFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_running() {
            return;
        }
        let conn = self.config.connection_string.clone();
        let Some((sql, scope)) = self.sql_under_cursor(window, cx) else {
            self.set_status("Nothing to export", cx);
            return;
        };
        let tab_id = self.tabs[self.active_tab].id;

        let default_name = export::default_file_name(
            &sql,
            match format {
                ExportFormat::Csv => "csv",
                ExportFormat::Inserts => "sql",
            },
        );
        let rx = cx.prompt_for_new_path(&self.start_dir(), Some(&default_name));

        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else { return };
            this.update(cx, |this, cx| {
                this.start_progress_by_id(tab_id, format!("export of {scope}"), cx);
                this.set_status(format!("Exporting {scope}…"), cx);
            })
            .ok();

            let started = std::time::Instant::now();
            let result = cx
                .background_spawn({
                    let path = path.clone();
                    async move {
                        match format {
                            ExportFormat::Csv => db::export_csv(&conn, &sql, &path)
                                .map(|bytes| format!("{bytes} byte(s)")),
                            ExportFormat::Inserts => db::export_inserts(&conn, &sql, &path)
                                .map(|rows| format!("{rows} row(s)")),
                        }
                    }
                })
                .await;
            let elapsed = started.elapsed();

            this.update_in(cx, |this, window, cx| {
                this.set_tab_running(tab_id, false);
                match result {
                    Ok(detail) => {
                        this.remember_dir(&path);
                        this.save_config();
                        this.set_status(
                            format!("Exported {detail} to {} in {elapsed:.0?}", path.display()),
                            cx,
                        );
                    }
                    Err(err) => this.show_query_error(&err, window, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Show the `ix`th result set of the active tab's last run in the table.
    pub(in crate::app) fn select_result_set(&mut self, ix: usize, cx: &mut Context<Self>) {
        let active = self.active_tab;
        let Some(tab) = self.tabs.get_mut(active) else {
            return;
        };
        if ix >= tab.result.results.len() || tab.result.selected == ix {
            return;
        }
        tab.result.selected = ix;
        self.show_tab_result(active, cx);
        cx.notify();
    }

    /// Copy the results grid's selection to the clipboard (cmd-c, bound in
    /// the `DataTable` key context so it only fires while the grid has
    /// focus): a multi-row selection (shift/cmd-click, cmd-a) as one line
    /// per row with cells joined by tabs, across every page it spans;
    /// otherwise a cell as its own text, a row as its cells joined by tabs,
    /// a column as one value per line. A column copies the current page
    /// only, since that is what the grid holds row indices for.
    pub(in crate::app) fn copy_cell(
        &mut self,
        _: &CopyCell,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = {
            let table = self.results.read(cx);
            let delegate = table.delegate();
            let cols = delegate.columns_count(cx);
            let rows = delegate.rows_count(cx);
            if let Some(text) = delegate.selected_rows_text() {
                Some(text)
            } else if let Some((row_ix, col_ix)) = table.selected_cell() {
                Some(delegate.cell_text(row_ix, col_ix, cx))
            } else if let Some(row_ix) = table.selected_row() {
                Some(
                    (0..cols)
                        .map(|col_ix| delegate.cell_text(row_ix, col_ix, cx))
                        .collect::<Vec<_>>()
                        .join("\t"),
                )
            } else if let Some(col_ix) = table.selected_col() {
                Some(
                    (0..rows)
                        .map(|row_ix| delegate.cell_text(row_ix, col_ix, cx))
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            } else {
                None
            }
        };

        // Nothing selected: let the action fall through, so a cmd-c that
        // reached the grid by accident still does whatever is behind it.
        let Some(text) = text else {
            cx.propagate();
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    /// Select every row of the result set, all pages and every fetched row
    /// (cmd-a while the grid has focus), for cmd-c to copy.
    pub(in crate::app) fn select_all_rows(
        &mut self,
        _: &SelectAllRows,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.results.update(cx, |table, cx| {
            table.delegate_mut().select_all_rows();
            cx.notify();
        });
        cx.notify();
    }

    /// Escape in the grid: drop the multi-row selection and the table's own
    /// row/cell/column selection alike.
    pub(in crate::app) fn clear_row_selection(
        &mut self,
        _: &ClearRowSelection,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cleared = self.results.update(cx, |table, cx| {
            let had_rows = table.delegate_mut().clear_row_selection();
            let had_selection = table.selection() != TableSelection::None;
            if had_selection {
                table.clear_selection(cx);
            }
            cx.notify();
            had_rows || had_selection
        });
        if cleared {
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    pub(in crate::app) fn change_results_page(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.results.update(cx, |table, cx| {
            let moved = if forward {
                table.delegate_mut().next_page()
            } else {
                table.delegate_mut().prev_page()
            };
            if moved {
                table.scroll_to_row(0, cx);
                table.refresh(cx);
            }
        });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};

    use super::{LOG_CAP, push_capped, retag_log};
    use crate::app::LogLine;

    fn line(tab: u64, text: &str) -> LogLine {
        LogLine {
            tab,
            text: text.to_string().into(),
        }
    }

    #[test]
    fn log_drops_oldest_line_at_cap() {
        let mut log = VecDeque::new();
        for n in 0..=LOG_CAP {
            push_capped(&mut log, line(0, &n.to_string()));
        }
        assert_eq!(log.len(), LOG_CAP);
        assert_eq!(log.front().map(|l| l.text.as_ref()), Some("1"));
        assert_eq!(
            log.back().map(|l| l.text.to_string()),
            Some(LOG_CAP.to_string())
        );
    }

    #[test]
    fn retag_moves_restored_tabs_lines_only() {
        let mut log = VecDeque::from([line(1, "a"), line(2, "b"), line(3, "c")]);
        retag_log(&mut log, &HashMap::from([(1, 10), (3, 30)]));
        let tabs: Vec<u64> = log.iter().map(|l| l.tab).collect();
        assert_eq!(tabs, [10, 2, 30]);
    }
}
