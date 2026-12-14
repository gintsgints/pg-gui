//! View commands: panel toggles, theme, zoom, help, and opening the config
//! file and the project page.

use gpui::{
    Context, FocusHandle, Focusable as _, ParentElement as _, Styled as _, Window, div, px,
};
use gpui_component::{ActiveTheme as _, Theme, WindowExt as _, h_flex, v_flex};

use crate::app::{BottomView, DbSchemaLoad, PgGuiApp, apply_theme_selection};
use crate::{
    MaximizeEditor, MaximizeResults, OpenConfig, OpenGitHub, RefreshDbTree, SetTheme, ShowHelp,
    ToggleDbPanel, ToggleFilesPanel, ToggleMaximize, ToggleResultsPanel, ZoomIn, ZoomOut,
    ZoomReset, config,
};
use config::Maximized;

/// The project's GitHub page, opened from the About application menu.
const REPO_URL: &str = "https://github.com/gintsgints/pg-gui";

const ZOOM_STEP: f32 = 0.1;

const ZOOM_MIN: f32 = 0.5;

const ZOOM_MAX: f32 = 2.0;

/// Every command with its keybinding(s), shown in the help dialog
/// (cmd-h on macOS, F1 elsewhere). Must mirror the bindings in main.rs.
#[cfg(target_os = "macos")]
const COMMANDS: &[(&str, &str)] = &[
    (
        "cmd-enter / ctrl-enter",
        "Run the selection or the statement at the cursor",
    ),
    (
        "cmd-option-enter",
        "Run, always asking for the $n parameter values",
    ),
    (
        "cmd-shift-enter / ctrl-shift-enter",
        "Run the scripts selected in the files panel",
    ),
    (
        "cmd-e / cmd-shift-e",
        "Explain the statement / explain it with ANALYZE (runs it)",
    ),
    (
        "cmd-i / ctrl-space",
        "AI: fix or change the SQL at the cursor",
    ),
    ("cmd-shift-f", "Format the script"),
    ("cmd-/", "Comment or uncomment the line / selection"),
    (
        "cmd-j / cmd-k",
        "Next / previous problem (errors first, then warnings)",
    ),
    ("cmd-f", "Find in the script"),
    ("cmd-r", "Find and replace in the script"),
    ("cmd-p", "Go to a file; type > for snippets, : for commands"),
    ("cmd-shift-p", "Run a command"),
    ("cmd-t", "New script tab"),
    ("cmd-w", "Close the tab"),
    ("ctrl-tab / ctrl-shift-tab", "Next / previous tab"),
    ("cmd-o", "Open a file"),
    ("cmd-1", "Show or hide the database browser"),
    ("cmd-b / cmd-2", "Show or hide the files panel"),
    ("cmd-3", "Show or hide the results panel"),
    (
        "cmd-shift-m",
        "Maximize the editor or the results panel (whichever has focus) / restore",
    ),
    (
        "cmd-c",
        "Copy the selected result cell, row(s) or column (all rows: with column names)",
    ),
    (
        "shift/cmd-click",
        "Select a range of result rows / toggle one row",
    ),
    (
        "cmd-a",
        "Select every result row fetched so far (or click the grid's top-left corner)",
    ),
    ("escape", "Clear the result row selection"),
    ("cmd-shift-d", "Start debugging a routine"),
    ("f10 / f11", "Debug: step over / step into"),
    ("f5 / shift-f5", "Debug: continue / stop"),
    ("cmd-s", "Save the script"),
    ("cmd-,", "Open config.json in the system editor"),
    ("cmd-plus / cmd-minus", "Zoom in / out"),
    ("cmd-0", "Reset zoom"),
    ("cmd-h", "Show this help"),
    ("cmd-q", "Quit"),
];

