//! Editor commands: the cmd-p palette, snippets and their tab stops, format, comment toggling,
//! problem navigation, and AI edit suggestions.

use std::rc::Rc;

use gpui::{
    App, AppContext as _, Context, Div, EntityInputHandler as _, Focusable as _,
    InteractiveElement as _, ParentElement as _, StatefulInteractiveElement as _, Styled as _,
    Window, div, px,
};
use gpui_base::input::DiagnosticSeverity;
use gpui_component::{
    ActiveTheme as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{EditorState, Escape as InputEscape, IndentInline, RopeExt as _},
    list::{List, ListEvent, ListState},
    v_flex,
};

use crate::app::{PgGuiApp, diagnostic_target, toggle_line_comments};
use crate::{
    AiComplete, FormatScript, NextDiagnostic, OpenCommands, OpenPalette, OpenSnippets,
    PrevDiagnostic, ToggleComment, ToggleFormatOnSave, ai, palette, snippets, statement,
};

/// What the model is asked to do to a statement.
enum Ask {
    /// Clear these language-server errors (one line each, as
    /// `ai::problem` writes them).
    Fix(Vec<String>),
    /// Make the change the user described.
    Change(String),
}

/// A statement AI Complete is about to rewrite: its text, what the model is
/// asked to do with it, and where it sat in the script it was taken from.
/// The range is empty at the cursor when the script holds no statement.
struct StatementEdit {
    statement: String,
    script: String,
    range: std::ops::Range<usize>,
    ask: Ask,
}

impl PgGuiApp {
    /// cmd-p: the palette in its files mode.
    pub(in crate::app) fn open_palette(
        &mut self,
        _: &OpenPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_palette("", window, cx);
    }

    /// Edit ▸ Snippets: the palette already in its `>` snippets mode.
    pub(in crate::app) fn open_snippet_palette(
        &mut self,
        _: &OpenSnippets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_palette(palette::SNIPPETS_PREFIX, window, cx);
    }

    /// cmd-shift-p: the palette already in its `:` commands mode.
    pub(in crate::app) fn open_command_palette(
        &mut self,
        _: &OpenCommands,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_palette(palette::COMMANDS_PREFIX, window, cx);
    }

    /// Open the palette with `query` typed in. A confirmed file opens in a
    /// tab, a snippet is inserted at the cursor, and a command is dispatched
    /// once the dialog is gone — from the editor, so it reaches the app's
    /// action listeners the way its keybinding would.
    fn show_palette(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }

        let root = self.config.working_dir.clone();
        let files = root
            .as_deref()
            .map(|root| palette::files(&self.file_nodes, Some(root)));
        let app = cx.weak_entity();
        let list = cx.new(|cx| {
            let delegate =
                palette::PaletteDelegate::new(files, snippets::load(), move |pick, window, cx| {
                    window.close_dialog(cx);
                    app.update(cx, |this, cx| match pick {
                        palette::Pick::File(path) => this.open_path(path, window, cx),
                        palette::Pick::Snippet(snippet) => this.insert_snippet(snippet, window, cx),
                        palette::Pick::Command(action) => {
                            this.editor()
                                .update(cx, |state, cx| state.focus(window, cx));
                            window.dispatch_action(action.boxed_clone(), cx);
                        }
                    })
                    .ok();
                });
            ListState::new(delegate, window, cx).searchable(true)
        });
        cx.subscribe_in(&list, window, |_, _, event, window, cx| {
            if matches!(event, ListEvent::Cancel) {
                window.close_dialog(cx);
            }
        })
        .detach();

