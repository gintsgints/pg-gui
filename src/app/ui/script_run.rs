//! A run tab's view, drawn where the editor would be: a header naming the
//! batch and its connection with a running tally and a Stop button, over one
//! row per script with its status, statement count and time. Clicking a row
//! shows that script's log and result sets in the bottom panel.

use gpui::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    spinner::Spinner,
    v_flex,
};

use crate::CancelQuery;
use crate::app::script_run::{ScriptRun, ScriptStatus};
use crate::app::{PgGuiApp, format_elapsed};

impl PgGuiApp {
    /// The active run tab's view; empty when the active tab is not one.
    pub(in crate::app) fn render_script_run(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(run) = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| tab.run.as_ref())
        else {
            return div().into_any_element();
        };
        v_flex()
            .size_full()
            .p_2()
            .gap_2()
            .child(Self::render_script_run_header(run, cx))
            .child(
                v_flex()
                    .id("script-run-rows")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .text_sm()
                    .children(
                        run.entries
                            .iter()
                            .enumerate()
                            .map(|(ix, _)| Self::render_script_row(run, ix, cx)),
                    ),
            )
            .into_any_element()
    }

    /// "N script(s) on <connection>", the tally so far and the run's clock,
    /// with Stop while it runs.
    fn render_script_run_header(run: &ScriptRun, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tally = Vec::new();
        for (status, word) in [
            (ScriptStatus::Ok, "ok"),
            (ScriptStatus::Failed, "failed"),
            (ScriptStatus::Skipped, "skipped"),
        ] {
            let n = run.count(status);
            if n > 0 {
                tally.push(format!("{n} {word}"));
            }
        }
        tally.push(format_elapsed(run.elapsed()));
        let running = run.is_running();
        h_flex()
            .gap_2()
            .items_center()
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(format!(
                "{} script(s) on {}",
                run.entries.len(),
                run.connection
            )))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(tally.join(" · ")),
            )
            .child(div().flex_1())
            .when(running, |this| {
                this.child(
                    Button::new("script-run-stop")
                        .danger()
                        .small()
                        .label("Stop")
                        .tooltip("Cancel the running script; the rest are skipped")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_query(&CancelQuery, window, cx);
                        })),
                )
            })
    }

    /// One script's row: status, name, statements and time; the selected
    /// row is highlighted.
    fn render_script_row(run: &ScriptRun, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let entry = &run.entries[ix];
        let theme = cx.theme();
        let (glyph, word, color) = match entry.status {
            ScriptStatus::Queued => ("○", "queued", theme.muted_foreground),
            ScriptStatus::Running => ("", "running", theme.foreground),
            ScriptStatus::Ok => ("✓", "ok", theme.success),
            ScriptStatus::Failed => ("✗", "failed", theme.danger),
            ScriptStatus::Skipped => ("–", "skipped", theme.muted_foreground),
        };
        let statements = match entry.status {
            ScriptStatus::Ok | ScriptStatus::Failed => format!("{} stmt", entry.statements),
            _ => String::new(),
        };
        let elapsed = entry.elapsed().map(format_elapsed).unwrap_or_default();
        let selected = ix == run.selected;
        let (selected_bg, hover_bg) = (theme.list_active, theme.list_hover);
        h_flex()
            .id(("script-run-row", ix))
            .gap_3()
            .px_2()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .when(selected, |this| this.bg(selected_bg))
            .when(!selected, |this| this.hover(|this| this.bg(hover_bg)))
            .on_click(cx.listener(move |this, _, _, cx| this.select_script_entry(ix, cx)))
            .child(
                h_flex()
                    .w(px(90.))
                    .gap_1()
                    .text_color(color)
                    .map(|this| {
                        if entry.status == ScriptStatus::Running {
                            this.child(Spinner::new().xsmall())
                        } else {
                            this.child(glyph)
                        }
                    })
                    .child(word),
            )
            .child(div().flex_1().truncate().child(entry.label.clone()))
            .child(
                div()
                    .w(px(70.))
                    .text_color(theme.muted_foreground)
                    .child(statements),
            )
            .child(
                div()
                    .w(px(70.))
                    .text_right()
                    .text_color(theme.muted_foreground)
                    .child(elapsed),
            )
            .into_any_element()
    }
}
