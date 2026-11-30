//! Data models: the tables a table's foreign keys connect it to, drawn in
//! the bottom panel's Model view or copied as a Mermaid `erDiagram` (see
//! [`crate::data_model`]). The quick paths take the tables one hop away;
//! the Data Model dialog loads the foreign-key graph once and lets the user
//! pick the direction, the depth and which tables to leave out first.

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _,
    IntoElement as _, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, WeakEntity, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    radio::{Radio, RadioGroup},
    v_flex,
};

use crate::app::{BottomView, PgGuiApp};
use crate::data_model::layout::{self, Layout, Metrics};
use crate::data_model::{self, DataModel, Direction, Graph};
use crate::{db, db_tree};

/// How many foreign-key hops from the chosen table the quick paths reach,
/// and where the dialog's depth starts.
const DEPTH: usize = 1;

/// The dialog's depth choices; the last one is unlimited.
const DEPTHS: [usize; 6] = [1, 2, 3, 4, 5, usize::MAX];

/// What becomes of a data model once it is read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Output {
    /// Drawn in the active tab's Model view.
    Draw,
    /// Copied to the clipboard as Mermaid.
    Copy,
}

/// A data model laid out for the Model view.
pub(in crate::app) struct Diagram {
    /// `schema.table` of the table it was drawn around.
    pub(in crate::app) label: String,
    pub(in crate::app) model: DataModel,
    pub(in crate::app) layout: Layout,
    /// The sizes `layout` was computed for, which the boxes are drawn at.
    pub(in crate::app) metrics: Metrics,
}

/// The diagram's sizes, from the theme's monospace font.
fn diagram_metrics(cx: &App) -> Metrics {
    let font = f32::from(cx.theme().mono_font_size);
    Metrics {
        // Monospace advance is close to 0.6 em for the usual coding fonts.
        char_width: font * 0.62,
        row_height: font + 6.,
        header_height: font + 12.,
        padding: 10.,
        layer_gap: 90.,
        box_gap: 24.,
        min_width: 140.,
    }
}

/// What the Data Model dialog has picked so far.
struct ModelForm {
    /// The connection the graph was read from, so the columns come from the
    /// same database even if the window switches meanwhile.
    conn: String,
    /// The foreign-key graph; `None` while it loads.
    graph: Option<Result<Graph, String>>,
    direction: Direction,
    depth: usize,
    /// Tables left out: still listed (unticked) so they can be put back, but
    /// not walked through, so what lies only beyond them drops out too.
    pruned: HashSet<u32>,
}

