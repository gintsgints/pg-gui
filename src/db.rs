use std::fmt::Write as _;
use std::io::Write as _;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use postgres::error::{DbError, ErrorPosition};
use postgres::{Client, NoTls, SimpleQueryMessage, SimpleQueryRow};

use crate::{export, params, statement};

/// How long a connection attempt may take before it fails, so an
/// unreachable server errors out quickly instead of hanging on the
/// OS-level TCP timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

/// Where a connection's server notices (`RAISE NOTICE`/`WARNING`/`INFO`,
/// deprecation warnings, …) pile up until the run that caused them drains
/// them. Notices arrive out of band, on the connection's async-message
/// stream rather than as query results, so nothing on the `simple_query`
/// path can see them; the driver only hands them to a callback, which fires
/// on whichever thread is driving the connection — the one running the
/// statement.
pub type Notices = Arc<Mutex<Vec<String>>>;

/// One notice rendered for the log. Same shape as [`describe`] minus the
/// SQLSTATE, which says nothing useful for a plain `RAISE NOTICE`.
pub(crate) fn notice_line(notice: &DbError) -> String {
    let mut out = format!("{}: {}", notice.severity(), notice.message());
    if let Some(detail) = notice.detail() {
        out.push_str(" — Detail: ");
        out.push_str(detail);
    }
    if let Some(hint) = notice.hint() {
        out.push_str(" — Hint: ");
        out.push_str(hint);
    }
    out
}

/// Connect with [`CONNECT_TIMEOUT`] applied, collecting server notices into
/// `notices` when one is given (the one-shot catalog queries below have no
/// use for them).
fn connect_collecting(
    conn_str: &str,
    notices: Option<&Notices>,
) -> Result<Client, postgres::Error> {
    let mut config = conn_str.parse::<postgres::Config>()?;
    config.connect_timeout(CONNECT_TIMEOUT);
    if let Some(notices) = notices {
        let sink = Arc::clone(notices);
        config.notice_callback(move |notice| {
            // A poisoned lock only means a previous drain panicked; losing
            // notices is not worth taking the connection down over.
            if let Ok(mut sink) = sink.lock() {
                sink.push(notice_line(&notice));
            }
        });
    }
    config.connect(NoTls)
}

/// Connect with [`CONNECT_TIMEOUT`] applied, discarding server notices.
fn connect(conn_str: &str) -> Result<Client, postgres::Error> {
    connect_collecting(conn_str, None)
}

/// Render an error with its full cause. `postgres::Error`'s `Display` is
/// just "db error" — the message, detail, and hint live in the underlying
/// `DbError`, and connection failures bury the cause in the source chain.
pub(crate) fn describe(error: &postgres::Error) -> String {
    let Some(db) = error.as_db_error() else {
        let mut out = error.to_string();
        let mut source = std::error::Error::source(error);
        while let Some(err) = source {
            out.push_str(": ");
            out.push_str(&err.to_string());
            source = err.source();
        }
        return out;
    };

    let mut out = format!(
        "{}: {} (SQLSTATE {})",
        db.severity(),
        db.message(),
        db.code().code()
    );
    if let Some(detail) = db.detail() {
        out.push_str("\nDetail: ");
        out.push_str(detail);
    }
    if let Some(hint) = db.hint() {
        out.push_str("\nHint: ");
        out.push_str(hint);
    }
    if let Some(where_) = db.where_() {
        out.push_str("\nWhere: ");
        out.push_str(where_);
    }
    if let Some(&ErrorPosition::Original(position)) = db.position() {
        // Writing to a String cannot fail.
        let _ = write!(out, "\nAt character {position}");
    }
    out
}

/// Rows as returned by the simple query protocol: every value is text,
/// NULL is `None`.
pub type Rows = Vec<Vec<Option<String>>>;

/// One statement's result set within a run.
#[derive(Debug)]
pub struct ResultSet {
    /// 1-based position of the statement that produced it within the run;
    /// shown on the result selector.
    pub statement: usize,
    /// That statement collapsed onto one line, for the selector's tooltip.
    pub label: String,
    pub columns: Vec<String>,
    pub rows: Rows,
    /// The statement's full row count when `rows` stops short of it because
    /// the set hit the run's row cap; `None` when every row is here.
    pub truncated_from: Option<u64>,
}

/// What a run reports as it goes: one `Statement` the moment a statement is
/// about to execute, then one message per statement (two when it returned
/// rows) the moment it finishes, so the UI can show progress while the rest
/// of the block is still running.
#[derive(Debug)]
pub enum RunEvent {
    /// A statement is about to execute: its 1-based index in the run and the
    /// run's statement count. Sent before the statement runs, so a long one
    /// is attributable while it is still going.
    Statement { n: usize, total: usize },
    /// A statement finished: its log line.
    Log(String),
    /// A script batch moved on to a file: its label. Sent by the batch
    /// runner, which owns the notion of a file; a run of one buffer never
    /// sends it.
    File(String),
    /// The file the last [`RunEvent::File`] announced has finished: how long
    /// it took, how many statements ran, and why it failed if it did. Sent
    /// by the batch runner, like `File`.
    FileDone {
        elapsed: std::time::Duration,
        statements: usize,
        error: Option<String>,
    },
    /// A statement raised a server notice while running.
    Notice(String),
    /// A statement returned rows.
    Result(ResultSet),
}

/// The channel a run reports its [`RunEvent`]s on.
pub type Progress = futures::channel::mpsc::UnboundedSender<RunEvent>;

/// Result of executing a SQL script: the last result set plus per-statement messages.
#[derive(Debug)]
pub struct QueryOutcome {
    pub columns: Vec<String>,
    pub rows: Rows,
    pub messages: Vec<String>,
    /// See [`ResultSet::truncated_from`].
    pub truncated_from: Option<u64>,
}

fn parse_row(row: &SimpleQueryRow) -> Vec<Option<String>> {
    (0..row.len())
        .map(|i| row.get(i).map(std::string::ToString::to_string))
        .collect()
}

/// Build a [`QueryOutcome`] from simple-query messages, keeping the most
/// recent result set that produced columns.
///
/// `max_rows` caps how many rows of a set are kept (`None` keeps them all):
/// the rest are skipped rather than converted, the outcome records the
/// server's full count in `truncated_from`, and a note joins the messages.
/// The synchronous driver has already buffered every message by the time
/// this runs, so the cap bounds what a result set holds on to afterwards —
/// for as long as its tab shows it — not the statement's peak.
fn collect_outcome(results: Vec<SimpleQueryMessage>, max_rows: Option<usize>) -> QueryOutcome {
    let mut outcome = QueryOutcome {
        columns: Vec::new(),
        rows: Vec::new(),
        messages: Vec::new(),
        truncated_from: None,
    };
    let cap = max_rows.unwrap_or(usize::MAX);
    let mut current_cols: Vec<String> = Vec::new();
    let mut current_rows: Rows = Vec::new();
    let mut seen: u64 = 0;
    for msg in results {
        match msg {
            SimpleQueryMessage::RowDescription(cols) => {
                current_cols = cols.iter().map(|c| c.name().to_string()).collect();
                current_rows.clear();
                seen = 0;
            }
            SimpleQueryMessage::Row(row) => {
                if current_cols.is_empty() {
                    current_cols = row.columns().iter().map(|c| c.name().to_string()).collect();
                }
                seen += 1;
                if current_rows.len() < cap {
                    current_rows.push(parse_row(&row));
                }
            }
            SimpleQueryMessage::CommandComplete(n) => {
                outcome.messages.push(format!("ok ({n} rows)"));
                let truncated = current_rows.len() < usize::try_from(seen).unwrap_or(usize::MAX);
                if truncated {
                    outcome
                        .messages
                        .push(format!("note: result truncated at {cap} rows"));
                }
                // Keep the most recent result set that produced columns.
                if !current_cols.is_empty() {
                    outcome.columns = std::mem::take(&mut current_cols);
                    outcome.rows = std::mem::take(&mut current_rows);
                    outcome.truncated_from = truncated.then_some(seen);
                }
                seen = 0;
            }
            _ => {}
        }
    }
    outcome
}

/// A live database session: one persistent connection owned by a single
/// editor tab, so temp tables, `SET`, and an open transaction survive
/// across Runs within that tab and stay isolated from other tabs.
///
/// A single SELECT is paged through a server-side cursor declared on this
/// same connection; the transaction wrapping that cursor is either the
/// user's (autocommit off) or an implicit one opened just to hold the
/// cursor (autocommit on).
pub struct Session {
    client: Client,
    /// Notices raised by this connection since the last drain, filled by the
    /// driver's callback while a statement runs.
    notices: Notices,
    /// `_pg_gui_results` is declared and not yet closed.
    cursor_open: bool,
    /// The open user transaction (autocommit off), if any.
    txn: Option<UserTxn>,
    /// A cursor-only transaction (autocommit on) is open, committed when the
    /// cursor is closed.
    implicit_txn: bool,
    /// A statement that changes the schema has been committed since the last
    /// [`Self::take_schema_changed`] (autocommit on, so each statement
    /// commits as it finishes).
    committed_ddl: bool,
}

