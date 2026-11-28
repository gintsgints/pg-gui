//! Schema comparison (Connection ▸ Compare Schemas…): the dialog, the
//! load → diff → render run on the background executor, and the tab the
//! script lands in. The engine is [`crate::schema_diff`]; the decisions behind
//! it are in `docs/schema-diff/DESIGN.md`.
//!
//! The target is always the active connection (design §7). The script lands
//! in a new untitled tab, which belongs to that connection, so running it
//! reaches the database it was generated for — and a comparison that finishes
//! after the window switched connection is discarded rather than opened on
//! the wrong one.

use std::rc::Rc;

use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    radio::{Radio, RadioGroup},
    v_flex,
};

use crate::app::{PgGuiApp, mask_credentials};
use crate::schema_diff::ModelSource as _;
use crate::schema_diff::diff::{ObjectKind, diff};
use crate::schema_diff::load::ConnectionSource;
use crate::schema_diff::script::{Header, Mode, Script, render};
use crate::{CompareSchemas, db};

/// What the dialog has picked so far.
struct CompareForm {
    /// Saved connections other than the active one: `(label, url)`.
    sources: Vec<(String, String)>,
    source: usize,
    /// The selected source's schemas, each with whether it is ticked;
    /// `None` while they load.
    schemas: Option<Result<Vec<(String, bool)>, String>>,
    /// The object kinds to compare, in [`ObjectKind::ALL`] order.
    kinds: Vec<ObjectKind>,
    mode: Mode,
    /// Bumped on every source pick, so a schema list that arrives for an
    /// earlier pick is dropped.
    generation: u64,
}

impl CompareForm {
    fn chosen_schemas(&self) -> Vec<String> {
        match &self.schemas {
            Some(Ok(schemas)) => schemas
                .iter()
                .filter(|(_, ticked)| *ticked)
                .map(|(name, _)| name.clone())
                .collect(),
            _ => Vec::new(),
        }
    }

    fn ready(&self) -> bool {
        !self.kinds.is_empty() && !self.chosen_schemas().is_empty()
    }
}

/// Starts a comparison from the dialog's form; whether the dialog may close.
type Start = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

/// A confirmed comparison: the source and what to compare of it.
struct Request {
    source: ConnectionSource,
    schemas: Vec<String>,
    kinds: Vec<ObjectKind>,
    mode: Mode,
}

impl PgGuiApp {
    pub(in crate::app) fn compare_schemas(
        &mut self,
        _: &CompareSchemas,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let sources: Vec<(String, String)> = self
            .config
            .recent_connections
            .iter()
            .filter(|c| c.url != self.config.connection_string)
            .map(|c| {
                let label = if c.name.is_empty() {
                    mask_credentials(&c.url)
                } else {
                    c.name.clone()
                };
                (label, c.url.clone())
            })
            .collect();
        if sources.is_empty() {
            self.set_status(
                "Compare Schemas needs a second saved connection to compare with",
                cx,
            );
            return;
        }
        let form = cx.new(|_| CompareForm {
            sources,
            source: 0,
            schemas: None,
            kinds: ObjectKind::ALL.to_vec(),
            mode: Mode::Additive,
            generation: 0,
        });
        load_source_schemas(form.downgrade(), window, cx);
        self.open_compare_dialog(form, window, cx);
    }