#[cfg(not(target_os = "macos"))]
const COMMANDS: &[(&str, &str)] = &[
    (
        "ctrl-enter",
        "Run the selection or the statement at the cursor",
    ),
    (
        "ctrl-alt-enter",
        "Run, always asking for the $n parameter values",
    ),
    (
        "ctrl-shift-enter",
        "Run the scripts selected in the files panel",
    ),
    (
        "ctrl-e / ctrl-shift-e",
        "Explain the statement / explain it with ANALYZE (runs it)",
    ),
    (
        "ctrl-i / ctrl-space",
        "AI: fix or change the SQL at the cursor",
    ),
    ("ctrl-shift-f", "Format the script"),
    ("ctrl-/", "Comment or uncomment the line / selection"),
    (
        "ctrl-j / ctrl-k",
        "Next / previous problem (errors first, then warnings)",
    ),
    ("ctrl-f", "Find in the script"),
    ("ctrl-r", "Find and replace in the script"),
    (
        "ctrl-p",
        "Go to a file; type > for snippets, : for commands",
    ),
    ("ctrl-shift-p", "Run a command"),
    ("ctrl-t", "New script tab"),
    ("ctrl-w", "Close the tab"),
    ("ctrl-tab / ctrl-shift-tab", "Next / previous tab"),
    ("ctrl-o", "Open a file"),
    ("ctrl-1", "Show or hide the database browser"),
    ("ctrl-b / ctrl-2", "Show or hide the files panel"),
    ("ctrl-3", "Show or hide the results panel"),
    (
        "ctrl-shift-m",
        "Maximize the editor or the results panel (whichever has focus) / restore",
    ),
    (
        "ctrl-c",
        "Copy the selected result cell, row(s) or column (all rows: with column names)",
    ),
    (
        "shift/ctrl-click",
        "Select a range of result rows / toggle one row",
    ),
    (
        "ctrl-a",
        "Select every result row fetched so far (or click the grid's top-left corner)",
    ),
    ("escape", "Clear the result row selection"),
    ("ctrl-shift-d", "Start debugging a routine"),
    ("f10 / f11", "Debug: step over / step into"),
    ("f5 / shift-f5", "Debug: continue / stop"),
    ("ctrl-s", "Save the script"),
    ("ctrl-,", "Open config.json in the system editor"),
    ("ctrl-plus / ctrl-minus", "Zoom in / out"),
    ("ctrl-0", "Reset zoom"),
    ("f1", "Show this help"),
    ("ctrl-q", "Quit"),
];

/// Focus bookkeeping for maximizing a pane. With the editor hidden, a
/// focus left on it reaches nothing, and gpui then drops every keystroke —
/// cmd-shift-m included — so each change moves focus into the pane on
/// screen, on the next render (the first place with a window).
pub(in crate::app) struct MaximizeFocus {
    /// Focus target of the maximized results panel's background, for the
    /// views with no focusable element of their own (plan, model, debug).
    pub(in crate::app) bottom: FocusHandle,
    /// Set when the maximized pane changes, and at launch, where it is what
    /// first focuses the editor (or the pane a restored maximize shows).
    pub(in crate::app) pending: bool,
}

impl MaximizeFocus {
    pub(in crate::app) fn new(cx: &mut Context<PgGuiApp>) -> Self {
        Self {
            bottom: cx.focus_handle(),
            pending: true,
        }
    }
}

impl PgGuiApp {
    /// About ▸ pg-gui on GitHub: open the project page in the browser.
    // &mut self is imposed by the action listener signature.
    #[allow(clippy::unused_self)]
    pub(in crate::app) fn open_github(
        &mut self,
        _: &OpenGitHub,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.open_url(REPO_URL);
    }