/// What a session remembers about its open user transaction.
#[derive(Default)]
struct UserTxn {
    /// It has run a statement that changes the schema ([`changes_schema`]);
    /// [`Session::commit`] reports it, since only then can another
    /// connection — the language server's — see the change.
    changed_schema: bool,
}

/// How many rows a Run moves at a time and keeps in all.
#[derive(Debug, Clone, Copy)]
pub struct RowLimits {
    /// Rows a cursor-paged SELECT fetches per batch (`fetch_size`).
    pub batch_size: usize,
    /// Most rows kept from a result set that is not paged (`max_result_rows`);
    /// `None` keeps them all. See [`collect_outcome`].
    pub max_rows: Option<usize>,
}

/// What a finished Run reports back: how many statements it ran and whether
/// the cursor was left open (more rows available via
/// [`Session::fetch_more`]). The rows and log lines themselves have already
/// gone out over the run's [`Progress`] channel.
#[derive(Debug)]
pub struct RunResult {
    pub statements: usize,
    pub more: bool,
    /// The run committed a statement that changes the schema, so caches of it
    /// (the language server's) are stale. `false` while that statement sits
    /// in an open user transaction: [`Session::commit`] reports it instead.
    pub schema_changed: bool,
}

/// How much of a statement a log line shows before it is elided.
const LOG_SQL_LEN: usize = 120;

/// A statement collapsed onto a single line for the log: runs of whitespace
/// (including comments' newlines) become single spaces and anything past
/// [`LOG_SQL_LEN`] characters is elided.
fn one_line(sql: &str) -> String {
    let mut out = String::new();
    for (i, word) in sql.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(word);
        if out.chars().count() > LOG_SQL_LEN {
            let cut = out
                .char_indices()
                .nth(LOG_SQL_LEN)
                .map_or(out.len(), |(at, _)| at);
            out.truncate(cut);
            out.push('…');
            break;
        }
    }
    out
}

/// One log line for the `n`th statement of a batch: the statement itself,
/// what it returned (or the first line of the error that ended it), and how
/// long it took.
fn log_line(n: usize, sql: &str, summary: &str, elapsed: Duration) -> String {
    format!("{n}. {} — {summary} in {elapsed:.0?}", one_line(sql))
}

/// Push one event to the run's listener. The UI drops the receiver when its
/// tab goes away mid-run; the statements still have to finish, so a closed
/// channel is not an error.
fn send(progress: &Progress, event: RunEvent) {
    let _ = progress.unbounded_send(event);
}

