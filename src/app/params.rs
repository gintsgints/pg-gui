//! Parameterized runs: resolving a statement's `$n` from its comments, the
//! Run with Parameters dialog, and handing the chosen values to the Run and
//! Explain paths. The parsing and substitution are [`crate::params`]; the
//! decisions behind both are in `docs/params/DESIGN.md`.

use std::fmt::Write as _;
use std::rc::Rc;

use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    radio::{Radio, RadioGroup},
    v_flex,
};

use crate::app::PgGuiApp;
use crate::params::{self, Binding, Field, Source, Value};
use crate::{RunWithParameters, db};

/// What a parameterized run goes on to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Action {
    Run,
    Explain { analyze: bool },
}

impl Action {
    fn title(self) -> &'static str {
        match self {
            Self::Run => "Run",
            Self::Explain { analyze: false } => "Explain",
            Self::Explain { analyze: true } => "Explain Analyze",
        }
    }
}

/// A field's mode: how its text becomes SQL (design §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Value,
    Null,
    Sql,
}

impl Mode {
    const ALL: [Self; 3] = [Self::Value, Self::Null, Self::Sql];

    fn of(value: Option<&Value>) -> Self {
        match value {
            Some(Value::Null) => Self::Null,
            Some(Value::Sql(_)) => Self::Sql,
            Some(Value::Text(_)) | None => Self::Value,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Value => "Value",
            Self::Null => "NULL",
            Self::Sql => "SQL",
        }
    }
}

/// The text a value shows in its input.
fn input_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::Text(text) | Value::Sql(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
    }
}

struct Row {
    field: Field,
    mode: Mode,
    input: Entity<InputState>,
}

/// One statement's fields.
struct Group {
    /// The statement on one line, for its heading.
    label: String,
    rows: Vec<Row>,
}