    fn open_compare_dialog(
        &self,
        form: Entity<CompareForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.connection_label();
        let app = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            // Shared by the Compare button and the dialog's Enter binding:
            // reads the form and starts, reporting whether the dialog may
            // close.
            let start: Start = {
                let (app, form) = (app.clone(), form.clone());
                Rc::new(move |window: &mut Window, cx: &mut App| {
                    let state = form.read(cx);
                    if !state.ready() {
                        return false;
                    }
                    let (label, url) = state.sources[state.source].clone();
                    let request = Request {
                        source: ConnectionSource {
                            label,
                            conn_str: url,
                        },
                        schemas: state.chosen_schemas(),
                        kinds: state.kinds.clone(),
                        mode: state.mode,
                    };
                    app.update(cx, |this, cx| this.start_compare(request, window, cx))
                        .ok();
                    true
                })
            };
            let state = form.read(cx);
            let ready = state.ready();
            let muted = cx.theme().muted_foreground;
            let heading = |text: &str| div().text_sm().text_color(muted).child(text.to_string());
            let confirm = start.clone();
            dialog
                .title("Compare schemas")
                .w(px(520.))
                .on_ok(move |_, window, cx| confirm(window, cx))
                .child(
                    v_flex()
                        .gap_4()
                        .pb_2()
                        .child(div().text_sm().child(format!(
                            "Generates the script that makes “{target}” (the active connection) \
                             match the source. It opens in a new tab; nothing runs until you run it."
                        )))
                        .child(
                            v_flex()
                                .gap_1()
                                .child(heading("Source"))
                                .child(source_list(&form, state)),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(heading("Schemas"))
                                .child(schema_list(&form, state, cx)),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(heading("Object types"))
                                .child(kind_list(&form, state)),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(heading("Mode"))
                                .child(mode_choice(&form, state.mode)),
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
                                .child(
                                    Button::new("compare")
                                        .primary()
                                        .label("Compare")
                                        .disabled(!ready)
                                        .on_click(move |_, window, cx| {
                                            if start(window, cx) {
                                                window.close_dialog(cx);
                                            }
                                        }),
                                ),
                        ),
                )
        });
    }

    /// Load both sides, diff and render on the background executor, then
    /// open the script — unless the window has left the target connection
    /// meanwhile.
    fn start_compare(&mut self, request: Request, window: &mut Window, cx: &mut Context<Self>) {
        let target = ConnectionSource {
            label: self.connection_label(),
            conn_str: self.config.connection_string.clone(),
        };
        self.set_status(
            format!(
                "Comparing schemas: {} → {}…",
                request.source.label(),
                target.label()
            ),
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let target_url = target.conn_str.clone();
            let result = cx
                .background_spawn(async move { compare(&request, &target) })
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.config.connection_string != target_url {
                    this.set_status(
                        "Schema comparison discarded: the connection changed while it ran",
                        cx,
                    );
                    return;
                }
                match result {
                    Ok(script) => this.open_compare_script(script, window, cx),
                    Err(err) => this.set_status(format!("Schema comparison failed: {err}"), cx),
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_compare_script(&mut self, script: Script, window: &mut Window, cx: &mut Context<Self>) {
        let summary = format!(
            "Schema comparison: {} statement(s), {} skipped, {} extra in target",
            script.statements,
            script.skipped.len(),
            script.extra.len(),
        );
        let ix = self.add_tab(script.text, None, window, cx);
        self.activate_tab(ix, window, cx);
        self.save_config();
        self.set_status(summary, cx);
    }
}

/// Load the source and the target concurrently, then diff and render.
fn compare(request: &Request, target: &ConnectionSource) -> Result<Script, String> {
    let label = |side: &ConnectionSource, err: String| format!("{}: {err}", side.label());
    let (source_model, target_model) = std::thread::scope(|scope| {
        let source = scope.spawn(|| request.source.load(&request.schemas));
        let target_model = target.load(&request.schemas);
        let source_model = source
            .join()
            .unwrap_or_else(|_| Err("loading the source panicked".into()));
        (source_model, target_model)
    });
    let source_model = source_model.map_err(|err| label(&request.source, err))?;
    let target_model = target_model.map_err(|err| label(target, err))?;
    let generated_at = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    let source_label = request.source.label();
    let target_label = target.label();
    let header = Header {
        source: &source_label,
        target: &target_label,
        generated_at: &generated_at,
        kinds: &request.kinds,
    };
    render(
        &diff(&target_model, &source_model).only(&request.kinds),
        &target_model,
        &source_model,
        &header,
        request.mode,
    )
}

/// Fetch the selected source's schema list, every schema ticked.
fn load_source_schemas(form: WeakEntity<CompareForm>, window: &mut Window, cx: &mut App) {
    let Some((generation, url)) = form
        .update(cx, |form, cx| {
            form.generation += 1;
            form.schemas = None;
            cx.notify();
            (form.generation, form.sources[form.source].1.clone())
        })
        .ok()
    else {
        return;
    };
    window
        .spawn(cx, async move |cx| {
            let result = cx
                .background_spawn(async move {
                    db::Catalog::connect(&url).and_then(|mut catalog| catalog.list_schemas(false))
                })
                .await;
            form.update(cx, |form, cx| {
                if form.generation == generation {
                    form.schemas = Some(
                        result.map(|names| names.into_iter().map(|name| (name, true)).collect()),
                    );
                    cx.notify();
                }
            })
            .ok();
            cx.update(|window, _| window.refresh()).ok();
        })
        .detach();
}

fn source_list(form: &Entity<CompareForm>, state: &CompareForm) -> impl gpui::IntoElement {
    let form = form.downgrade();
    div()
        .id("compare-sources")
        .max_h(px(160.))
        .overflow_y_scroll()
        .child(
            RadioGroup::vertical("compare-source")
                .selected_index(Some(state.source))
                .children(
                    state
                        .sources
                        .iter()
                        .enumerate()
                        .map(|(ix, (label, _))| Radio::new(("source", ix)).label(label.clone())),
                )
                .on_click(move |ix, window, cx| {
                    let ix = *ix;
                    let changed = form
                        .update(cx, |form, _| {
                            let changed = form.source != ix;
                            form.source = ix;
                            changed
                        })
                        .unwrap_or(false);
                    if changed {
                        load_source_schemas(form.clone(), window, cx);
                    }
                    window.refresh();
                }),
        )
}

fn schema_list(
    form: &Entity<CompareForm>,
    state: &CompareForm,
    cx: &App,
) -> impl gpui::IntoElement {
    let muted = cx.theme().muted_foreground;
    let note = |text: String| div().text_sm().text_color(muted).child(text);
    let list = div()
        .id("compare-schemas")
        .max_h(px(160.))
        .overflow_y_scroll();
    match &state.schemas {
        None => list.child(note("Loading schemas…".into())),
        Some(Err(err)) => list.child(note(format!("Could not read the source: {err}"))),
        Some(Ok(schemas)) if schemas.is_empty() => {
            list.child(note("The source has no schemas to compare.".into()))
        }
        Some(Ok(schemas)) => list.child(v_flex().gap_1().children(schemas.iter().enumerate().map(
            |(ix, (name, ticked))| {
                let form = form.downgrade();
                Checkbox::new(("schema", ix))
                    .label(name.clone())
                    .checked(*ticked)
                    .on_click(move |checked, window, cx| {
                        form.update(cx, |form, cx| {
                            if let Some(Ok(schemas)) = &mut form.schemas
                                && let Some(entry) = schemas.get_mut(ix)
                            {
                                entry.1 = *checked;
                            }
                            cx.notify();
                        })
                        .ok();
                        window.refresh();
                    })
            },
        ))),
    }
}

fn kind_list(form: &Entity<CompareForm>, state: &CompareForm) -> impl gpui::IntoElement {
    h_flex()
        .flex_wrap()
        .gap_x_4()
        .gap_y_1()
        .children(ObjectKind::ALL.into_iter().enumerate().map(|(ix, kind)| {
            let form = form.downgrade();
            Checkbox::new(("kind", ix))
                .label(kind.label())
                .checked(state.kinds.contains(&kind))
                .on_click(move |checked, window, cx| {
                    form.update(cx, |form, cx| {
                        form.kinds.retain(|other| *other != kind);
                        if *checked {
                            form.kinds.push(kind);
                            form.kinds.sort();
                        }
                        cx.notify();
                    })
                    .ok();
                    window.refresh();
                })
        }))
}

fn mode_choice(form: &Entity<CompareForm>, mode: Mode) -> impl gpui::IntoElement {
    let form = form.downgrade();
    RadioGroup::vertical("compare-mode")
        .selected_index(Some(usize::from(mode == Mode::Full)))
        .child(Radio::new("additive").label("Additive — only adds; never drops or retypes"))
        .child(Radio::new("full").label("Full — includes DROPs and column type changes"))
        .on_click(move |ix, window, cx| {
            let mode = if *ix == 1 { Mode::Full } else { Mode::Additive };
            form.update(cx, |form, cx| {
                form.mode = mode;
                cx.notify();
            })
            .ok();
            window.refresh();
        })
}