/// Whether a statement changes what the schema holds — `CREATE`, `ALTER`,
/// `DROP` or `COMMENT ON` (comments show in hover) — judged by its first
/// keyword after any leading comments. A `DO` block or a function that runs
/// DDL is not seen; the browser's refresh covers those.
fn changes_schema(statement: &str) -> bool {
    let mut rest = statement;
    loop {
        rest = rest.trim_start();
        if let Some(line) = rest.strip_prefix("--") {
            rest = line.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(block) = rest.strip_prefix("/*") {
            rest = block.split_once("*/").map_or("", |(_, after)| after);
        } else {
            break;
        }
    }
    let keyword: String = rest.chars().take_while(char::is_ascii_alphabetic).collect();
    ["create", "alter", "drop", "comment"]
        .iter()
        .any(|ddl| keyword.eq_ignore_ascii_case(ddl))
}

/// The statements of `sql`, dropping segments that hold nothing but stray
/// semicolons and whitespace.
pub(crate) fn statement_ranges(sql: &str) -> Vec<Range<usize>> {
    statement::ranges(sql)
        .into_iter()
        .filter(|range| {
            sql[range.clone()]
                .chars()
                .any(|c| c != ';' && !c.is_whitespace())
        })
        .collect()
}

impl Session {
    /// Open a session over `conn_str`. The connection stays open until the
    /// session is dropped.
    pub fn connect(conn_str: &str) -> Result<Self, postgres::Error> {
        let notices = Notices::default();
        Ok(Self {
            client: connect_collecting(conn_str, Some(&notices))?,
            notices,
            cursor_open: false,
            txn: None,
            implicit_txn: false,
            committed_ddl: false,
        })
    }

    /// Take the notices raised since the last call. The run path drains after
    /// every statement; [`Self::fetch_more`] and the transaction commands
    /// leave it to the caller, which logs them the same way.
    pub fn take_notices(&mut self) -> Vec<String> {
        self.notices
            .lock()
            .map_or_default(|mut notices| std::mem::take(&mut *notices))
    }

    /// A token usable from another thread to cancel the query currently
    /// running on this session.
    pub fn cancel_token(&self) -> postgres::CancelToken {
        self.client.cancel_token()
    }

    /// Whether a user transaction (autocommit off) is currently open.
    pub fn in_txn(&self) -> bool {
        self.txn.is_some()
    }

    /// Whether the underlying connection has been closed (e.g. the server
    /// dropped it); a closed session should be discarded and reopened.
    pub fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    /// Close any open cursor, committing its implicit transaction
    /// (autocommit on) or leaving the user transaction intact (autocommit
    /// off).
    fn end_cursor(&mut self) -> Result<(), String> {
        if !self.cursor_open {
            return Ok(());
        }
        let sql = if self.implicit_txn {
            "COMMIT"
        } else {
            "CLOSE _pg_gui_results"
        };
        self.client.batch_execute(sql).map_err(|e| describe(&e))?;
        self.cursor_open = false;
        self.implicit_txn = false;
        Ok(())
    }

    /// Execute `sql` one statement at a time. Every statement reports a log
    /// line — and, when it returned rows, a result set — over `progress` the
    /// moment it finishes, so the UI shows a block's output while the rest of
    /// it is still running, and a failure names the statement that caused it.
    /// Sending the block as one simple query would instead give back bare row
    /// counts, only the last result set, and nothing at all once one
    /// statement failed.
    ///
    /// A lone SELECT-style statement is paged through a server-side cursor
    /// (first `limits.batch_size` rows sent, `more` set when the cursor is
    /// left open); any other result set keeps at most `limits.max_rows`.
    ///
    /// With `autocommit` off, statements run inside a transaction started on
    /// the first Run and ended only by [`Self::commit`]/[`Self::rollback`].
    /// With it on, every statement commits on its own as it finishes — the
    /// way `psql` runs a file — so a block that fails partway keeps what the
    /// statements before the failure did, and statements Postgres refuses
    /// inside a transaction block (`REINDEX … CONCURRENTLY`, `VACUUM`,
    /// `CREATE DATABASE`, …) run within a block too. A caller that sees the
    /// run fail asks [`Self::take_schema_changed`] whether those earlier
    /// statements committed DDL.
    pub fn run(
        &mut self,
        sql: &str,
        limits: RowLimits,
        autocommit: bool,
        progress: &Progress,
    ) -> Result<RunResult, String> {
        self.run_bound(sql, &[], limits, autocommit, progress)
    }

    /// [`Self::run`] with parameter values: `bindings[i]` holds the values
    /// for the `i`th statement of [`statement_ranges`]`(sql)` (`None`, or a
    /// short slice, for a statement without parameters). Each bound
    /// statement is sent with its `$n` replaced by literals, while its log
    /// line, result label and DDL check keep the text as written; the values
    /// follow on a `params:` line, and an error position is mapped back.
    pub fn run_bound(
        &mut self,
        sql: &str,
        bindings: &[Option<params::Binding>],
        limits: RowLimits,
        autocommit: bool,
        progress: &Progress,
    ) -> Result<RunResult, String> {
        self.end_cursor()?;
        if !autocommit && self.txn.is_none() {
            self.client
                .batch_execute("BEGIN")
                .map_err(|e| describe(&e))?;
            self.txn = Some(UserTxn::default());
        }
        let ranges = statement_ranges(sql);
        // Only a lone statement pages through a cursor: within a block the
        // cursor would have to stay open across the statements that follow.
        let single = ranges.len() == 1;
        let mut more = false;
        for (n, range) in ranges.iter().enumerate() {
            let paged = single.then_some(limits.batch_size);
            send(
                progress,
                RunEvent::Statement {
                    n: n + 1,
                    total: ranges.len(),
                },
            );
            let binding = bindings.get(n).and_then(Option::as_ref);
            let statement = &sql[range.clone()];
            more =
                self.run_statement(n + 1, statement, binding, paged, limits.max_rows, progress)?;
            if changes_schema(statement) {
                match self.txn.as_mut() {
                    Some(txn) => txn.changed_schema = true,
                    None => self.committed_ddl = true,
                }
            }
        }
        Ok(RunResult {
            statements: ranges.len(),
            more,
            schema_changed: self.take_schema_changed(),
        })
    }

    /// Whether a statement that changes the schema has been committed since
    /// the last call, clearing the flag. A successful run reports it as
    /// [`RunResult::schema_changed`]; after a failed one the caller asks
    /// here, since autocommit has kept what the statements before the
    /// failure did.
    pub fn take_schema_changed(&mut self) -> bool {
        std::mem::take(&mut self.committed_ddl)
    }

    /// Run the `n`th statement of a run, pushing its log line and — when it
    /// returned rows — its result set to `progress`. `paged` carries the
    /// batch size for a lone statement, which may page its rows through a
    /// cursor; the returned flag says whether that cursor was left open.
    /// Rows that do not come through the cursor are capped at `max_rows`.
    fn run_statement(
        &mut self,
        n: usize,
        statement: &str,
        binding: Option<&params::Binding>,
        paged: Option<usize>,
        max_rows: Option<usize>,
        progress: &Progress,
    ) -> Result<bool, String> {
        let started = Instant::now();
        let substituted = binding.map(|b| b.apply(statement)).transpose()?;
        let sent = substituted.as_ref().map_or(statement, |s| s.sql.as_str());
        let run = match paged {
            Some(batch_size) => self.run_paged(sent, batch_size, max_rows),
            None => self
                .client
                .simple_query(sent)
                .map(|results| (collect_outcome(results, max_rows), false))
                .map_err(|e| describe(&e)),
        };
        // The values go on their own line under the statement's, in the
        // server log's notation, so they can be pasted back as a
        // `Parameters:` comment.
        let params_line = binding.map(|b| format!("   params: {}", b.notation()));
        let run = match (run, binding, &substituted) {
            (Err(error), Some(binding), Some(substituted)) => {
                Err(binding.remap_error(substituted, &error))
            }
            (run, ..) => run,
        };
        // Whatever the statement raised on its way through — including a
        // statement that then failed — belongs above its log line.
        for notice in self.take_notices() {
            send(progress, RunEvent::Notice(notice));
        }
        let (outcome, more) = match run {
            Ok(run) => run,
            Err(error) => {
                // The dialog gets the full cause; the log line keeps to one
                // line, like every other entry.
                let first_line = error.lines().next().unwrap_or("failed");
                let summary = format!("failed: {first_line}");
                send(
                    progress,
                    RunEvent::Log(log_line(n, statement, &summary, started.elapsed())),
                );
                if let Some(line) = params_line {
                    send(progress, RunEvent::Log(line));
                }
                return Err(error);
            }
        };
        let summary = if outcome.messages.is_empty() {
            "ok".to_string()
        } else {
            outcome.messages.join("; ")
        };
        send(
            progress,
            RunEvent::Log(log_line(n, statement, &summary, started.elapsed())),
        );
        if let Some(line) = params_line {
            send(progress, RunEvent::Log(line));
        }
        if !outcome.columns.is_empty() {
            send(
                progress,
                RunEvent::Result(ResultSet {
                    statement: n,
                    label: one_line(statement),
                    columns: outcome.columns,
                    rows: outcome.rows,
                    truncated_from: outcome.truncated_from,
                }),
            );
        }
        Ok(more)
    }

    /// Run a lone statement, paging a plain SELECT through a cursor. Falls
    /// back to a direct execute for anything the cursor rejects (DML, DDL, a
    /// data-modifying CTE), whose rows are capped at `max_rows`.
    fn run_paged(
        &mut self,
        statement: &str,
        batch_size: usize,
        max_rows: Option<usize>,
    ) -> Result<(QueryOutcome, bool), String> {
        if let Ok(select) = export::copyable(statement)
            && let Some(page) = self.try_cursor(select, batch_size)?
        {
            return Ok(page);
        }
        let results = self
            .client
            .simple_query(statement)
            .map_err(|e| describe(&e))?;
        Ok((collect_outcome(results, max_rows), false))
    }

    /// Try to page `select` through a cursor. Returns `None` (the caller
    /// falls back to a plain execute) when `DECLARE CURSOR` is rejected —
    /// e.g. a data-modifying CTE. A savepoint keeps a rejected DECLARE from
    /// aborting an open user transaction. The flag says whether the cursor
    /// was left open.
    fn try_cursor(
        &mut self,
        select: &str,
        batch_size: usize,
    ) -> Result<Option<(QueryOutcome, bool)>, String> {
        let implicit = self.txn.is_none() && !self.implicit_txn;
        if implicit {
            self.client
                .batch_execute("BEGIN")
                .map_err(|e| describe(&e))?;
            self.implicit_txn = true;
        }
        // Inside a user transaction a failed DECLARE would abort it; guard
        // with a savepoint so the fallback path can still run.
        let savepoint = self.txn.is_some();
        if savepoint {
            self.client
                .batch_execute("SAVEPOINT _pg_gui_sp")
                .map_err(|e| describe(&e))?;
        }
        let declared = self.client.batch_execute(&format!(
            "DECLARE _pg_gui_results NO SCROLL CURSOR FOR {select}"
        ));
        if declared.is_err() {
            if implicit {
                let _ = self.client.batch_execute("ROLLBACK");
                self.implicit_txn = false;
            } else if savepoint {
                self.client
                    .batch_execute("ROLLBACK TO SAVEPOINT _pg_gui_sp")
                    .map_err(|e| describe(&e))?;
            }
            return Ok(None);
        }
        if savepoint {
            self.client
                .batch_execute("RELEASE SAVEPOINT _pg_gui_sp")
                .map_err(|e| describe(&e))?;
        }
        self.cursor_open = true;
        let (columns, rows) = self.fetch_batch(batch_size)?;
        let more = rows.len() == batch_size;
        let n = rows.len();
        if !more {
            self.end_cursor()?;
        }
        Ok(Some((
            QueryOutcome {
                columns,
                rows,
                messages: vec![format!("ok ({n} rows)")],
                truncated_from: None,
            },
            more,
        )))
    }

    /// Explain `sql` on this session and return the JSON document
    /// `EXPLAIN (FORMAT JSON)` produces, for [`crate::plan::parse`].
    ///
    /// It runs on the tab's own connection like a Run does, so a plan reflects
    /// that session's temp tables, `SET`s and open transaction rather than a
    /// fresh backend's. With `analyze`, the statement is genuinely executed —
    /// `BUFFERS` comes along, since the numbers are free once it has run — and
    /// with autocommit off that execution lands in the tab's transaction,
    /// where Rollback can still undo it.
    pub fn explain(
        &mut self,
        sql: &str,
        analyze: bool,
        autocommit: bool,
    ) -> Result<String, String> {
        self.end_cursor()?;
        if !autocommit && self.txn.is_none() {
            self.client
                .batch_execute("BEGIN")
                .map_err(|e| describe(&e))?;
            self.txn = Some(UserTxn::default());
        }
        let options = if analyze {
            "ANALYZE, BUFFERS, FORMAT JSON"
        } else {
            "FORMAT JSON"
        };
        // A statement picked up under the cursor carries its terminator;
        // `EXPLAIN (…) select 1;` is fine, but a trailing comment after the
        // semicolon would not be, so the tail goes.
        let statement = sql.trim().trim_end_matches(';').trim_end();
        let results = self
            .client
            .simple_query(&format!("EXPLAIN ({options}) {statement}"))
            .map_err(|e| describe(&e))?;
        // One column, one row — but a long plan is returned as several rows on
        // some server versions, so they are joined back together.
        let json = collect_outcome(results, None)
            .rows
            .iter()
            .filter_map(|row| row.first().cloned().flatten())
            .collect::<Vec<_>>()
            .join("\n");
        if json.trim().is_empty() {
            return Err("EXPLAIN returned no plan".to_string());
        }
        Ok(json)
    }

    /// Pull the next `batch_size` rows from the open cursor, closing it when
    /// exhausted. Returns the rows and whether more may remain.
    pub fn fetch_more(&mut self, batch_size: usize) -> Result<(Rows, bool), String> {
        if !self.cursor_open {
            return Ok((Vec::new(), false));
        }
        let (_, rows) = self.fetch_batch(batch_size)?;
        let more = rows.len() == batch_size;
        if !more {
            self.end_cursor()?;
        }
        Ok((rows, more))
    }

    fn fetch_batch(&mut self, batch_size: usize) -> Result<(Vec<String>, Rows), String> {
        let results = self
            .client
            .simple_query(&format!("FETCH FORWARD {batch_size} FROM _pg_gui_results"))
            .map_err(|e| describe(&e))?;
        let mut columns = Vec::new();
        let mut rows = Vec::new();
        for msg in results {
            match msg {
                SimpleQueryMessage::RowDescription(cols) => {
                    columns = cols.iter().map(|c| c.name().to_string()).collect();
                }
                SimpleQueryMessage::Row(row) => {
                    if columns.is_empty() {
                        columns = row.columns().iter().map(|c| c.name().to_string()).collect();
                    }
                    rows.push(parse_row(&row));
                }
                _ => {}
            }
        }
        Ok((columns, rows))
    }

    /// Commit the open transaction (and any cursor within it). Returns
    /// whether the transaction changed the schema, as
    /// [`RunResult::schema_changed`] does for a run outside one.
    pub fn commit(&mut self) -> Result<bool, String> {
        Ok(self
            .finish_txn("COMMIT")?
            .is_some_and(|txn| txn.changed_schema))
    }

    /// Roll the open transaction back (and any cursor within it).
    pub fn rollback(&mut self) -> Result<(), String> {
        self.finish_txn("ROLLBACK").map(|_| ())
    }

    /// End every open transaction with `sql`, handing back the user
    /// transaction that was open, if any.
    fn finish_txn(&mut self, sql: &str) -> Result<Option<UserTxn>, String> {
        if self.txn.is_some() || self.implicit_txn || self.cursor_open {
            self.client.batch_execute(sql).map_err(|e| describe(&e))?;
        }
        let txn = self.txn.take();
        self.implicit_txn = false;
        self.cursor_open = false;
        Ok(txn)
    }
}

/// Cancel the query running on the session the token came from, over a
/// side connection. Safe to call when nothing is running (a no-op server
/// side).
pub fn cancel(token: &postgres::CancelToken) -> Result<(), String> {
    token.cancel_query(NoTls).map_err(|e| describe(&e))
}

/// The connection's effective schema search path (including what `ALTER
/// ROLE/DATABASE … SET search_path` configured server-side), resolved to
/// schemas that actually exist. `None` when the server is unreachable or
/// the path could not be read.
pub fn search_path(conn_str: &str) -> Option<Vec<String>> {
    let schemas: Vec<String> = Catalog::connect(conn_str)
        .ok()?
        .rows("SELECT unnest(current_schemas(false))")
        .ok()?
        .iter()
        .filter_map(|row| row.get(0).map(ToString::to_string))
        .collect();
    (!schemas.is_empty()).then_some(schemas)
}

/// Open (and immediately drop) a connection to check that the connection
/// string points at a reachable server that accepts the credentials. Used
/// by the New Connection dialog's Test Connection button.
pub fn test_connection(conn_str: &str) -> Result<(), String> {
    connect(conn_str).map(|_| ()).map_err(|e| describe(&e))
}

// --- Catalog introspection for the database object browser ---------------
//
// Each query is a [`Catalog`] method, so one connection serves a whole
// browse operation (the browser loads objects lazily, one level per node
// expansion — see [`crate::db_tree`]). A method runs its `pg_catalog`
// queries through the simple query protocol (every value comes back as
// text) and maps the rows to a small `Send` result type. Object
// names are always fetched from the catalog, but are still quoted defensively
// with [`quote_literal`] before being spliced into the SQL.

/// An index, as shown under a table's Indexes folder.
pub struct IndexInfo {
    pub name: String,
    pub unique: bool,
    pub primary: bool,
}

/// A constraint, as shown under a table's Constraints folder. `kind` is the
/// raw `pg_constraint.contype` code (`p`/`f`/`u`/`c`/`x`/…).
pub struct ConstraintInfo {
    pub name: String,
    pub kind: char,
}

/// A trigger, as shown under a table's Triggers folder.
pub struct TriggerInfo {
    pub name: String,
}

/// A column, as shown under a table's Columns folder.
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub not_null: bool,
    pub primary: bool,
    pub default: Option<String>,
}

