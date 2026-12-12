//! Commands on the shown output: the connection's message log, switching
//! result sets, paging, selecting and copying cells/rows, and exporting to
//! CSV or INSERTs.

use std::collections::VecDeque;

use gpui::{AppContext as _, ClipboardItem, Context, SharedString, Window};
use gpui_component::table::{TableDelegate as _, TableSelection};

use crate::app::{LogLine, PgGuiApp};
use crate::{ClearRowSelection, CopyCell, ExportCsv, ExportInserts, SelectAllRows, db, export};

/// Most lines a connection's log keeps; the oldest go as new ones arrive.
/// The log collects every run of every open tab, so without a cap a long
/// session would grow it — and the Log view, which joins it per frame —
/// without bound.
pub(in crate::app) const LOG_CAP: usize = 10_000;

/// Append `line` to `log`, dropping the oldest line once it holds
/// [`LOG_CAP`].
fn push_capped(log: &mut VecDeque<LogLine>, line: LogLine) {
    if log.len() >= LOG_CAP {
        log.pop_front();
    }
    log.push_back(line);
}

/// `text` as a log line written now: prefixed with the local wall-clock
/// time (issue #45). Every way into a log goes through this — `push_log`,
/// and a run tab's events, which `script_run::apply_event` files directly.
pub(in crate::app) fn log_line(text: &str) -> SharedString {
    stamped(chrono::Local::now(), text)
}

/// Prefix `text` with the wall-clock time `at`, as the log shows it: a
/// line's time is when it reached the log, which for a statement's line is
/// when the statement finished.
fn stamped(at: chrono::DateTime<chrono::Local>, text: &str) -> SharedString {
    format!("{} {text}", at.format("%H:%M:%S")).into()
}

/// Byte length of the `HH:MM:SS` prefix [`stamped`] writes.
const STAMP_LEN: usize = "00:00:00".len();

/// The byte ranges of each line's time prefix in `lines` joined with `\n`,
/// as the Log view joins them, so it can draw the times apart from the text.
/// A line without one is skipped; a line's own embedded newlines only move
/// the offset of the next.
pub(in crate::app) fn stamp_ranges(lines: &[SharedString]) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::with_capacity(lines.len());
    let mut start = 0;
    for line in lines {
        let is_stamp = line.as_bytes().get(..STAMP_LEN).is_some_and(|prefix| {
            prefix.iter().enumerate().all(|(ix, byte)| {
                if ix % 3 == 2 {
                    *byte == b':'
                } else {
                    byte.is_ascii_digit()
                }
            })
        });
        if is_stamp {
            ranges.push(start..start + STAMP_LEN);
        }
        start += line.len() + 1;
    }
    ranges
}

impl PgGuiApp {
    /// Append a line to the connection's log on behalf of tab `tab_id`.
    /// A line for a tab parked with another connection goes to that
    /// connection's log, to be read when it is selected again. A line for a
    /// tab that is no longer open is dropped: the Log view only ever shows
    /// the active tab's lines, so nothing could show it, and a cancelled run
    /// can still report after its tab closed. Follows the bottom when the
    /// view is there and the line is the active tab's, so a long script's log
    /// stays live without yanking a user who scrolled up back down.
    pub(in crate::app) fn push_log(&mut self, tab_id: u64, text: impl Into<SharedString>) {
        let text = log_line(&text.into());
        // A run tab files its lines by script rather than in the log.
        let follow_run = self.log_shows(tab_id) && self.log_at_bottom();
        if let Some(run) = self.tab_by_id_mut(tab_id).and_then(|tab| tab.run.as_mut()) {
            run.push_log(text);
            if follow_run {
                self.log_scroll.scroll_to_bottom();
            }
            return;
        }
        if self.tab_index_by_id(tab_id).is_none() {
            if let Some(workspace) = self
                .workspaces
                .values_mut()
                .find(|workspace| workspace.tabs.iter().any(|tab| tab.id == tab_id))
            {
                push_capped(&mut workspace.log, LogLine { tab: tab_id, text });
            }
            return;
        }
        let follow = self.log_shows(tab_id) && self.log_at_bottom();
        push_capped(&mut self.conn_log, LogLine { tab: tab_id, text });
        if follow {
            self.log_scroll.scroll_to_bottom();
        }
    }