impl ModelForm {
    /// The ticked tables, the seed first.
    fn chosen(&self) -> Vec<u32> {
        match &self.graph {
            Some(Ok(graph)) => graph
                .reach(self.direction, self.depth, &self.pruned)
                .iter()
                .map(|reached| reached.oid)
                .filter(|oid| !self.pruned.contains(oid))
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Reads the dialog's pick into `Output`; whether the dialog may close.
type Confirm = Rc<dyn Fn(Output, &mut App) -> bool>;

impl PgGuiApp {
    /// Draw or copy the data model around the browser's table row `id`, one
    /// hop in either direction.
    pub(in crate::app) fn quick_data_model(
        &mut self,
        id: &SharedString,
        output: Output,
        cx: &mut Context<Self>,
    ) {
        let Some((schema, table)) = self.db_table(id) else {
            return;
        };
        let conn = self.config.connection_string.clone();
        let label = format!("{schema}.{table}");
        let load_conn = conn.clone();
        self.deliver_model(label, output, conn, cx, move || {
            let mut catalog = db::Catalog::connect(&load_conn)?;
            data_model::load(&mut catalog, &schema, &table, DEPTH)
        });
    }

    /// Open the Data Model dialog for the browser's table row `id`.
    pub(in crate::app) fn show_data_model_dialog(
        &mut self,
        id: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let Some((schema, table)) = self.db_table(id) else {
            return;
        };
        let conn = self.config.connection_string.clone();
        let form = cx.new(|_| ModelForm {
            conn: conn.clone(),
            graph: None,
            direction: Direction::Both,
            depth: DEPTH,
            pruned: HashSet::new(),
        });

        let weak = form.downgrade();
        let (load_schema, load_table) = (schema.clone(), table.clone());
        window
            .spawn(cx, async move |cx| {
                let result = cx
                    .background_spawn(async move {
                        let mut catalog = db::Catalog::connect(&conn)?;
                        Graph::load(&mut catalog, &load_schema, &load_table)
                    })
                    .await;
                weak.update(cx, |form, cx| {
                    form.graph = Some(result);
                    cx.notify();
                })
                .ok();
                cx.update(|window, _| window.refresh()).ok();
            })
            .detach();

        Self::open_data_model_dialog(form, format!("{schema}.{table}"), window, cx);
    }

    fn open_data_model_dialog(
        form: Entity<ModelForm>,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            // Shared by the buttons and the dialog's Enter binding (Draw).
            let confirm: Confirm = {
                let (app, form, label) = (app.clone(), form.clone(), label.clone());
                Rc::new(move |output, cx: &mut App| {
                    let state = form.read(cx);
                    let Some(Ok(graph)) = &state.graph else {
                        return false;
                    };
                    let (graph, oids, conn) = (graph.clone(), state.chosen(), state.conn.clone());
                    let label = label.clone();
                    app.update(cx, |this, cx| {
                        let load_conn = conn.clone();
                        this.deliver_model(label, output, conn, cx, move || {
                            let mut catalog = db::Catalog::connect(&load_conn)?;
                            graph.model(&mut catalog, &oids)
                        });
                    })
                    .ok();
                    true
                })
            };
            let state = form.read(cx);
            let ready = matches!(state.graph, Some(Ok(_)));
            let muted = cx.theme().muted_foreground;
            let heading = |text: &str| div().text_sm().text_color(muted).child(text.to_string());
            let (on_ok, copy) = (confirm.clone(), confirm.clone());
            dialog
                .title(format!("Data model of {label}"))
                .w(px(520.))
                .on_ok(move |_, _, cx| on_ok(Output::Draw, cx))
                .child(
                    v_flex()
                        .gap_4()
                        .pb_2()
                        .child(div().text_sm().child(
                            "Pick the tables to include. Unticking a table also leaves out \
                             the tables reached only through it.",
                        ))
                        .child(
                            v_flex()
                                .gap_1()
                                .child(heading("Follow"))
                                .child(direction_choice(&form, state.direction)),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(heading("Depth (foreign-key hops)"))
                                .child(depth_choice(&form, state.depth)),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(heading("Tables"))
                                .child(table_list(&form, state, cx)),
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
                                    Button::new("copy-mermaid")
                                        .label("Copy as Mermaid")
                                        .disabled(!ready)
                                        .on_click(move |_, window, cx| {
                                            if copy(Output::Copy, cx) {
                                                window.close_dialog(cx);
                                            }
                                        }),
                                )
                                .child(
                                    Button::new("draw-model")
                                        .primary()
                                        .label("Draw")
                                        .disabled(!ready)
                                        .on_click(move |_, window, cx| {
                                            if confirm(Output::Draw, cx) {
                                                window.close_dialog(cx);
                                            }
                                        }),
                                ),
                        ),
                )
        });
    }

    /// `(schema, table)` of the browser's table row `id`.
    fn db_table(&self, id: &SharedString) -> Option<(String, String)> {
        db_tree::find(&self.db_nodes, id)
            .filter(|node| node.kind == db_tree::NodeKind::Table)
            .map(|node| (node.schema.to_string(), node.object.to_string()))
    }