/// Quote a string as a SQL literal, doubling embedded single quotes.
pub(crate) fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Quote a string as a SQL identifier, doubling embedded double quotes, so a
/// name with mixed case or special characters round-trips in generated DDL.
pub(crate) fn quote_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// Whether a simple-query text boolean (`"t"`/`"f"`) is true.
fn is_true(value: Option<&str>) -> bool {
    value == Some("t")
}

/// One connection held for a batch of catalog queries, so a browse that
/// needs several (a refresh reloading every expanded folder, a table's
/// reconstructed DDL) pays for one handshake instead of one per query.
/// Short-lived: open it on the background executor for one operation and
/// drop it there; nothing keeps it across operations.
pub struct Catalog {
    client: Client,
}

/// One object a bare name in the editor could refer to: its kind (as the
/// browser's `relkind`-style tag), schema, and the name the definition
/// queries expect — a `name(identity arguments)` signature for a routine,
/// the plain name for a relation.
pub struct ObjectRef {
    pub kind: String,
    pub schema: String,
    pub object: String,
}

impl Catalog {
    /// Connect with [`CONNECT_TIMEOUT`] applied, discarding server notices.
    pub fn connect(conn_str: &str) -> Result<Self, String> {
        let client = connect(conn_str).map_err(|e| describe(&e))?;
        Ok(Self { client })
    }

    /// Run a simple query and keep only the data rows.
    pub fn rows(&mut self, sql: &str) -> Result<Vec<SimpleQueryRow>, String> {
        let messages = self.client.simple_query(sql).map_err(|e| describe(&e))?;
        Ok(messages
            .into_iter()
            .filter_map(|msg| match msg {
                SimpleQueryMessage::Row(row) => Some(row),
                _ => None,
            })
            .collect())
    }

    /// Run a query and return the first column of the first row, `None` when
    /// the query yields no rows or that value is NULL.
    pub fn scalar(&mut self, sql: &str) -> Result<Option<String>, String> {
        Ok(self
            .rows(sql)?
            .first()
            .and_then(|row| row.get(0).map(ToString::to_string)))
    }

    /// Schema names, ordered. System schemas (`pg_*`, `information_schema`) are
    /// excluded unless `show_system`.
    pub fn list_schemas(&mut self, show_system: bool) -> Result<Vec<String>, String> {
        let filter = if show_system {
            String::new()
        } else {
            " WHERE nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema'".to_string()
        };
        let sql = format!("SELECT nspname FROM pg_catalog.pg_namespace{filter} ORDER BY nspname");
        Ok(self
            .rows(&sql)?
            .iter()
            .filter_map(|row| row.get(0).map(ToString::to_string))
            .collect())
    }

    /// Relation names in `schema` of a given `pg_class.relkind` (`r` tables,
    /// `v` views, `m` materialized views, `S` sequences), ordered.
    pub fn list_relations(&mut self, schema: &str, relkind: char) -> Result<Vec<String>, String> {
        let sql = format!(
            "SELECT c.relname \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {schema} AND c.relkind = {kind} \
             ORDER BY c.relname",
            schema = quote_literal(schema),
            kind = quote_literal(&relkind.to_string()),
        );
        Ok(self
            .rows(&sql)?
            .iter()
            .filter_map(|row| row.get(0).map(ToString::to_string))
            .collect())
    }

    /// Function/procedure signatures in `schema`, ordered. Each entry is
    /// `name(identity arguments)` so overloads stay distinct.
    pub fn list_functions(&mut self, schema: &str) -> Result<Vec<String>, String> {
        let sql = format!(
            "SELECT p.proname \
                 || '(' || pg_catalog.pg_get_function_identity_arguments(p.oid) || ')' \
             FROM pg_catalog.pg_proc p \
             JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = {schema} \
             ORDER BY p.proname, 1",
            schema = quote_literal(schema),
        );
        Ok(self
            .rows(&sql)?
            .iter()
            .filter_map(|row| row.get(0).map(ToString::to_string))
            .collect())
    }

    /// Resolve an identifier written in a script to the routine or relation it
    /// names, for Go to Definition. `schema` is the qualifier the identifier
    /// carried, if any; without one, `search_path` visibility decides between
    /// same-named objects (`pg_*_is_visible`), so a call resolves the way the
    /// server would resolve it.
    ///
    /// Routines win over relations of the same name, matching what a click on a
    /// call site means. An unquoted identifier is folded to lower case by the
    /// server, so both the text as written and its lowercased form are tried.
    pub fn find_object(
        &mut self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<Option<ObjectRef>, String> {
        let names = format!(
            "({}, {})",
            quote_literal(name),
            quote_literal(&name.to_lowercase())
        );
        let schema_filter = schema.map_or(String::new(), |schema| {
            format!(
                " AND n.nspname IN ({}, {})",
                quote_literal(schema),
                quote_literal(&schema.to_lowercase())
            )
        });
        let sql = format!(
            "SELECT kind, schema, object FROM ( \
               SELECT 'function' AS kind, n.nspname AS schema, \
                      p.proname || '(' \
                        || pg_catalog.pg_get_function_identity_arguments(p.oid) || ')' AS object, \
                      pg_catalog.pg_function_is_visible(p.oid) AS visible, 0 AS rank \
               FROM pg_catalog.pg_proc p \
               JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
               WHERE p.proname IN {names} \
                 AND n.nspname NOT IN ('pg_catalog', 'information_schema'){schema_filter} \
               UNION ALL \
               SELECT CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'matview' ELSE 'table' END, \
                      n.nspname, c.relname, \
                      pg_catalog.pg_table_is_visible(c.oid), 1 \
               FROM pg_catalog.pg_class c \
               JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
               WHERE c.relname IN {names} \
                 AND c.relkind IN ('r', 'p', 'v', 'm') \
                 AND n.nspname NOT IN ('pg_catalog', 'information_schema'){schema_filter} \
             ) candidates \
             ORDER BY visible DESC, rank, schema, object \
             LIMIT 1"
        );
        Ok(self.rows(&sql)?.first().and_then(|row| {
            Some(ObjectRef {
                kind: row.get(0)?.to_string(),
                schema: row.get(1)?.to_string(),
                object: row.get(2)?.to_string(),
            })
        }))
    }