struct ParamsForm {
    /// One per statement of the run, in order; a statement without
    /// parameters has no rows and draws nothing.
    groups: Vec<Group>,
    /// Takes a pasted `Parameters:` line.
    paste: Entity<InputState>,
    /// The group a pasted line fills: the one last focused.
    target: usize,
    /// What the last paste or confirm had to say.
    note: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl ParamsForm {
    fn new(
        statements: &[String],
        fields: Vec<Vec<Field>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let mut groups = Vec::new();
        for (g, (statement, fields)) in statements.iter().zip(fields).enumerate() {
            let rows = fields
                .into_iter()
                .map(|field| {
                    let input = cx.new(|cx| {
                        InputState::new(window, cx).default_value(input_text(field.value.as_ref()))
                    });
                    subscriptions.push(cx.subscribe_in(
                        &input,
                        window,
                        move |form: &mut Self, _, event: &InputEvent, _, _| {
                            if matches!(event, InputEvent::Focus) {
                                form.target = g;
                            }
                        },
                    ));
                    Row {
                        mode: Mode::of(field.value.as_ref()),
                        field,
                        input,
                    }
                })
                .collect();
            groups.push(Group {
                label: one_line(statement),
                rows,
            });
        }
        let paste = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Paste a \"Parameters:\" line to fill…")
        });
        subscriptions.push(cx.subscribe_in(
            &paste,
            window,
            |form: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    form.fill_from_paste(window, cx);
                }
            },
        ));
        let target = groups.iter().position(|g| !g.rows.is_empty()).unwrap_or(0);
        Self {
            groups,
            paste,
            target,
            note: None,
            _subscriptions: subscriptions,
        }
    }

    /// The input the dialog opens on: the first one still missing a value or
    /// holding a truncated one, else the first.
    fn first_input(&self) -> Option<Entity<InputState>> {
        let rows = || self.groups.iter().flat_map(|g| &g.rows);
        rows()
            .find(|r| r.field.source == Source::Missing || r.field.truncated)
            .or_else(|| rows().next())
            .map(|r| r.input.clone())
    }

    /// Fill the target statement's fields from the pasted line.
    fn fill_from_paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.paste.read(cx).value().to_string();
        if text.trim().is_empty() {
            self.note = None;
            cx.notify();
            return;
        }
        let Some(logged) = params::parse_logged(&text) else {
            self.note = Some("Not a \"Parameters: $1 = '…', …\" line".to_string());
            cx.notify();
            return;
        };
        let Some(group) = self.groups.get_mut(self.target) else {
            return;
        };
        let mut filled = 0;
        for row in &mut group.rows {
            let Some(entry) = logged.get(&row.field.n) else {
                continue;
            };
            row.mode = Mode::of(Some(&entry.value));
            row.field.truncated = entry.truncated;
            row.field.source = Source::Logged;
            let value = input_text(Some(&entry.value));
            row.input
                .update(cx, |state, cx| state.set_value(value, window, cx));
            filled += 1;
        }
        let unused = logged
            .keys()
            .filter(|n| !group.rows.iter().any(|r| r.field.n == **n))
            .count();
        let mut note = if self.groups.len() > 1 {
            format!("Filled {filled} value(s) of statement {}", self.target + 1)
        } else {
            format!("Filled {filled} value(s)")
        };
        if unused > 0 {
            let _ = write!(note, "; {unused} in the line are not used here");
        }
        self.note = Some(note);
        cx.notify();
    }

    /// The chosen values: one binding per statement (`None` for one without
    /// parameters), and every value by its [`params::memory_key`] to be
    /// remembered. `Err` says what to fix.
    #[allow(clippy::type_complexity)] // A pair, each half used once by the caller.
    fn bindings(&self, cx: &App) -> Result<(Vec<Option<Binding>>, Vec<(String, Value)>), String> {
        let mut remembered = Vec::new();
        let bindings = self
            .groups
            .iter()
            .map(|group| {
                if group.rows.is_empty() {
                    return Ok(None);
                }
                let mut binding = Binding::default();
                for row in &group.rows {
                    let text = row.input.read(cx).value().to_string();
                    let value = match row.mode {
                        Mode::Value => Value::Text(text),
                        Mode::Null => Value::Null,
                        Mode::Sql if text.trim().is_empty() => {
                            return Err(format!("{} needs an SQL expression", row.field.label()));
                        }
                        Mode::Sql => Value::Sql(text.trim().to_string()),
                    };
                    remembered.push((row.field.key.clone(), value.clone()));
                    binding.set(&row.field, value);
                }
                Ok(Some(binding))
            })
            .collect::<Result<_, String>>()?;
        Ok((bindings, remembered))
    }
}