    /// Run `load` (which reads from `conn`) on the background executor, then
    /// draw or copy the model it reads and report in the status bar. A
    /// drawing that finishes after the window left `conn` is discarded, since
    /// the Model view belongs to the connection the tab is on now.
    fn deliver_model(
        &mut self,
        label: String,
        output: Output,
        conn: String,
        cx: &mut Context<Self>,
        load: impl FnOnce() -> Result<DataModel, String> + Send + 'static,
    ) {
        self.set_status(format!("Reading the data model of {label}…"), cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { load() }).await;
            this.update(cx, |this, cx| {
                let model = match result {
                    Ok(model) => model,
                    Err(err) => {
                        this.set_status(format!("Data model failed: {err}"), cx);
                        return;
                    }
                };
                let count = model.tables.len();
                let tables = if count == 1 { "table" } else { "tables" };
                match output {
                    Output::Copy => {
                        cx.write_to_clipboard(ClipboardItem::new_string(data_model::mermaid(
                            &model,
                        )));
                        this.set_status(
                            format!(
                                "Copied the data model of {label} as Mermaid ({count} {tables})"
                            ),
                            cx,
                        );
                    }
                    Output::Draw if this.config.connection_string != conn => {
                        this.set_status(
                            "Data model discarded: the connection changed while it loaded",
                            cx,
                        );
                    }
                    Output::Draw => {
                        let status = format!("Drew the data model of {label} ({count} {tables})");
                        this.show_diagram(label, model, cx);
                        this.set_status(status, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Lay `model` out and show it in the active tab's Model view.
    fn show_diagram(&mut self, label: String, model: DataModel, cx: &mut Context<Self>) {
        let metrics = diagram_metrics(cx);
        let layout = layout::layout(&model, &metrics);
        let active = self.active_tab;
        let Some(tab) = self.tabs.get_mut(active) else {
            return;
        };
        tab.result.model = Some(Rc::new(Diagram {
            label,
            model,
            layout,
            metrics,
        }));
        self.reveal_bottom_view(BottomView::Model, cx);
        cx.notify();
    }
}

fn direction_choice(form: &Entity<ModelForm>, direction: Direction) -> impl gpui::IntoElement {
    const CHOICES: [Direction; 3] = [
        Direction::Both,
        Direction::References,
        Direction::ReferencedBy,
    ];
    let form = form.downgrade();
    RadioGroup::vertical("model-direction")
        .selected_index(CHOICES.iter().position(|d| *d == direction))
        .child(Radio::new("both").label("Both directions"))
        .child(Radio::new("references").label("Tables it references"))
        .child(Radio::new("referenced-by").label("Tables that reference it"))
        .on_click(move |ix, window, cx| {
            update(&form, window, cx, |form| form.direction = CHOICES[*ix]);
        })
}

fn depth_choice(form: &Entity<ModelForm>, depth: usize) -> impl gpui::IntoElement {
    let form = form.downgrade();
    RadioGroup::horizontal("model-depth")
        .selected_index(DEPTHS.iter().position(|d| *d == depth))
        .children(DEPTHS.iter().map(|&d| {
            let label = if d == usize::MAX {
                "All".to_string()
            } else {
                d.to_string()
            };
            Radio::new(("depth", d)).label(label)
        }))
        .on_click(move |ix, window, cx| {
            update(&form, window, cx, |form| form.depth = DEPTHS[*ix]);
        })
}

/// The tables the current pick reaches, grouped by distance from the seed,
/// each with a checkbox (the seed's is always on).
fn table_list(form: &Entity<ModelForm>, state: &ModelForm, cx: &App) -> impl gpui::IntoElement {
    let muted = cx.theme().muted_foreground;
    let note = |text: String| div().text_sm().text_color(muted).child(text);
    let list = div().id("model-tables").max_h(px(240.)).overflow_y_scroll();
    let graph = match &state.graph {
        None => return list.child(note("Reading foreign keys…".into())),
        Some(Err(err)) => return list.child(note(format!("Could not read the database: {err}"))),
        Some(Ok(graph)) => graph,
    };
    let mut rows: Vec<AnyElement> = Vec::new();
    let mut last_hops = None;
    for reached in graph.reach(state.direction, state.depth, &state.pruned) {
        if last_hops != Some(reached.hops) {
            last_hops = Some(reached.hops);
            let group = match reached.hops {
                0 => "Selected table".to_string(),
                1 => "1 hop".to_string(),
                n => format!("{n} hops"),
            };
            rows.push(note(group).pt_1().into_any_element());
        }
        let oid = reached.oid;
        let weak = form.downgrade();
        rows.push(
            Checkbox::new(SharedString::from(format!("model-table-{oid}")))
                .label(graph.qualified_name(oid))
                .checked(!state.pruned.contains(&oid))
                .disabled(oid == graph.seed)
                .on_click(move |checked, window, cx| {
                    let checked = *checked;
                    update(&weak, window, cx, |form| {
                        if checked {
                            form.pruned.remove(&oid);
                        } else {
                            form.pruned.insert(oid);
                        }
                    });
                })
                .into_any_element(),
        );
    }
    if rows.len() == 2 {
        rows.push(note("No foreign keys lead anywhere from here.".into()).into_any_element());
    }
    list.child(v_flex().gap_1().children(rows))
}

/// Apply `change` to the form and redraw the dialog.
fn update(
    form: &WeakEntity<ModelForm>,
    window: &mut Window,
    cx: &mut App,
    change: impl FnOnce(&mut ModelForm),
) {
    form.update(cx, |form, cx| {
        change(form);
        cx.notify();
    })
    .ok();
    window.refresh();
}