    /// User-defined type names in `schema` (composite, enum, domain, base),
    /// ordered. Array and implicit relation row types are excluded, matching
    /// psql's `\dT`.
    pub fn list_types(&mut self, schema: &str) -> Result<Vec<String>, String> {
        let sql = format!(
            "SELECT t.typname \
             FROM pg_catalog.pg_type t \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
             WHERE n.nspname = {schema} \
               AND (t.typrelid = 0 \
                    OR (SELECT c.relkind FROM pg_catalog.pg_class c WHERE c.oid = t.typrelid) = 'c') \
               AND NOT EXISTS ( \
                    SELECT 1 FROM pg_catalog.pg_type el \
                    WHERE el.oid = t.typelem AND el.typarray = t.oid) \
             ORDER BY t.typname",
            schema = quote_literal(schema),
        );
        Ok(self
            .rows(&sql)?
            .iter()
            .filter_map(|row| row.get(0).map(ToString::to_string))
            .collect())
    }

    /// Columns of `schema.relation`, in attribute order. Dropped and system
    /// columns are excluded. `primary` marks membership of the primary key, so a
    /// composite key marks each of its columns.
    pub fn list_columns(
        &mut self,
        schema: &str,
        relation: &str,
    ) -> Result<Vec<ColumnInfo>, String> {
        let sql = format!(
            "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull, \
                    EXISTS (SELECT 1 FROM pg_catalog.pg_index i \
                            WHERE i.indrelid = c.oid AND i.indisprimary \
                              AND a.attnum = ANY (i.indkey)), \
                    pg_catalog.pg_get_expr(d.adbin, d.adrelid) \
             FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             WHERE n.nspname = {schema} AND c.relname = {relation} \
               AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum",
            schema = quote_literal(schema),
            relation = quote_literal(relation),
        );
        Ok(self
            .rows(&sql)?
            .iter()
            .map(|row| ColumnInfo {
                name: row.get(0).unwrap_or_default().to_string(),
                data_type: row.get(1).unwrap_or_default().to_string(),
                not_null: is_true(row.get(2)),
                primary: is_true(row.get(3)),
                default: row.get(4).map(ToString::to_string),
            })
            .collect())
    }

    /// Indexes on `schema.relation`, ordered by name.
    pub fn list_indexes(&mut self, schema: &str, relation: &str) -> Result<Vec<IndexInfo>, String> {
        let sql = format!(
            "SELECT ic.relname, ix.indisunique, ix.indisprimary \
             FROM pg_catalog.pg_index ix \
             JOIN pg_catalog.pg_class ic ON ic.oid = ix.indexrelid \
             JOIN pg_catalog.pg_class tc ON tc.oid = ix.indrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = tc.relnamespace \
             WHERE n.nspname = {schema} AND tc.relname = {relation} \
             ORDER BY ic.relname",
            schema = quote_literal(schema),
            relation = quote_literal(relation),
        );
        Ok(self
            .rows(&sql)?
            .iter()
            .map(|row| IndexInfo {
                name: row.get(0).unwrap_or_default().to_string(),
                unique: is_true(row.get(1)),
                primary: is_true(row.get(2)),
            })
            .collect())
    }

    /// Constraints on `schema.relation`, ordered by name.
    pub fn list_constraints(
        &mut self,
        schema: &str,
        relation: &str,
    ) -> Result<Vec<ConstraintInfo>, String> {
        let sql = format!(
            "SELECT con.conname, con.contype \
             FROM pg_catalog.pg_constraint con \
             JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {schema} AND c.relname = {relation} \
             ORDER BY con.conname",
            schema = quote_literal(schema),
            relation = quote_literal(relation),
        );
        Ok(self
            .rows(&sql)?
            .iter()
            .map(|row| ConstraintInfo {
                name: row.get(0).unwrap_or_default().to_string(),
                kind: row.get(1).and_then(|s| s.chars().next()).unwrap_or('?'),
            })
            .collect())
    }

    /// Triggers on `schema.relation`, ordered by name. Internal triggers (the
    /// ones backing foreign-key constraints) are excluded, matching psql's `\d`.
    pub fn list_triggers(
        &mut self,
        schema: &str,
        relation: &str,
    ) -> Result<Vec<TriggerInfo>, String> {
        let sql = format!(
            "SELECT t.tgname \
             FROM pg_catalog.pg_trigger t \
             JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {schema} AND c.relname = {relation} AND NOT t.tgisinternal \
             ORDER BY t.tgname",
            schema = quote_literal(schema),
            relation = quote_literal(relation),
        );
        Ok(self
            .rows(&sql)?
            .iter()
            .map(|row| TriggerInfo {
                name: row.get(0).unwrap_or_default().to_string(),
            })
            .collect())
    }

    /// `CREATE TRIGGER` text from `pg_get_triggerdef`.
    pub fn trigger_definition(
        &mut self,
        schema: &str,
        relation: &str,
        name: &str,
    ) -> Result<String, String> {
        let sql = format!(
            "SELECT pg_catalog.pg_get_triggerdef(t.oid, true) \
             FROM pg_catalog.pg_trigger t \
             JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {schema} AND c.relname = {relation} AND t.tgname = {name}",
            schema = quote_literal(schema),
            relation = quote_literal(relation),
            name = quote_literal(name),
        );
        let def = self
            .scalar(&sql)?
            .ok_or_else(|| format!("trigger {name} on {schema}.{relation} not found"))?;
        Ok(format!("{def};"))
    }

    /// Runnable `CREATE` statement reconstructing a view or materialized view.
    /// The body comes from `pg_get_viewdef`; the header is generated so the whole
    /// thing re-creates the object.
    pub fn view_definition(
        &mut self,
        schema: &str,
        name: &str,
        materialized: bool,
    ) -> Result<String, String> {
        let sql = format!(
            "SELECT pg_catalog.pg_get_viewdef(c.oid, true) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {schema} AND c.relname = {name}",
            schema = quote_literal(schema),
            name = quote_literal(name),
        );
        let body = self
            .scalar(&sql)?
            .ok_or_else(|| format!("view {schema}.{name} not found"))?;
        let keyword = if materialized {
            "CREATE MATERIALIZED VIEW"
        } else {
            "CREATE OR REPLACE VIEW"
        };
        Ok(format!(
            "{keyword} {}.{} AS\n{body}",
            quote_ident(schema),
            quote_ident(name),
        ))
    }

    /// Full `CREATE OR REPLACE FUNCTION`/`PROCEDURE` text from
    /// `pg_get_functiondef`. `signature` is the `name(identity arguments)` form
    /// carried by the browser leaf, so overloads resolve to the right routine.
    pub fn function_definition(&mut self, schema: &str, signature: &str) -> Result<String, String> {
        // Match the `name(identity arguments)` string the browser leaf was built
        // from (see `list_functions`) rather than casting to `regprocedure`: the
        // identity-argument text does not always parse back as a `regprocedure`
        // (argument modes, `VARIADIC`, quoting), which raises a hard error.
        let sql = format!(
            "SELECT pg_catalog.pg_get_functiondef(p.oid) \
             FROM pg_catalog.pg_proc p \
             JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = {schema} \
               AND p.proname || '(' || pg_catalog.pg_get_function_identity_arguments(p.oid) || ')' \
                   = {signature}",
            schema = quote_literal(schema),
            signature = quote_literal(signature),
        );
        self.scalar(&sql)?
            .ok_or_else(|| format!("function {schema}.{signature} not found"))
    }

    /// Best-effort `CREATE SEQUENCE` reconstructed from `information_schema`.
    pub fn sequence_definition(&mut self, schema: &str, name: &str) -> Result<String, String> {
        let sql = format!(
            "SELECT data_type, start_value, increment, minimum_value, maximum_value, cycle_option \
             FROM information_schema.sequences \
             WHERE sequence_schema = {schema} AND sequence_name = {name}",
            schema = quote_literal(schema),
            name = quote_literal(name),
        );
        let row = self
            .rows(&sql)?
            .into_iter()
            .next()
            .ok_or_else(|| format!("sequence {schema}.{name} not found"))?;
        let col = |i: usize| row.get(i).unwrap_or_default().to_string();
        let cycle = if row.get(5) == Some("YES") {
            "CYCLE"
        } else {
            "NO CYCLE"
        };
        Ok(format!(
            "CREATE SEQUENCE {}.{}\n    AS {}\n    START WITH {}\n    INCREMENT BY {}\n    MINVALUE {}\n    MAXVALUE {}\n    {cycle};",
            quote_ident(schema),
            quote_ident(name),
            col(0),
            col(1),
            col(2),
            col(3),
            col(4),
        ))
    }