        let list_in_dialog = list.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.w(px(560.)).child(
                div().h(px(400.)).child(
                    List::new(&list_in_dialog)
                        .search_placeholder("Search files…  (> snippets, : commands)"),
                ),
            )
        });
        list.update(cx, |state, cx| {
            if !query.is_empty() {
                state.set_query(query, window, cx);
            }
            state.focus(window, cx);
        });
    }

    /// Insert a snippet at the cursor as its own statement. A snippet with
    /// `$n` tab stops enters snippet mode and jumps to the first stop;
    /// otherwise, when it contains a `%%` filter placeholder, the caret is
    /// placed between the two `%` so typing narrows the filter.
    fn insert_snippet(
        &mut self,
        snippet: &snippets::Snippet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let has_stops = snippets::has_tab_stops(&snippet.sql);
        self.editor().update(cx, |state, cx| {
            let sql = snippet.sql.trim();
            let text = state.value();
            let mut cursor = state.cursor().min(text.len());
            while cursor > 0 && !text.is_char_boundary(cursor) {
                cursor -= 1;
            }

            let mut inserted = String::new();
            if !text[..cursor].is_empty() && !text[..cursor].ends_with('\n') {
                inserted.push('\n');
            }
            inserted.push_str(sql);
            if !text[cursor..].starts_with('\n') {
                inserted.push('\n');
            }

            let placeholder = inserted.find("%%").filter(|_| !has_stops);
            state.insert(inserted.clone(), window, cx);
            if let Some(pos) = placeholder {
                let target = state.cursor() - inserted.len() + pos + 1;
                let position = state.text().offset_to_position(target);
                state.set_cursor_position(position, window, cx);
            } else {
                state.focus(window, cx);
            }
        });
        if has_stops {
            self.tabs[self.active_tab].snippet_mode = true;
            self.next_snippet_stop(false, window, cx);
        }
        self.set_status(format!("Inserted “{}”", snippet.name), cx);
    }

    /// Jump to the buffer's next `$n` tab stop: the marker is replaced by
    /// its placeholder text, which is left selected so typing overwrites
    /// it. Returns false when no marker remains.
    pub(in crate::app) fn next_snippet_stop(
        &mut self,
        braced_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor().update(cx, |state, cx| {
            let Some(stop) = snippets::next_tab_stop(&state.value(), braced_only) else {
                return false;
            };
            state.set_selected_range(stop.range, cx);
            state.replace(stop.placeholder.clone(), window, cx);
            let end = state.cursor();
            state.set_selected_range(end - stop.placeholder.len()..end, cx);
            state.focus(window, cx);
            true
        })
    }

    /// Capture-phase tab handler: tab visits the buffer's next tab stop
    /// instead of indenting. In snippet mode (after a picker insertion)
    /// every marker form is serviced; otherwise only the braced forms —
    /// left by an accepted completion suggestion — so a hand-written
    /// Postgres parameter (`$1`) never captures the tab key.
    pub(in crate::app) fn on_editor_tab(
        &mut self,
        _: &IndentInline,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editor().focus_handle(cx).is_focused(window) {
            return;
        }
        let snippet_mode = self.tabs[self.active_tab].snippet_mode;
        if self.next_snippet_stop(!snippet_mode, window, cx) {
            cx.stop_propagation();
        } else if snippet_mode {
            self.tabs[self.active_tab].snippet_mode = false;
        }
    }

    /// Escape ends snippet mode and dismisses the hover and diagnostic
    /// popovers (and still bubbles on to the editor). gpui-component only
    /// closes those on a mouse move inside the editor, so one opened by
    /// cmd-j, or left behind when the pointer leaves the editor over the
    /// tab bar, would otherwise stay on screen (issue #38).
    pub(in crate::app) fn on_editor_escape(
        &mut self,
        _: &InputEscape,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tabs[self.active_tab].snippet_mode = false;
        self.editor().update(cx, |state, cx| {
            state.clear_hover_state(cx);
            state.clear_diagnostic_popover(cx);
        });
    }

    /// AI Complete (cmd-i / ctrl-space): a fix for the errors in the
    /// statement under the cursor when it has any, otherwise the dialog
    /// asking what to change. Either way the answer is only a suggestion
    /// until the user applies it.
    pub(in crate::app) fn ai_complete(
        &mut self,
        _: &AiComplete,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A run tab has no editor to act on.
        if self.active_is_run() {
            return;
        }
        if self.ai_running {
            return;
        }
        let Some(key) = ai::api_key(&self.config.ai_api_key) else {
            self.set_status(
                "AI needs an API key: set ai_api_key in config.json or ANTHROPIC_API_KEY in the environment",
                cx,
            );
            return;
        };

        let model = ai::model(&self.config.ai_model);
        let prompt_addition = self.config.ai_prompt.clone();

        if let Some(fix) = self.statement_problems(cx) {
            self.ai_suggest(key, model, prompt_addition, fix, window, cx);
            return;
        }

        self.prompt_ai_change(window, cx);
    }

    /// The selection (or without one, the statement under the cursor) with
    /// the language server's errors in it, when it has any: the case where
    /// AI Complete offers a fix instead of asking what to change.
    fn statement_problems(&self, cx: &Context<Self>) -> Option<StatementEdit> {
        let state = self.editor().read(cx);
        let script = state.value().to_string();
        let range = selection(state).or_else(|| statement::at(&script, state.cursor()))?;
        let statement = &script[range.clone()];
        let problems: Vec<String> = state
            .diagnostics()?
            .iter()
            .filter(|entry| entry.severity == DiagnosticSeverity::Error)
            .filter(|entry| entry.range.start >= range.start && entry.range.start <= range.end)
            .map(|entry| {
                let message = entry.message.lines().next().unwrap_or_default();
                ai::problem(statement, entry.range.start - range.start, message)
            })
            .collect();
        if problems.is_empty() {
            return None;
        }
        Some(StatementEdit {
            statement: statement.to_string(),
            script,
            range,
            ask: Ask::Fix(problems),
        })
    }

    /// Ask the user what to change, then have the model rewrite the
    /// selection, or without one the statement the cursor is in, to match —
    /// or, with the cursor outside every statement, write a new one there.
    fn prompt_ai_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Taken now: the selection is what the user is looking at when they
        // describe the change.
        let (script, range) = {
            let state = self.editor().read(cx);
            let script = state.value().to_string();
            let cursor = state.cursor().min(script.len());
            let range = selection(state).unwrap_or_else(|| {
                statement::ranges(&script)
                    .into_iter()
                    .find(|range| (range.start..=range.end).contains(&cursor))
                    .unwrap_or(cursor..cursor)
            });
            (script, range)
        };
        let scope = if range.is_empty() {
            "a new statement"
        } else if self.editor().read(cx).selected_range() == range {
            "the selection"
        } else {
            "the statement"
        };
        self.set_status(format!("Describe the change you want to {scope}"), cx);
        Self::prompt_name(
            "Ask AI",
            String::new(),
            window,
            cx,
            move |this, instruction, window, cx| {
                let Some(key) = ai::api_key(&this.config.ai_api_key) else {
                    return;
                };
                let model = ai::model(&this.config.ai_model);
                let prompt_addition = this.config.ai_prompt.clone();
                let edit = StatementEdit {
                    statement: script[range.clone()].to_string(),
                    script: script.clone(),
                    range: range.clone(),
                    ask: Ask::Change(instruction.to_string()),
                };
                this.ai_suggest(key, model, prompt_addition, edit, window, cx);
            },
        );
    }

    /// Ask the model to rewrite `edit.statement` as `edit.ask` says and
    /// offer the answer as a suggestion. An answer that arrives after the
    /// buffer changed is dropped rather than offered for text it was not
    /// written for.
    fn ai_suggest(
        &mut self,
        key: String,
        model: String,
        prompt_addition: String,
        edit: StatementEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ai_running = true;
        let status = match &edit.ask {
            Ask::Fix(problems) => {
                format!("AI fixing {} error(s) in the statement…", problems.len())
            }
            Ask::Change(_) => "AI changing the statement…".to_string(),
        };
        self.set_status(status, cx);

        cx.spawn_in(window, async move |this, cx| {
            // The request borrows the edit; it comes back with the answer
            // for the suggestion dialog.
            let (edit, result) = cx
                .background_spawn(async move {
                    let result = match &edit.ask {
                        Ask::Fix(problems) => {
                            ai::fix(&key, &model, &prompt_addition, &edit.statement, problems)
                        }
                        Ask::Change(instruction) => {
                            ai::revise(&key, &model, &prompt_addition, &edit.statement, instruction)
                        }
                    };
                    (edit, result)
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                this.ai_running = false;
                let revised = match result {
                    Ok(revised) => revised,
                    Err(err) => {
                        this.set_status(format!("AI error: {err}"), cx);
                        return;
                    }
                };
                if this.editor().read(cx).value() != edit.script {
                    this.set_status(
                        "AI suggestion dropped — the script changed while it was running",
                        cx,
                    );
                    return;
                }
                if revised == edit.statement {
                    this.set_status("AI suggested no change to the statement", cx);
                    return;
                }
                this.set_status("AI suggested a change — Apply or Dismiss", cx);
                Self::show_suggestion(edit, revised, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Offer `revised` in place of `edit.statement`: a dialog with what was
    /// asked (the errors, or the user's request) over a line diff of the
    /// change. Apply (or Enter) replaces the statement as one edit cmd-z
    /// takes back; Dismiss (or Escape) leaves the buffer alone. Apply
    /// re-checks the buffer, since it is the user's until they press it.
    fn show_suggestion(
        edit: StatementEdit,
        revised: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let diff = ai::line_diff(&edit.statement, &revised);
        let title = match &edit.ask {
            Ask::Fix(problems) => format!("AI fix — {} error(s)", problems.len()),
            Ask::Change(_) => "AI change".to_string(),
        };
        let app = cx.weak_entity();
        let apply =
            move |edit: &StatementEdit, revised: &str, window: &mut Window, cx: &mut App| {
                app.update(cx, |this, cx| {
                    this.apply_suggestion(edit, revised, window, cx);
                })
                .ok();
            };
        let (edit, revised) = (Rc::new(edit), Rc::<str>::from(revised));
        window.open_dialog(cx, move |dialog, _, cx| {
            let mut asked = v_flex().gap_0p5();
            match &edit.ask {
                Ask::Fix(problems) => {
                    for problem in problems {
                        asked = asked.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().danger)
                                .child(problem.clone()),
                        );
                    }
                }
                Ask::Change(instruction) => {
                    asked = asked.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(instruction.clone()),
                    );
                }
            }
            let lines = diff_view(&diff, cx);
            dialog
                .title(title.clone())
                // Enter applies, Escape dismisses (the dialog's own binding).
                .on_ok({
                    let (edit, revised, apply) = (edit.clone(), revised.clone(), apply.clone());
                    move |_, window, cx| {
                        apply(&edit, &revised, window, cx);
                        true
                    }
                })
                .w(px(640.))
                .child(
                    v_flex()
                        .gap_3()
                        .pb_2()
                        .child(asked)
                        .child(
                            div()
                                .id("ai-suggestion-diff")
                                .max_h(px(360.))
                                .overflow_y_scroll()
                                .overflow_x_scroll()
                                .child(lines),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_end()
                                .child(Button::new("dismiss").label("Dismiss").on_click(
                                    |_, window, cx| {
                                        window.close_dialog(cx);
                                    },
                                ))
                                .child(Button::new("apply").primary().label("Apply").on_click({
                                    let (edit, revised, apply) =
                                        (edit.clone(), revised.clone(), apply.clone());
                                    move |_, window, cx| {
                                        window.close_dialog(cx);
                                        apply(&edit, &revised, window, cx);
                                    }
                                })),
                        ),
                )
        });
    }

    /// Put an accepted suggestion in place of the statement it was made
    /// for, unless the buffer moved on while it was on screen.
    fn apply_suggestion(
        &mut self,
        edit: &StatementEdit,
        revised: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let applied = self.editor().update(cx, |state, cx| {
            if state.value() != edit.script {
                return false;
            }
            let utf16 = |end: usize| edit.script[..end].encode_utf16().count();
            let target = utf16(edit.range.start)..utf16(edit.range.end);
            state.replace_text_in_range(Some(target), revised, window, cx);
            let position = state
                .text()
                .offset_to_position(edit.range.start + revised.len());
            state.set_cursor_position(position, window, cx);
            state.focus(window, cx);
            true
        });
        let status = if applied {
            "AI change applied — cmd-z to undo"
        } else {
            "AI change not applied — the script changed since it was suggested"
        };
        self.set_status(status, cx);
    }

    /// Format the script through the language server without saving
    /// (cmd-shift-f).
    pub(in crate::app) fn format_script(
        &mut self,
        _: &FormatScript,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A run tab has no editor to act on.
        if self.active_is_run() {
            return;
        }
        if !self.tabs[self.active_tab].is_sql() {
            self.set_status("Format unavailable — not an SQL file", cx);
            return;
        }
        let Some(client) = self.lsp.clone() else {
            self.set_status("Format unavailable — SQL language server not connected", cx);
            return;
        };

        let text = self.editor().read(cx).value().to_string();
        cx.spawn_in(window, async move |this, cx| {
            let result = client.format(&text).await;
            this.update_in(cx, |this, window, cx| match result {
                // Skip stale results: the buffer changed while the
                // server was formatting.
                Ok(Some(formatted)) if this.editor().read(cx).value() == text => {
                    this.apply_formatted(&formatted, window, cx);
                    this.set_status("Formatted script", cx);
                }
                Ok(Some(_)) => {}
                Ok(None) => this.set_status("Script already formatted", cx),
                Err(err) => this.set_status(format!("Format failed: {err:#}"), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Turn format-on-save on or off (Edit ▸ Format on Save, or the
    /// `fmt:` segment in the status bar). Persisted, so it holds across
    /// restarts; the menu is rebuilt for its check-mark.
    pub(in crate::app) fn toggle_format_on_save(
        &mut self,
        _: &ToggleFormatOnSave,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.config.format_on_save = !self.config.format_on_save;
        self.refresh_menus(cx);
        self.schedule_save(cx);
        cx.notify();
    }

    /// Comment or uncomment the current line, or every line the selection
    /// touches, with `--` (cmd-/). Goes through the input handler so the
    /// edit is undoable and the usual change plumbing runs.
    pub(in crate::app) fn toggle_comment(
        &mut self,
        _: &ToggleComment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor().update(cx, |state, cx| {
            let selection = state
                .selected_text_range(false, window, cx)
                .map(|sel| sel.range);
            let cursor = state.cursor();

            let text = state.text();
            let selection = selection.map_or(cursor..cursor, |range| {
                text.offset_utf16_to_offset(range.start)..text.offset_utf16_to_offset(range.end)
            });

            // Expand to whole lines. A selection ending at the start of a
            // line does not pull that line in.
            let start_row = text.offset_to_point(selection.start).row;
            let mut end_row = text.offset_to_point(selection.end).row;
            if end_row > start_row && text.offset_to_point(selection.end).column == 0 {
                end_row -= 1;
            }
            let start = text.line_start_offset(start_row);
            let end = text.line_end_offset(end_row);
            let block = text.slice(start..end).to_string();
            let range_utf16 = text.offset_to_offset_utf16(start)..text.offset_to_offset_utf16(end);

            let toggled = toggle_line_comments(&block);
            if toggled == block {
                return;
            }

            // Map the cursor onto the toggled text so it stays put within
            // its line, shifted by that line's inserted/removed prefix.
            let mut new_cursor = start + toggled.len();
            let mut old_line_start = start;
            let mut new_line_start = start;
            for (old_line, new_line) in block.split('\n').zip(toggled.split('\n')) {
                if cursor <= old_line_start + old_line.len() {
                    let column = cursor - old_line_start;
                    let column = if new_line.len() >= old_line.len() {
                        column + (new_line.len() - old_line.len())
                    } else {
                        column.saturating_sub(old_line.len() - new_line.len())
                    };
                    new_cursor = new_line_start + column.min(new_line.len());
                    break;
                }
                old_line_start += old_line.len() + 1;
                new_line_start += new_line.len() + 1;
            }

            state.replace_text_in_range(Some(range_utf16), &toggled, window, cx);
            let position = state.text().offset_to_position(new_cursor);
            state.set_cursor_position(position, window, cx);
        });
    }

    /// Move the cursor to the next language-server problem (cmd-j).
    pub(in crate::app) fn next_diagnostic(
        &mut self,
        _: &NextDiagnostic,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.jump_to_diagnostic(true, window, cx);
    }

    /// Move the cursor to the previous language-server problem (cmd-k).
    pub(in crate::app) fn prev_diagnostic(
        &mut self,
        _: &PrevDiagnostic,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.jump_to_diagnostic(false, window, cx);
    }

    /// Put the cursor on the start of the problem `diagnostic_target`
    /// picks and open its popover there. The popover only follows the
    /// mouse otherwise, and the next mouse move closes it, so the message
    /// is echoed in the status bar as well.
    fn jump_to_diagnostic(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let found = self.editor().update(cx, |state, cx| {
            let entries: Vec<_> = state.diagnostics()?.iter().cloned().collect();
            let keys: Vec<_> = entries
                .iter()
                .map(|entry| {
                    (
                        entry.range.start,
                        entry.severity == DiagnosticSeverity::Error,
                    )
                })
                .collect();
            let (ix, rank, total) = diagnostic_target(&keys, state.cursor(), forward)?;
            let is_error = keys[ix].1;
            let entry = entries[ix].clone();
            let position = state.text().offset_to_position(entry.range.start);
            state.set_cursor_position(position, window, cx);
            let message = entry.message.lines().next().unwrap_or_default().to_string();
            state.present_diagnostic(entry, cx);
            Some((is_error, rank, total, message))
        });
        let status = match found {
            Some((is_error, rank, total, message)) => {
                let kind = if is_error { "Error" } else { "Problem" };
                format!("{kind} {rank}/{total}: {message}")
            }
            None => "No problems in this script".to_string(),
        };
        self.set_status(status, cx);
    }
}

/// A line diff as the suggestion dialog draws it: monospace, `-` lines red,
/// `+` lines green.
fn diff_view(diff: &[ai::DiffLine], cx: &App) -> Div {
    let mut lines = v_flex()
        .p_2()
        .rounded_md()
        .bg(cx.theme().muted)
        .font_family(cx.theme().mono_font_family.clone())
        .text_xs();
    for line in diff {
        let (marker, text, color) = match line {
            ai::DiffLine::Same(text) => (" ", text, cx.theme().foreground),
            ai::DiffLine::Removed(text) => ("-", text, cx.theme().danger),
            ai::DiffLine::Added(text) => ("+", text, cx.theme().success),
        };
        lines = lines.child(
            div()
                .text_color(color)
                .whitespace_nowrap()
                .child(format!("{marker} {text}")),
        );
    }
    lines
}

/// The editor's selection as a byte range, when it holds more than
/// whitespace: what an AI request is limited to when there is one.
fn selection(state: &EditorState) -> Option<std::ops::Range<usize>> {
    let range = state.selected_range();
    let text = state.value();
    (!text[range.clone()].trim().is_empty()).then_some(range)
}