    /// Open a run's block in the log with a line naming the tab and what it
    /// runs — a tab's log holds every run it made, so without it one run's
    /// statement lines could not be told from the next one's.
    pub(in crate::app) fn log_run_header(&mut self, ix: usize, scope: &str) {
        let line = format!("── {} · {scope}", self.tab_label(ix));
        self.push_log(self.tabs[ix].id, line);
    }

    /// Whether the Log view shows lines written for `tab_id`: only the
    /// active tab's are.
    fn log_shows(&self, tab_id: u64) -> bool {
        self.tabs
            .get(self.active_tab)
            .is_some_and(|tab| tab.id == tab_id)
    }

    /// The lines the Log view shows: the active tab's.
    pub(in crate::app) fn shown_log(&self) -> Vec<SharedString> {
        if let Some(run) = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| tab.run.as_ref())
        {
            return run.shown_log();
        }
        self.conn_log
            .iter()
            .filter(|line| self.log_shows(line.tab))
            .map(|line| line.text.clone())
            .collect()
    }

    /// Clear what the Log view shows: the active tab's lines, leaving the
    /// other tabs' alone.
    pub(in crate::app) fn clear_shown_log(&mut self) {
        let active = self.active_tab;
        if let Some(run) = self.tabs.get_mut(active).and_then(|tab| tab.run.as_mut()) {
            run.clear_shown_log();
            return;
        }
        if let Some(id) = self.tabs.get(self.active_tab).map(|tab| tab.id) {
            self.drop_tab_log(id);
        }
    }

    /// Drop every line written for tab `tab_id`; a closed tab's lines go
    /// this way, since no view could show them again.
    pub(in crate::app) fn drop_tab_log(&mut self, tab_id: u64) {
        self.conn_log.retain(|line| line.tab != tab_id);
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
        // A run tab has no editor to act on.
        if self.active_is_run() {
            return;
        }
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
    /// per row with cells joined by tabs, across every page it spans, headed
    /// by the column names when it is every row;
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
            let cols = delegate.value_columns();
            let rows = delegate.rows_count(cx);
            if let Some(text) = delegate.selected_rows_text() {
                Some(text)
            } else if let Some((row_ix, col_ix)) = table.selected_cell() {
                Some(delegate.cell_text(row_ix, col_ix, cx))
            } else if let Some(row_ix) = table.selected_row() {
                Some(
                    cols.map(|col_ix| delegate.cell_text(row_ix, col_ix, cx))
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
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use chrono::TimeZone as _;

    use super::{LOG_CAP, push_capped, stamp_ranges, stamped};
    use crate::app::LogLine;

    fn line(tab: u64, text: &str) -> LogLine {
        LogLine {
            tab,
            text: text.to_string().into(),
        }
    }

    #[test]
    fn log_line_starts_with_its_time() {
        let at = chrono::Local
            .with_ymd_and_hms(2026, 12, 12, 9, 5, 7)
            .single()
            .expect("an unambiguous local time");
        assert_eq!(
            stamped(at, "── untitled · statement").as_ref(),
            "09:05:07 ── untitled · statement"
        );
    }

    #[test]
    fn stamp_ranges_follow_the_joined_text() {
        let lines: Vec<gpui::SharedString> = [
            "09:05:07 ── untitled · statement",
            "no stamp here",
            "09:05:08 ERROR: x\n  DETAIL: y",
            "09:05:09 ok",
        ]
        .map(Into::into)
        .to_vec();
        let joined = lines.join("\n");
        let ranges = stamp_ranges(&lines);
        assert_eq!(
            ranges
                .iter()
                .map(|r| &joined[r.clone()])
                .collect::<Vec<_>>(),
            ["09:05:07", "09:05:08", "09:05:09"]
        );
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
}