    /// Best-effort DDL for a user-defined type. Composite, enum and domain types
    /// are reconstructed fully; other kinds (base, range, …) return a comment
    /// noting the kind is not supported.
    pub fn type_definition(&mut self, schema: &str, name: &str) -> Result<String, String> {
        let sql = format!(
            "SELECT t.typtype, t.oid, t.typrelid, \
                    pg_catalog.format_type(t.typbasetype, t.typtypmod), \
                    t.typnotnull, t.typdefault \
             FROM pg_catalog.pg_type t \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
             WHERE n.nspname = {schema} AND t.typname = {name}",
            schema = quote_literal(schema),
            name = quote_literal(name),
        );
        let row = self
            .rows(&sql)?
            .into_iter()
            .next()
            .ok_or_else(|| format!("type {schema}.{name} not found"))?;
        let typtype = row.get(0).and_then(|s| s.chars().next()).unwrap_or('?');
        let oid = row.get(1).unwrap_or_default().to_string();
        let typrelid = row.get(2).unwrap_or_default().to_string();
        let qualified = format!("{}.{}", quote_ident(schema), quote_ident(name));

        match typtype {
            // Composite type: reconstruct from its columns.
            'c' => {
                let cols_sql = format!(
                    "SELECT string_agg(quote_ident(a.attname) || ' ' \
                                || pg_catalog.format_type(a.atttypid, a.atttypmod), ', ' \
                                ORDER BY a.attnum) \
                     FROM pg_catalog.pg_attribute a \
                     WHERE a.attrelid = {typrelid} AND a.attnum > 0 AND NOT a.attisdropped"
                );
                let cols = self.scalar(&cols_sql)?.unwrap_or_default();
                Ok(format!("CREATE TYPE {qualified} AS ({cols});"))
            }
            // Enum: reconstruct from its labels.
            'e' => {
                let labels_sql = format!(
                    "SELECT string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder) \
                     FROM pg_catalog.pg_enum e WHERE e.enumtypid = {oid}"
                );
                let labels = self.scalar(&labels_sql)?.unwrap_or_default();
                Ok(format!("CREATE TYPE {qualified} AS ENUM ({labels});"))
            }
            // Domain: base type plus NOT NULL / DEFAULT / CHECK modifiers.
            'd' => {
                let base = row.get(3).unwrap_or_default().to_string();
                let mut out = format!("CREATE DOMAIN {qualified} AS {base}");
                if is_true(row.get(4)) {
                    out.push_str(" NOT NULL");
                }
                if let Some(default) = row.get(5) {
                    let _ = write!(out, " DEFAULT {default}");
                }
                let checks_sql = format!(
                    "SELECT string_agg(pg_catalog.pg_get_constraintdef(con.oid), ' ') \
                     FROM pg_catalog.pg_constraint con WHERE con.contypid = {oid}"
                );
                if let Some(checks) = self.scalar(&checks_sql)? {
                    let _ = write!(out, " {checks}");
                }
                out.push(';');
                Ok(out)
            }
            other => Ok(format!(
                "-- Definition of type {schema}.{name} (typtype '{other}') is not supported."
            )),
        }
    }

    /// `CREATE INDEX` text from `pg_get_indexdef`.
    pub fn index_definition(&mut self, schema: &str, name: &str) -> Result<String, String> {
        let sql = format!(
            "SELECT pg_catalog.pg_get_indexdef(c.oid) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {schema} AND c.relname = {name} AND c.relkind IN ('i', 'I')",
            schema = quote_literal(schema),
            name = quote_literal(name),
        );
        let def = self
            .scalar(&sql)?
            .ok_or_else(|| format!("index {schema}.{name} not found"))?;
        Ok(format!("{def};"))
    }

    /// `ALTER TABLE … ADD CONSTRAINT` text from `pg_get_constraintdef`.
    pub fn constraint_definition(
        &mut self,
        schema: &str,
        relation: &str,
        name: &str,
    ) -> Result<String, String> {
        let sql = format!(
            "SELECT pg_catalog.pg_get_constraintdef(con.oid) \
             FROM pg_catalog.pg_constraint con \
             JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {schema} AND c.relname = {relation} AND con.conname = {name}",
            schema = quote_literal(schema),
            relation = quote_literal(relation),
            name = quote_literal(name),
        );
        let def = self
            .scalar(&sql)?
            .ok_or_else(|| format!("constraint {name} on {schema}.{relation} not found"))?;
        Ok(format!(
            "ALTER TABLE {}.{} ADD CONSTRAINT {} {def};",
            quote_ident(schema),
            quote_ident(relation),
            quote_ident(name),
        ))
    }

    /// Best-effort `CREATE TABLE` DDL: columns (type, NOT NULL, DEFAULT), then
    /// table constraints (`pg_get_constraintdef`), then any indexes that do not
    /// back a constraint (`pg_get_indexdef`). Postgres has no single "get table
    /// definition" function, so this is reconstructed from the catalog.
    pub fn table_definition(&mut self, schema: &str, name: &str) -> Result<String, String> {
        let oid = self
            .scalar(&format!(
                "SELECT c.oid FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = {schema} AND c.relname = {name} AND c.relkind IN ('r', 'p')",
                schema = quote_literal(schema),
                name = quote_literal(name),
            ))?
            .ok_or_else(|| format!("table {schema}.{name} not found"))?;

        // Columns, in attribute order.
        let column_rows = self.rows(&format!(
                "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), \
                        a.attnotnull, pg_catalog.pg_get_expr(d.adbin, d.adrelid) \
                 FROM pg_catalog.pg_attribute a \
                 LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum"
            ),
        )?;
        let mut items: Vec<String> = column_rows
            .iter()
            .map(|row| {
                let mut line = format!(
                    "{} {}",
                    quote_ident(row.get(0).unwrap_or_default()),
                    row.get(1).unwrap_or_default(),
                );
                if is_true(row.get(2)) {
                    line.push_str(" NOT NULL");
                }
                if let Some(default) = row.get(3) {
                    let _ = write!(line, " DEFAULT {default}");
                }
                line
            })
            .collect();

        // Table constraints (primary key first, then the rest by name).
        let constraint_rows = self.rows(&format!(
            "SELECT con.conname, pg_catalog.pg_get_constraintdef(con.oid) \
                 FROM pg_catalog.pg_constraint con \
                 WHERE con.conrelid = {oid} \
                 ORDER BY con.contype = 'p' DESC, con.conname"
        ))?;
        for row in &constraint_rows {
            items.push(format!(
                "CONSTRAINT {} {}",
                quote_ident(row.get(0).unwrap_or_default()),
                row.get(1).unwrap_or_default(),
            ));
        }

        let mut out = format!(
            "CREATE TABLE {}.{} (\n    {}\n);",
            quote_ident(schema),
            quote_ident(name),
            items.join(",\n    "),
        );

        // Indexes that are not the implementation of a constraint.
        let index_rows = self.rows(&format!(
            "SELECT pg_catalog.pg_get_indexdef(ix.indexrelid) \
                 FROM pg_catalog.pg_index ix \
                 WHERE ix.indrelid = {oid} \
                   AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint con \
                                   WHERE con.conindid = ix.indexrelid) \
                 ORDER BY 1"
        ))?;
        for row in &index_rows {
            if let Some(def) = row.get(0) {
                let _ = write!(out, "\n{def};");
            }
        }
        Ok(out)
    }
}

/// Execute a SQL script (one or more statements) using the simple query protocol,
/// which returns every value as text and supports multi-statement scripts.
pub fn run_script(conn_str: &str, sql: &str) -> Result<QueryOutcome, String> {
    let mut client =
        connect(conn_str).map_err(|e| format!("connection failed: {}", describe(&e)))?;

    let results = client.simple_query(sql).map_err(|e| describe(&e))?;
    Ok(collect_outcome(results, None))
}