/// A statement collapsed onto one line and cut short, for a group heading.
fn one_line(statement: &str) -> String {
    const LEN: usize = 90;
    let text = statement
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ");
    match text.char_indices().nth(LEN) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

/// A run waiting on its parameters: where it goes and what it runs.
#[derive(Clone)]
struct Pending {
    tab_id: u64,
    action: Action,
    sql: String,
    /// The scope label for status and log ("statement", "selection").
    scope: &'static str,
    /// Where its values are remembered (design §9): `file:<path>`, or
    /// `untitled:<connection key>`.
    memory: String,
}

/// Runs the dialog's form; whether the dialog may close.
type Confirm = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

impl PgGuiApp {
    /// Run with Parameters… (cmd-alt-enter): the Run, but the dialog always
    /// shows, even when the comments supply every value.
    pub(in crate::app) fn run_with_parameters(
        &mut self,
        _: &RunWithParameters,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_parameterized(Action::Run, true, window, cx);
    }

    /// Resolve the parameters of the SQL under the cursor and go on with
    /// `action`: straight away when nothing needs asking (no `$n`, or every
    /// value comes from a comment and `force` is off), through the dialog
    /// otherwise.
    pub(in crate::app) fn start_parameterized(
        &mut self,
        action: Action,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A run tab has no editor to act on.
        if self.active_is_run() {
            return;
        }
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        if tab.running {
            return;
        }
        let tab_id = tab.id;
        let Some((sql, scope)) = self.sql_under_cursor(window, cx) else {
            let status = match action {
                Action::Run => "Nothing to run",
                Action::Explain { .. } => "Nothing to explain",
            };
            self.set_status(status, cx);
            return;
        };
        // A Run's `$n` are per statement (design §7); an Explain takes what
        // it is given as one statement.
        let statements: Vec<String> = match action {
            Action::Run => db::statement_ranges(&sql)
                .into_iter()
                .map(|range| sql[range].to_string())
                .collect(),
            Action::Explain { .. } => vec![sql.clone()],
        };
        let pending = Pending {
            tab_id,
            action,
            sql,
            scope,
            memory: self.params_memory(self.active_tab),
        };
        let fields: Vec<Vec<Field>> = statements
            .iter()
            .map(|statement| {
                params::fields(statement, |key| {
                    self.config.remembered_param(&pending.memory, key)
                })
            })
            .collect();
        let has_params = fields.iter().any(|f| !f.is_empty());
        if !has_params || (!force && fields.iter().all(|f| params::can_skip_dialog(f))) {
            let bindings = fields
                .iter()
                .map(|f| {
                    if f.is_empty() {
                        None
                    } else {
                        Binding::from_fields(f)
                    }
                })
                .collect();
            self.dispatch_parameterized(pending, bindings, window, cx);
            return;
        }
        if window.has_active_dialog(cx) {
            return;
        }
        let form = cx.new(|cx| ParamsForm::new(&statements, fields, window, cx));
        Self::open_params_dialog(pending, form, window, cx);
    }

    /// Where tab `ix`'s parameter values are remembered: by file, or — an
    /// untitled tab has no identity that survives a restart or a park — with
    /// every untitled tab of the active connection.
    fn params_memory(&self, ix: usize) -> String {
        match self.tabs.get(ix).and_then(|tab| tab.path.as_ref()) {
            Some(path) => format!("file:{}", path.display()),
            None => format!("untitled:{}", Self::active_key(&self.config)),
        }
    }

    /// Go on with a resolved run, on the tab it was started from — which may
    /// have closed, or started something else, while the dialog was open.
    fn dispatch_parameterized(
        &mut self,
        pending: Pending,
        bindings: Vec<Option<Binding>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Pending {
            tab_id,
            action,
            sql,
            scope,
            ..
        } = pending;
        let Some(ix) = self.tab_index_by_id(tab_id) else {
            self.set_status("The tab closed before it ran", cx);
            return;
        };
        if self.tabs[ix].running {
            return;
        }
        match action {
            Action::Run => self.execute_run(ix, sql, scope, bindings, window, cx),
            Action::Explain { analyze } => {
                let binding = bindings.into_iter().next().flatten();
                self.execute_explain(ix, sql, scope, analyze, binding.as_ref(), window, cx);
            }
        }
    }

    fn open_params_dialog(
        pending: Pending,
        form: Entity<ParamsForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Deferred, so it lands after `open_dialog` below, which focuses the
        // dialog's own handle.
        if let Some(first) = form.read(cx).first_input() {
            cx.defer_in(window, move |_, window, cx| {
                first.update(cx, |state, cx| {
                    state.focus(window, cx);
                    state.select_all(window, cx);
                });
            });
        }
        let app = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let confirm: Confirm = {
                let (app, form, pending) = (app.clone(), form.clone(), pending.clone());
                Rc::new(move |window: &mut Window, cx: &mut App| {
                    let (bindings, remembered) = match form.read(cx).bindings(cx) {
                        Ok(chosen) => chosen,
                        Err(note) => {
                            form.update(cx, |form, cx| {
                                form.note = Some(note);
                                cx.notify();
                            });
                            window.refresh();
                            return false;
                        }
                    };
                    app.update(cx, |this, cx| {
                        // Remembered whether or not the run then succeeds:
                        // the next attempt likely fixes the SQL, not the
                        // values.
                        this.config.remember_params(&pending.memory, remembered);
                        this.schedule_save(cx);
                        this.dispatch_parameterized(pending.clone(), bindings, window, cx);
                    })
                    .ok();
                    true
                })
            };
            let title = pending.action.title();
            let state = form.read(cx);
            let muted = cx.theme().muted_foreground;
            let warning = cx.theme().warning;
            let groups = statement_groups(&form, state, muted, warning);
            let ok = confirm.clone();
            dialog
                .title(format!("{title} with Parameters"))
                .w(px(680.))
                .on_ok(move |_, window, cx| ok(window, cx))
                .child(
                    v_flex()
                        .gap_4()
                        .pb_2()
                        .child(Input::new(&state.paste))
                        .child(
                            v_flex()
                                .id("params-groups")
                                .max_h(px(420.))
                                .overflow_y_scroll()
                                .gap_4()
                                .child(groups),
                        )
                        .children(
                            state
                                .note
                                .clone()
                                .map(|note| div().text_sm().text_color(muted).child(note)),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_end()
                                .child(Button::new("cancel").label("Cancel").on_click(
                                    |_, window, cx| {
                                        window.close_dialog(cx);
                                    },
                                ))
                                .child(Button::new("confirm").primary().label(title).on_click(
                                    move |_, window, cx| {
                                        if confirm(window, cx) {
                                            window.close_dialog(cx);
                                        }
                                    },
                                )),
                        ),
                )
        });
    }
}