    /// Show or hide the files side panel (cmd-shift-e).
    pub(in crate::app) fn toggle_files_panel(
        &mut self,
        _: &ToggleFilesPanel,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A maximize hides the side panels; restoring is what shows one
        // that is on, so the toggle must not then hide it again.
        if self.restore_maximized(cx) && self.config.files_panel_visible {
            return;
        }
        self.config.files_panel_visible = !self.config.files_panel_visible;
        if self.config.files_panel_visible {
            self.load_tree(cx);
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// Show or hide the results panel (cmd-3).
    pub(in crate::app) fn toggle_results_panel(
        &mut self,
        _: &ToggleResultsPanel,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Under a maximized editor the panel is hidden by the maximize, so
        // restoring shows it; under a maximized results panel it is the one
        // on screen, so it is restored and then hidden.
        let maximized = self.config.maximized;
        if self.restore_maximized(cx)
            && maximized == Some(Maximized::Editor)
            && self.config.results_panel_visible
        {
            return;
        }
        self.config.results_panel_visible = !self.config.results_panel_visible;
        self.schedule_save(cx);
        cx.notify();
    }

    /// Show or hide the database object browser (cmd-1). Loads the schema
    /// list the first time it's revealed for the current connection.
    pub(in crate::app) fn toggle_db_panel(
        &mut self,
        _: &ToggleDbPanel,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Same as the files panel: restoring shows it if it is on.
        if self.restore_maximized(cx) && self.config.db_panel_visible {
            return;
        }
        self.config.db_panel_visible = !self.config.db_panel_visible;
        if self.config.db_panel_visible
            && self.db_nodes.is_empty()
            && !matches!(self.db_schema_load, DbSchemaLoad::Loading)
        {
            self.load_db_schemas(cx);
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// cmd-shift-m: restore when a pane is maximized, else maximize the one
    /// holding focus — the results panel when the grid or the message log
    /// has it, the editor otherwise (the side panels are never maximized).
    pub(in crate::app) fn toggle_maximize(
        &mut self,
        _: &ToggleMaximize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.restore_maximized(cx) {
            return;
        }
        let bottom_focused = self.results.focus_handle(cx).contains_focused(window, cx)
            || self.log_focus.contains_focused(window, cx);
        let pane = if bottom_focused {
            Maximized::Results
        } else {
            Maximized::Editor
        };
        self.set_maximized(Some(pane), cx);
    }

    /// View ▸ Maximize Editor: maximize the editor, or restore when it
    /// already is.
    pub(in crate::app) fn maximize_editor(
        &mut self,
        _: &MaximizeEditor,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_maximized(Maximized::Editor, cx);
    }

    /// View ▸ Maximize Results: maximize the bottom panel, or restore when
    /// it already is.
    pub(in crate::app) fn maximize_results(
        &mut self,
        _: &MaximizeResults,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_maximized(Maximized::Results, cx);
    }

    /// Maximize `pane`, or restore when it is the one already maximized.
    pub(in crate::app) fn toggle_maximized(&mut self, pane: Maximized, cx: &mut Context<Self>) {
        let next = (self.config.maximized != Some(pane)).then_some(pane);
        self.set_maximized(next, cx);
    }

    /// Restore the layout if a pane is maximized; whether one was.
    pub(in crate::app) fn restore_maximized(&mut self, cx: &mut Context<Self>) -> bool {
        if self.config.maximized.is_none() {
            return false;
        }
        self.set_maximized(None, cx);
        true
    }

    /// Set the maximized pane. Only the override changes — the panels' own
    /// visibility flags and sizes are untouched — so restoring brings the
    /// layout back as it was. Maximizing the results panel shows it even
    /// when cmd-3 had hidden it, since that is what was asked for.
    pub(in crate::app) fn set_maximized(
        &mut self,
        maximized: Option<Maximized>,
        cx: &mut Context<Self>,
    ) {
        if self.config.maximized == maximized {
            return;
        }
        if maximized == Some(Maximized::Results) && !self.config.results_panel_visible {
            self.config.results_panel_visible = true;
        }
        self.config.maximized = maximized;
        self.maximize_focus.pending = true;
        self.refresh_menus(cx);
        self.schedule_save(cx);
        cx.notify();
    }

    /// Move focus into the pane a maximize change left on screen: the grid,
    /// the log or the bottom panel's own background when the results panel
    /// is maximized, the editor otherwise. A focus left on a pane that is no
    /// longer drawn reaches nothing, and gpui then drops every keystroke.
    pub(in crate::app) fn focus_maximized_pane(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.config.maximized == Some(Maximized::Results) {
            let handle = match self.bottom_view {
                _ if self.debug.is_some() => self.maximize_focus.bottom.clone(),
                BottomView::Data => self.results.focus_handle(cx),
                BottomView::Log => self.log_focus.clone(),
                BottomView::Plan | BottomView::Model => self.maximize_focus.bottom.clone(),
            };
            window.focus(&handle, cx);
        } else {
            self.editor()
                .update(cx, |state, cx| state.focus(window, cx));
        }
    }

    /// Reload the object browser from scratch (collapse to the schema list
    /// and refetch), picking up objects created since the last load — and
    /// have the language server reload its schema cache with it.
    pub(in crate::app) fn refresh_db_tree(
        &mut self,
        _: &RefreshDbTree,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_lsp_schema();
        self.load_db_schemas(cx);
    }

    /// Toggle whether system schemas are listed, then reload.
    pub(in crate::app) fn toggle_system_schemas(&mut self, cx: &mut Context<Self>) {
        self.show_system_schemas = !self.show_system_schemas;
        self.load_db_schemas(cx);
    }

    /// Open the config file in the system default editor (cmd-,).
    /// Saved edits are picked up live by the config watcher.
    pub(in crate::app) fn open_config(
        &mut self,
        _: &OpenConfig,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = config::path() else {
            self.set_status("No config directory on this platform", cx);
            return;
        };
        // Write the current state first, so the file exists on a fresh
        // install and reflects this session rather than a stale launch.
        self.save_config();
        cx.open_with_system(&path);
        self.set_status(
            format!("Opened {} — saved edits reload live", path.display()),
            cx,
        );
    }

    /// Open a dialog listing every command and its keybinding
    /// (cmd-h on macOS, F1 elsewhere).
    // &mut self is imposed by the action listener signature.
    #[allow(clippy::unused_self)]
    pub(in crate::app) fn show_help(
        &mut self,
        _: &ShowHelp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }

        window.open_dialog(cx, |dialog, _, cx| {
            dialog
                .title("Commands")
                .w(px(520.))
                .child(
                    v_flex()
                        .gap_1()
                        .pb_2()
                        .text_sm()
                        .children(COMMANDS.iter().map(|(keys, description)| {
                            h_flex()
                                .gap_3()
                                .child(
                                    div()
                                        .w(px(190.))
                                        .flex_none()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .child(*keys),
                                )
                                .child(
                                    div()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(*description),
                                )
                        })),
                )
        });
    }

    pub(in crate::app) fn zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.config.zoom + ZOOM_STEP, cx);
    }

    pub(in crate::app) fn zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.config.zoom - ZOOM_STEP, cx);
    }

    pub(in crate::app) fn zoom_reset(
        &mut self,
        _: &ZoomReset,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_zoom(1.0, cx);
    }

    pub(in crate::app) fn set_theme(
        &mut self,
        action: &SetTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.config.theme == action.0 {
            return;
        }
        self.config.theme = action.0;
        self.apply_theme(window, cx);
        self.set_status(format!("Theme: {}", action.0.label()), cx);
        self.schedule_save(cx);
    }

    /// Apply the configured theme, restore the zoomed font sizes it may
    /// have reset, and re-mark the selected View ▸ Theme entry.
    pub(in crate::app) fn apply_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        apply_theme_selection(self.config.theme, window, cx);
        self.apply_zoom(cx);
        self.refresh_menus(cx);
    }

    fn set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
        // Snap to the step grid so repeated f32 steps don't accumulate drift.
        self.config.zoom = (zoom / ZOOM_STEP).round() * ZOOM_STEP;
        self.apply_zoom(cx);
        self.set_status(format!("Zoom {:.0}%", self.config.zoom * 100.), cx);
        self.schedule_save(cx);
    }

    /// Scale the theme font sizes by the configured zoom factor. All
    /// default-sized text follows `font_size` (the root sets the window rem
    /// size from it each frame); the SQL editor follows `mono_font_size`.
    pub(in crate::app) fn apply_zoom(&mut self, cx: &mut Context<Self>) {
        let zoom = self.config.zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        self.config.zoom = zoom;
        let theme = Theme::global_mut(cx);
        theme.font_size = self.base_font_size * zoom;
        theme.mono_font_size = self.base_mono_font_size * zoom;
        // The result columns were fitted to the old font size.
        self.results.update(cx, |table, cx| {
            table.delegate_mut().measure_columns(false, cx);
            table.refresh(cx);
        });
        cx.refresh_windows();
    }
}