/// Re-run `sql` server-side wrapped in `COPY (…) TO STDOUT WITH (FORMAT
/// csv, HEADER)` and stream the output to `path` — the server does all the
/// CSV quoting and the rows never accumulate in memory. Returns the number
/// of bytes written.
pub fn export_csv(conn_str: &str, sql: &str, path: &Path) -> Result<u64, String> {
    let sql = export::copyable(sql)?;
    let mut client =
        connect(conn_str).map_err(|e| format!("connection failed: {}", describe(&e)))?;
    let mut reader = client
        .copy_out(&format!("COPY ({sql}) TO STDOUT WITH (FORMAT csv, HEADER)"))
        .map_err(|e| describe(&e))?;
    let file = std::fs::File::create(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    let bytes =
        std::io::copy(&mut reader, &mut writer).map_err(|e| format!("write failed: {e}"))?;
    writer.flush().map_err(|e| format!("write failed: {e}"))?;
    Ok(bytes)
}

/// Run `sql` and write its result set to `path` as one `INSERT` statement
/// per row (see `export::insert_statements`). Returns the number of rows
/// written.
pub fn export_inserts(conn_str: &str, sql: &str, path: &Path) -> Result<usize, String> {
    // Validate like the CSV path so both formats behave identically on
    // multi-statement or non-SELECT input.
    let sql = export::copyable(sql)?;
    let outcome = run_script(conn_str, sql)?;
    if outcome.columns.is_empty() {
        return Err("the statement returned no result set".to_string());
    }
    let script =
        export::insert_statements(&export::table_name(sql), &outcome.columns, &outcome.rows);
    std::fs::write(path, script).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(outcome.rows.len())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        LOG_SQL_LEN, ResultSet, RowLimits, RunEvent, Session, changes_schema, connect, describe,
        export_csv, export_inserts, is_true, log_line, one_line, quote_ident, quote_literal,
        search_path, statement_ranges, test_connection,
    };

    const CONN: &str = "postgres://pgui:pgui@localhost:5433/pgui_test";

    /// What a run reported: the log lines and result sets it streamed, plus
    /// whether the cursor was left open. `Err` carries the streamed log lines
    /// alongside the error, as the UI sees them.
    #[derive(Debug)]
    struct Run {
        log: Vec<String>,
        notices: Vec<String>,
        sets: Vec<ResultSet>,
        /// One entry per statement the run announced, in the order announced:
        /// its 1-based index and the run's statement count.
        statements: Vec<(usize, usize)>,
        /// The file labels a batch run announced, in order. Empty for a run
        /// of a single buffer, which knows nothing about files.
        files: Vec<String>,
        /// The `Statement` and `Log` events interleaved as they arrived, as
        /// `"stmt 1/3"` and `"log 1"`, so a test can assert that a statement
        /// is announced before it is logged rather than only that both
        /// happened.
        sequence: Vec<String>,
        more: bool,
        schema_changed: bool,
    }

    impl Run {
        /// The rows of the run's last result set (what the results table
        /// shows once the run finishes).
        fn rows(&self) -> &super::Rows {
            &self.sets.last().expect("a result set").rows
        }
    }

    /// Run `sql`, draining the progress channel the way the UI does.
    fn run(
        session: &mut Session,
        sql: &str,
        batch_size: usize,
    ) -> Result<Run, (String, Vec<String>)> {
        let limits = RowLimits {
            batch_size,
            max_rows: None,
        };
        run_limited(session, sql, limits)
    }

    /// [`run`] with a row cap as well as a batch size.
    fn run_limited(
        session: &mut Session,
        sql: &str,
        limits: RowLimits,
    ) -> Result<Run, (String, Vec<String>)> {
        run_bound(session, sql, &[], limits)
    }

    fn run_bound(
        session: &mut Session,
        sql: &str,
        bindings: &[Option<crate::params::Binding>],
        limits: RowLimits,
    ) -> Result<Run, (String, Vec<String>)> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let result = session.run_bound(sql, bindings, limits, true, &tx);
        drop(tx);
        let mut log = Vec::new();
        let mut notices = Vec::new();
        let mut sets = Vec::new();
        let mut statements = Vec::new();
        let mut files = Vec::new();
        let mut sequence = Vec::new();
        for event in futures::executor::block_on_stream(rx) {
            match event {
                RunEvent::Statement { n, total } => {
                    sequence.push(format!("stmt {n}/{total}"));
                    statements.push((n, total));
                }
                RunEvent::File(label) => files.push(label),
                RunEvent::FileDone { .. } => {}
                RunEvent::Log(line) => {
                    sequence.push(format!("log {}", log.len() + 1));
                    log.push(line);
                }
                RunEvent::Notice(line) => notices.push(line),
                RunEvent::Result(set) => sets.push(set),
            }
        }
        match result {
            Ok(run) => Ok(Run {
                log,
                notices,
                sets,
                statements,
                files,
                sequence,
                more: run.more,
                schema_changed: run.schema_changed,
            }),
            Err(error) => Err((error, log)),
        }
    }

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("pg_gui_export_{}_{name}", std::process::id()))
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn export_csv_streams_header_and_quoting() {
        let path = temp_path("test.csv");
        let bytes = export_csv(
            CONN,
            "SELECT 1 AS id, E'a,b\\nc' AS v, NULL::text AS n;",
            &path,
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(u64::try_from(content.len()).unwrap(), bytes);
        assert!(content.starts_with("id,v,n\n"), "{content}");
        // The embedded comma and newline force server-side quoting; the
        // trailing NULL is an empty field.
        assert!(content.contains("1,\"a,b\nc\",\n"), "{content}");
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn export_inserts_renders_rows() {
        let path = temp_path("test.sql");
        let rows = export_inserts(
            CONN,
            "SELECT 'O''Brien' AS name, NULL::text AS note FROM generate_series(1, 2)",
            &path,
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(rows, 2);
        // `generate_series(1, 2)` is not a usable table name, so the
        // placeholder is used.
        assert_eq!(
            content.lines().next().unwrap(),
            "INSERT INTO my_table (\"name\", \"note\") VALUES ('O''Brien', NULL);"
        );
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn each_statement_is_announced_before_it_is_logged() {
        let mut session = Session::connect(CONN).unwrap();
        let ran = run(&mut session, "SELECT 1; SELECT 2; SELECT 3;", 50).unwrap();
        assert_eq!(ran.statements, vec![(1, 3), (2, 3), (3, 3)]);
        // Each announcement lands before that statement's log line, which is
        // the point of the event: a long statement is attributable while it
        // is still running.
        assert_eq!(
            ran.sequence,
            vec![
                "stmt 1/3", "log 1", "stmt 2/3", "log 2", "stmt 3/3", "log 3"
            ]
        );
        // A run of one buffer says nothing about files.
        assert!(ran.files.is_empty(), "{:?}", ran.files);
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn a_result_set_past_the_cap_is_truncated_and_logged() {
        let mut session = Session::connect(CONN).unwrap();
        let limits = RowLimits {
            batch_size: 50,
            max_rows: Some(3),
        };
        // Inside a block nothing pages through the cursor, so the cap applies.
        let ran = run_limited(
            &mut session,
            "SELECT 1; SELECT generate_series(1, 10);",
            limits,
        )
        .unwrap();
        let set = ran.sets.last().expect("a result set");
        assert_eq!(set.rows.len(), 3);
        assert_eq!(set.truncated_from, Some(10));
        assert!(
            ran.log[1].contains("ok (10 rows); note: result truncated at 3 rows"),
            "{:?}",
            ran.log
        );
        // A set under the cap is whole and says nothing.
        assert_eq!(ran.sets[0].truncated_from, None);
        assert!(!ran.log[0].contains("truncated"), "{:?}", ran.log);
    }

    /// Parameter values are substituted per statement: the log keeps the
    /// `$n` text and adds a `params:` line, and an error inside a value names
    /// the parameter instead of a position in text the user never wrote.
    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn bound_parameters_are_substituted_logged_and_blamed() {
        use crate::params::{self, Binding, Value};

        let mut session = Session::connect(CONN).unwrap();
        let limits = RowLimits {
            batch_size: 50,
            max_rows: None,
        };
        let sql =
            "-- @param $1 day date\nSELECT $1 + 1 AS next, $2::text AS t;\nSELECT $1 AS other;";
        let statements: Vec<String> = statement_ranges(sql)
            .into_iter()
            .map(|r| sql[r].to_string())
            .collect();
        let first = params::fields(&statements[0], |_| None);
        let mut one = Binding::default();
        one.set(&first[0], Value::Text("2025-06-30".into()));
        one.set(&first[1], Value::Text("it's".into()));
        let second = params::fields(&statements[1], |_| None);
        let mut two = Binding::default();
        two.set(&second[0], Value::Sql("40 + 2".into()));

        let ran = run_bound(&mut session, sql, &[Some(one), Some(two)], limits).unwrap();
        assert_eq!(ran.sets[0].rows[0][0].as_deref(), Some("2025-07-01"));
        assert_eq!(ran.sets[0].rows[0][1].as_deref(), Some("it's"));
        assert_eq!(ran.sets[1].rows[0][0].as_deref(), Some("42"));
        assert!(ran.log[0].contains("$1 + 1"), "{:?}", ran.log);
        assert_eq!(ran.log[1], "   params: $1 = '2025-06-30', $2 = 'it''s'");
        assert_eq!(ran.log[3], "   params: $1 = (40 + 2)");

        let mut bad = Binding::default();
        bad.set(&first[0], Value::Text("2025-13-01".into()));
        bad.set(&first[1], Value::Null);
        let (error, log) =
            run_bound(&mut session, &statements[0], &[Some(bad)], limits).unwrap_err();
        assert!(error.contains("In parameter $1 (day)"), "{error}");
        assert_eq!(log[1], "   params: $1 = '2025-13-01', $2 = NULL");
    }

    /// DDL outside a transaction is reported by the run; inside one, only by
    /// the commit that publishes it, and never by a rollback.
    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn schema_changes_are_reported_once_committed() {
        let mut session = Session::connect(CONN).unwrap();
        let ran = run(&mut session, "CREATE TEMP TABLE _sc_a (id int);", 50).unwrap();
        assert!(ran.schema_changed);
        let ran = run(&mut session, "SELECT 1;", 50).unwrap();
        assert!(!ran.schema_changed);

        let limits = RowLimits {
            batch_size: 50,
            max_rows: None,
        };
        let (tx, _rx) = futures::channel::mpsc::unbounded();
        let held = session
            .run("CREATE TEMP TABLE _sc_b (id int);", limits, false, &tx)
            .unwrap();
        assert!(!held.schema_changed, "not visible to others before commit");
        assert!(session.commit().unwrap());

        session
            .run("CREATE TEMP TABLE _sc_c (id int);", limits, false, &tx)
            .unwrap();
        session.rollback().unwrap();
        session.run("SELECT 1;", limits, false, &tx).unwrap();
        assert!(!session.commit().unwrap(), "a rollback forgets the DDL");
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn a_paged_select_is_not_capped() {
        let mut session = Session::connect(CONN).unwrap();
        let limits = RowLimits {
            batch_size: 50,
            max_rows: Some(3),
        };
        let ran = run_limited(&mut session, "SELECT generate_series(1, 10);", limits).unwrap();
        // The cursor already bounds what a lone SELECT pulls; Fetch More is how
        // the user asks for the rest, so the cap stays out of its way.
        assert_eq!(ran.rows().len(), 10);
        assert_eq!(ran.sets[0].truncated_from, None);
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn a_lone_statement_reports_a_total_of_one() {
        let mut session = Session::connect(CONN).unwrap();
        let ran = run(&mut session, "SELECT 1;", 50).unwrap();
        assert_eq!(ran.statements, vec![(1, 1)]);
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn raise_notice_is_reported() {
        let mut session = Session::connect(CONN).unwrap();
        let raised = run(
            &mut session,
            "DO $$ BEGIN RAISE NOTICE 'hello %', 42; RAISE WARNING 'careful'; END $$;",
            50,
        )
        .unwrap();
        assert_eq!(
            raised.notices,
            vec![
                "NOTICE: hello 42".to_string(),
                "WARNING: careful".to_string()
            ]
        );
        // Drained by the statement that raised them, so the next run is clean.
        let quiet = run(&mut session, "SELECT 1", 50).unwrap();
        assert!(quiet.notices.is_empty(), "{:?}", quiet.notices);
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn cursor_fetches_in_batches() {
        let mut session = Session::connect(CONN).unwrap();
        let page = run(&mut session, "SELECT g FROM generate_series(1, 12) g", 5).unwrap();
        assert_eq!(page.sets[0].columns, vec!["g"]);
        assert_eq!(page.rows().len(), 5);
        assert_eq!(page.rows()[0][0].as_deref(), Some("1"));
        assert!(page.more);

        let (rows, more) = session.fetch_more(5).unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0][0].as_deref(), Some("6"));
        assert!(more);

        // The last, short batch exhausts the cursor.
        let (rows, more) = session.fetch_more(5).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][0].as_deref(), Some("12"));
        assert!(!more);
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn cursor_exact_multiple_ends_with_empty_fetch() {
        let mut session = Session::connect(CONN).unwrap();
        let page = run(&mut session, "SELECT g FROM generate_series(1, 4) g", 4).unwrap();
        assert_eq!(page.rows().len(), 4);
        assert!(page.more);
        // A full first batch keeps the cursor open; the next fetch is empty.
        let (rows, more) = session.fetch_more(4).unwrap();
        assert_eq!(rows, Vec::<Vec<Option<String>>>::new());
        assert!(!more);
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn cursor_falls_back_when_declare_rejects() {
        let mut session = Session::connect(CONN).unwrap();
        // SELECT INTO passes copyable's first-word check but DECLARE refuses
        // it; run falls back to a plain execute (no cursor left open).
        let page = run(&mut session, "SELECT 1 INTO TEMP _pg_gui_t", 10).unwrap();
        assert!(!page.more);
        // The temp table was created by the fallback execute on this session.
        let check = run(&mut session, "SELECT count(*) FROM _pg_gui_t", 10).unwrap();
        assert_eq!(check.rows()[0][0].as_deref(), Some("1"));
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn search_path_reflects_role_setting() {
        // The docker role is configured with `SET search_path TO app, public`.
        let schemas = search_path(CONN).unwrap();
        assert_eq!(schemas, vec!["app", "public"]);
    }

    #[test]
    fn search_path_is_none_when_unreachable() {
        assert!(search_path("postgres://nobody:nope@127.0.0.1:1/none").is_none());
    }

    /// Nothing listens on port 1, so a connection there is refused at once.
    const UNREACHABLE: &str = "postgres://nobody:nope@127.0.0.1:1/none";

    #[test]
    fn a_connection_error_is_described_down_to_its_cause() {
        let Err(error) = connect(UNREACHABLE) else {
            panic!("nothing should be listening on port 1");
        };
        let shown = error.to_string();
        let described = describe(&error);
        // `Display` alone stops at "error connecting to server"; the cause
        // (the refused socket) is appended after it.
        assert!(described.starts_with(&shown), "{described}");
        assert!(described.len() > shown.len(), "{described}");
        assert!(described[shown.len()..].starts_with(": "), "{described}");
    }

    #[test]
    fn test_connection_reports_unreachable_and_unparseable_servers() {
        assert!(test_connection(UNREACHABLE).is_err());
        assert!(test_connection("not a connection string").is_err());
    }

    #[test]
    fn schema_changes_are_recognised_by_their_first_keyword() {
        for ddl in [
            "CREATE TABLE t (id int)",
            "  create index on t (id)",
            "-- note\nALTER TABLE t ADD c int",
            "/* why */ drop view v",
            "Comment on table t is 'x'",
        ] {
            assert!(changes_schema(ddl), "{ddl}");
        }
        for other in [
            "SELECT 1",
            "insert into t values (1)",
            "-- create table t\nselect 1",
            "/* drop */ update t set id = 2",
            "createx",
            "",
        ] {
            assert!(!changes_schema(other), "{other}");
        }
    }

    #[test]
    fn quoting_doubles_the_quote_character() {
        assert_eq!(quote_literal("O'Brien"), "'O''Brien'");
        assert_eq!(quote_literal(""), "''");
        assert_eq!(quote_ident("Mixed Case"), "\"Mixed Case\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn only_t_is_true() {
        assert!(is_true(Some("t")));
        assert!(!is_true(Some("f")));
        assert!(!is_true(Some("true")));
        assert!(!is_true(None));
    }

    #[test]
    fn log_line_numbers_the_statement_and_times_it() {
        assert_eq!(
            log_line(2, "SELECT\n  1", "ok (1 rows)", Duration::from_millis(12)),
            "2. SELECT 1 — ok (1 rows) in 12ms"
        );
    }

    #[test]
    fn one_line_collapses_whitespace_and_elides() {
        assert_eq!(
            one_line("SELECT 1,\n       2 -- note\n"),
            "SELECT 1, 2 -- note"
        );
        let long = one_line(&format!("SELECT '{}'", "x".repeat(400)));
        assert!(long.ends_with('…'), "{long}");
        assert_eq!(long.chars().count(), LOG_SQL_LEN + 1);
    }

    #[test]
    fn statement_ranges_drops_stray_semicolons() {
        let sql = "SELECT 1;;\n\n; SELECT 2;";
        let ranges = statement_ranges(sql);
        let statements: Vec<&str> = ranges.iter().map(|r| &sql[r.clone()]).collect();
        assert_eq!(statements, vec!["SELECT 1;", "SELECT 2;"]);
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn batch_logs_every_statement() {
        let mut session = Session::connect(CONN).unwrap();
        let batch = run(
            &mut session,
            "CREATE TEMP TABLE _pg_gui_batch (x int);
             INSERT INTO _pg_gui_batch VALUES (1), (2);
             SELECT x FROM _pg_gui_batch ORDER BY x;
             SELECT 'a' AS c;",
            10,
        )
        .unwrap();
        let log = &batch.log;
        assert_eq!(log.len(), 4, "{log:?}");
        assert!(
            log[0].starts_with("1. CREATE TEMP TABLE _pg_gui_batch (x int);"),
            "{log:?}"
        );
        assert!(log[1].contains("ok (2 rows)"), "{log:?}");
        assert!(
            log[2].starts_with("3. SELECT x FROM _pg_gui_batch"),
            "{log:?}"
        );
        // Each statement that returned rows keeps its own result set.
        assert_eq!(batch.sets.len(), 2, "{:?}", batch.sets);
        assert_eq!(batch.sets[0].statement, 3);
        assert_eq!(batch.sets[0].columns, vec!["x"]);
        assert_eq!(batch.sets[0].rows.len(), 2);
        assert_eq!(batch.sets[1].statement, 4);
        assert_eq!(batch.sets[1].rows[0][0].as_deref(), Some("a"));
        assert!(!batch.more);
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn batch_failure_keeps_the_log_and_what_ran_before_it() {
        let mut session = Session::connect(CONN).unwrap();
        let (error, log) = run(
            &mut session,
            "CREATE TEMP TABLE _pg_gui_kept (x int);
             SELECT no_such_function();",
            10,
        )
        .unwrap_err();
        // Both statements were reported before the run gave up.
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log[1].contains("failed:"), "{log:?}");
        assert!(error.contains("no_such_function"), "{error}");
        // Autocommit committed the first statement before the second
        // failed, so the table it created is still there, and the run's DDL
        // is reported even though the run failed.
        assert!(session.take_schema_changed());
        let check = run(
            &mut session,
            "SELECT to_regclass('pg_temp._pg_gui_kept') IS NOT NULL",
            10,
        )
        .unwrap();
        assert_eq!(check.rows()[0][0].as_deref(), Some("t"));
    }

    #[test]
    #[ignore = "requires the docker compose database on localhost:5433"]
    fn export_csv_rejects_non_select() {
        let err = export_csv(CONN, "UPDATE t SET x = 1", &temp_path("reject.csv")).unwrap_err();
        assert!(err.contains("SELECT"), "{err}");
    }
}