/// Every statement's fields under its heading; the statement count is only
/// spelled out when there is more than one with parameters.
fn statement_groups(
    form: &Entity<ParamsForm>,
    state: &ParamsForm,
    muted: gpui::Hsla,
    warning: gpui::Hsla,
) -> impl gpui::IntoElement {
    let several = state.groups.iter().filter(|g| !g.rows.is_empty()).count() > 1;
    v_flex().gap_4().children(
        state
            .groups
            .iter()
            .enumerate()
            .filter(|(_, g)| !g.rows.is_empty())
            .map(|(g, group)| {
                let heading = if several {
                    format!("Statement {} · {}", g + 1, group.label)
                } else {
                    group.label.clone()
                };
                v_flex()
                    .gap_2()
                    .child(div().text_sm().text_color(muted).child(heading))
                    .children(
                        group
                            .rows
                            .iter()
                            .enumerate()
                            .map(|(r, row)| field_row(form, g, r, row, muted, warning)),
                    )
            }),
    )
}

/// One parameter's row: `$n`, name and type, the mode, the input, and its
/// description or truncation warning underneath.
fn field_row(
    form: &Entity<ParamsForm>,
    g: usize,
    r: usize,
    row: &Row,
    muted: gpui::Hsla,
    warning: gpui::Hsla,
) -> impl gpui::IntoElement {
    let field = &row.field;
    let name = field.declaration.as_ref().map(|d| d.name.clone());
    let description = field
        .declaration
        .as_ref()
        .and_then(|d| d.description.clone());
    let weak = form.downgrade();
    let modes = RadioGroup::horizontal(("param-mode", g * 1000 + r))
        .selected_index(Mode::ALL.iter().position(|m| *m == row.mode))
        .children(Mode::ALL.iter().enumerate().map(|(ix, mode)| {
            Radio::new(("param-mode-option", (g * 1000 + r) * 3 + ix)).label(mode.label())
        }))
        .on_click(move |ix, window, cx| {
            weak.update(cx, |form, cx| {
                if let Some(row) = form.groups.get_mut(g).and_then(|g| g.rows.get_mut(r)) {
                    row.mode = Mode::ALL[*ix];
                }
                cx.notify();
            })
            .ok();
            window.refresh();
        });
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .gap_3()
                .items_center()
                .child(
                    h_flex()
                        .w(px(190.))
                        .flex_none()
                        .gap_2()
                        .child(div().text_color(muted).child(format!("${}", field.n)))
                        .children(name)
                        .children(
                            field
                                .ty()
                                .map(|ty| div().text_sm().text_color(muted).child(ty.to_string())),
                        ),
                )
                .child(div().flex_none().child(modes))
                .child(
                    div()
                        .flex_1()
                        .child(Input::new(&row.input).disabled(row.mode == Mode::Null)),
                ),
        )
        .children(field.truncated.then(|| {
            div().text_sm().text_color(warning).child(
                "⚠ cut short in the server log (log_parameter_max_length) — not the value that ran",
            )
        }))
        .children(description.map(|d| div().text_sm().text_color(muted).child(d)))
}
