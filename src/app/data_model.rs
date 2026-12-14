//! Data models: the tables a table's foreign keys connect it to, drawn in
//! the bottom panel's Model view or copied as a Mermaid `erDiagram` (see
//! [`crate::data_model`]). The quick paths take the tables one hop away;
//! the Data Model dialog loads the foreign-key graph once and lets the user
//! pick the direction, the depth and which tables to leave out first.

mod picker;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClipboardItem, Context, Entity,
    InteractiveElement as _, IntoElement as _, ParentElement as _, Pixels, SharedString,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    list::{List, ListEvent, ListState},
    radio::{Radio, RadioGroup},
    v_flex,
};

use crate::app::{BottomView, PgGuiApp};
use crate::data_model::layout::{self, Edge, Metrics, Rect, Tag, Viewport};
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
    /// The connection the model was read from, which growing it reads from
    /// too.
    pub(in crate::app) conn: String,
    /// The whole foreign-key graph, so a table's undrawn neighbours are
    /// known without a round trip.
    pub(in crate::app) graph: Graph,
    pub(in crate::app) model: DataModel,
    /// Per table, the neighbours the graph has that are not drawn — what its
    /// header's "+N" adds.
    pub(in crate::app) undrawn: Vec<Vec<u32>>,
    /// The sizes the layout was computed for, which the boxes are drawn at.
    pub(in crate::app) metrics: Metrics,
    /// Where the boxes are now and how the pane shows them. Behind a
    /// `RefCell` because the canvas's own mouse listeners move it, between
    /// frames, without going through the app.
    pub(in crate::app) view: Rc<RefCell<DiagramView>>,
}

/// The part of a [`Diagram`] the user changes by dragging and zooming.
pub(in crate::app) struct DiagramView {
    /// One per table, in diagram coordinates; starts as the layout's.
    pub(in crate::app) boxes: Vec<Rect>,
    /// Re-derived from `boxes` whenever one moves, like `tags`.
    pub(in crate::app) edges: Vec<Edge>,
    /// The link-only tables' tags beside the boxes that use them.
    pub(in crate::app) tags: Vec<Tag>,
    pub(in crate::app) viewport: Viewport,
    /// The pane's bounds in the window, as last drawn — what pointer
    /// positions are made relative to, and what Fit and the zoom buttons
    /// fit and zoom about.
    pub(in crate::app) pane: Bounds<Pixels>,
    /// Fit the diagram to the pane on the next frame that knows its size.
    pub(in crate::app) fit_pending: bool,
    pub(in crate::app) drag: Option<Drag>,
}

/// A left-button press in progress on the pane.
#[derive(Clone, Copy)]
pub(in crate::app) enum Drag {
    /// On the background or a tag: moves the viewport. A press on a tag
    /// (`tag`, its index) that never moved is a click, which opens the
    /// link-only table's definition.
    Pan {
        start: (f32, f32),
        pan: (f32, f32),
        tag: Option<usize>,
    },
    /// On a table: moves its box. A press on the header that never moved is
    /// a click, which opens the table's definition or, on its "+N", adds
    /// its undrawn neighbours.
    Table {
        ix: usize,
        hit: Hit,
        start: (f32, f32),
        origin: (f32, f32),
        moved: bool,
    },
}

/// What a press that never moved clicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Click {
    /// Table `ix`'s header (or its "+N", `Hit::Expand`).
    Table(usize, Hit),
    /// The tag of link-only table `oid`.
    Link(u32),
}

/// Which part of a table's box the pointer is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Hit {
    /// The header's "+N".
    Expand,
    /// The rest of the header.
    Header,
    Body,
}

/// How far the pointer may travel, in pixels, before a press is a drag.
const CLICK_SLOP: f32 = 3.;

impl Diagram {
    fn new(label: String, conn: String, graph: Graph, model: DataModel, metrics: Metrics) -> Self {
        let layout = layout::layout(&model, &metrics);
        Self::with_boxes(
            label,
            conn,
            graph,
            model,
            metrics,
            layout.boxes,
            Viewport::default(),
            true,
        )
    }

    #[allow(clippy::too_many_arguments)] // the parts of a diagram, all needed
    fn with_boxes(
        label: String,
        conn: String,
        graph: Graph,
        model: DataModel,
        metrics: Metrics,
        boxes: Vec<Rect>,
        viewport: Viewport,
        fit_pending: bool,
    ) -> Self {
        let drawn: HashSet<u32> = model
            .tables
            .iter()
            .map(|t| t.oid)
            .chain(model.links.iter().map(|l| l.oid))
            .collect();
        let undrawn = model
            .tables
            .iter()
            .map(|t| {
                graph
                    .neighbours(t.oid)
                    .into_iter()
                    .filter(|oid| !drawn.contains(oid))
                    .collect()
            })
            .collect();
        let edges = layout::edges(&model, &boxes, &metrics);
        let tags = layout::tags(&model, &boxes, &metrics);
        Self {
            label,
            conn,
            graph,
            model,
            undrawn,
            metrics,
            view: Rc::new(RefCell::new(DiagramView {
                boxes,
                edges,
                tags,
                viewport,
                pane: Bounds::default(),
                fit_pending,
                drag: None,
            })),
        }
    }

    /// This diagram with `model` — a superset of its own — drawn instead:
    /// the tables already drawn stay where they are, and the new ones go
    /// beside table `anchor`, to its left when it references them and to
    /// its right when they reference it, like the first layout — or, with
    /// no anchor (a table joined to nothing drawn), right of everything.
    pub(in crate::app) fn grown(&self, model: DataModel, anchor: Option<usize>) -> Self {
        let view = self.view.borrow();
        let anchor = anchor.map(|ix| (self.model.tables[ix].oid, view.boxes[ix]));
        let mut boxes: Vec<Option<Rect>> = model
            .tables
            .iter()
            .map(|t| {
                self.model
                    .tables
                    .iter()
                    .position(|old| old.oid == t.oid)
                    .map(|old| view.boxes[old])
            })
            .collect();
        for (ix, table) in model.tables.iter().enumerate() {
            if boxes[ix].is_some() {
                continue;
            }
            let occupied: Vec<Rect> = boxes.iter().flatten().copied().collect();
            let dimensions = layout::box_size(table, &self.metrics);
            let gap = self.metrics.box_gap;
            boxes[ix] = Some(match anchor {
                Some((anchor_oid, anchor_box)) => {
                    let side = if self.graph.references(anchor_oid, table.oid) {
                        layout::Side::Left
                    } else {
                        layout::Side::Right
                    };
                    layout::place_beside(anchor_box, side, dimensions, &occupied, gap)
                }
                None => layout::place_apart(dimensions, &occupied, gap),
            });
        }
        let grown = Self::with_boxes(
            self.label.clone(),
            self.conn.clone(),
            self.graph.clone(),
            model,
            self.metrics,
            boxes.into_iter().flatten().collect(),
            view.viewport,
            false,
        );
        // The pane is the same one; keeping its bounds lets `reveal` pan
        // before the next frame has measured it again.
        grown.view.borrow_mut().pane = view.pane;
        grown
    }

    /// The drawn table a new table `oid` goes beside: the first one a
    /// foreign key joins it to, either way. `None` when it joins none.
    pub(in crate::app) fn anchor_for(&self, oid: u32) -> Option<usize> {
        self.model
            .tables
            .iter()
            .position(|t| self.graph.neighbours(t.oid).contains(&oid))
    }

    /// Pan, keeping the zoom, until table `oid`'s box is in view.
    pub(in crate::app) fn reveal(&self, oid: u32) {
        let Some(ix) = self.model.tables.iter().position(|t| t.oid == oid) else {
            return;
        };
        let mut view = self.view.borrow_mut();
        let pane = (
            f32::from(view.pane.size.width),
            f32::from(view.pane.size.height),
        );
        let area = view.boxes[ix];
        view.viewport.reveal(area, pane, self.metrics.box_gap);
    }

    /// The table whose box is under the pane point `at`, topmost first, and
    /// which part of it.
    pub(in crate::app) fn table_at(&self, at: (f32, f32)) -> Option<(usize, Hit)> {
        let view = self.view.borrow();
        let (x, y) = view.viewport.to_diagram(at);
        let (ix, b) = view
            .boxes
            .iter()
            .enumerate()
            .rev()
            .find(|(_, b)| x >= b.x && x <= b.x + b.w && y >= b.y && y <= b.y + b.h)?;
        let hit = if y - b.y > self.metrics.header_height {
            Hit::Body
        } else if !self.undrawn[ix].is_empty() && x >= b.x + b.w - self.expand_width() {
            Hit::Expand
        } else {
            Hit::Header
        };
        Some((ix, hit))
    }

    /// The width of a header's "+N", padding included, in diagram units.
    pub(in crate::app) fn expand_width(&self) -> f32 {
        f32::from(u8::try_from(layout::EXPAND_CHARS).unwrap_or(u8::MAX)) * self.metrics.char_width
            + self.metrics.padding
    }

    /// The tag under the pane point `at`.
    pub(in crate::app) fn tag_at(&self, at: (f32, f32)) -> Option<usize> {
        let view = self.view.borrow();
        let (x, y) = view.viewport.to_diagram(at);
        view.tags.iter().position(|tag| {
            let r = tag.rect;
            x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h
        })
    }

    /// A left-button press at the pane point `at`.
    pub(in crate::app) fn press(&self, at: (f32, f32)) {
        let hit = self.table_at(at);
        let tag = hit.is_none().then(|| self.tag_at(at)).flatten();
        let mut view = self.view.borrow_mut();
        view.drag = Some(match hit {
            Some((ix, hit)) => Drag::Table {
                ix,
                hit,
                start: at,
                origin: (view.boxes[ix].x, view.boxes[ix].y),
                moved: false,
            },
            None => Drag::Pan {
                start: at,
                pan: view.viewport.pan,
                tag,
            },
        });
    }

    /// The pointer moved to `at` with the button down; whether anything
    /// moved.
    pub(in crate::app) fn drag_to(&self, at: (f32, f32)) -> bool {
        let mut view = self.view.borrow_mut();
        let Some(drag) = view.drag else {
            return false;
        };
        match drag {
            Drag::Pan { start, pan, .. } => {
                view.viewport.pan = (pan.0 + at.0 - start.0, pan.1 + at.1 - start.1);
            }
            Drag::Table {
                ix,
                hit,
                start,
                origin,
                moved,
            } => {
                let (dx, dy) = (at.0 - start.0, at.1 - start.1);
                if !moved && dx.abs() <= CLICK_SLOP && dy.abs() <= CLICK_SLOP {
                    return false;
                }
                let zoom = view.viewport.zoom;
                view.boxes[ix].x = origin.0 + dx / zoom;
                view.boxes[ix].y = origin.1 + dy / zoom;
                view.edges = layout::edges(&self.model, &view.boxes, &self.metrics);
                view.tags = layout::tags(&self.model, &view.boxes, &self.metrics);
                view.drag = Some(Drag::Table {
                    ix,
                    hit,
                    start,
                    origin,
                    moved: true,
                });
            }
        }
        true
    }

    /// The button came up: what was clicked, if it was a click rather than
    /// a drag.
    pub(in crate::app) fn release(&self) -> Option<Click> {
        let mut view = self.view.borrow_mut();
        match view.drag.take()? {
            Drag::Table {
                ix,
                hit: hit @ (Hit::Header | Hit::Expand),
                moved: false,
                ..
            } => Some(Click::Table(ix, hit)),
            Drag::Pan {
                pan,
                tag: Some(tag),
                ..
            } => {
                let now = view.viewport.pan;
                let still =
                    (now.0 - pan.0).abs() <= CLICK_SLOP && (now.1 - pan.1).abs() <= CLICK_SLOP;
                still.then(|| Click::Link(view.tags[tag].oid))
            }
            _ => None,
        }
    }

    pub(in crate::app) fn pan_by(&self, (dx, dy): (f32, f32)) {
        let mut view = self.view.borrow_mut();
        view.viewport.pan = (view.viewport.pan.0 + dx, view.viewport.pan.1 + dy);
    }

    /// Zoom by `factor` about the pane point `at`, or about the pane's
    /// centre.
    pub(in crate::app) fn zoom(&self, at: Option<(f32, f32)>, factor: f32) {
        let mut view = self.view.borrow_mut();
        let size = view.pane.size;
        let at = at.unwrap_or((f32::from(size.width) / 2., f32::from(size.height) / 2.));
        view.viewport.zoom_at(at, factor);
    }

    /// Show the whole diagram, centred, on the next frame.
    pub(in crate::app) fn fit(&self) {
        self.view.borrow_mut().fit_pending = true;
    }

    /// Put every box back where the layout put it, and fit.
    pub(in crate::app) fn reset_layout(&self) {
        let layout = layout::layout(&self.model, &self.metrics);
        let mut view = self.view.borrow_mut();
        view.tags = layout::tags(&self.model, &layout.boxes, &self.metrics);
        view.boxes = layout.boxes;
        view.edges = layout.edges;
        view.fit_pending = true;
    }

    /// Apply a pending fit for a pane of `pane` bounds; whether the viewport
    /// changed (so the frame drawn with the old one needs redrawing).
    pub(in crate::app) fn settle(&self, pane: Bounds<Pixels>) -> bool {
        let mut view = self.view.borrow_mut();
        view.pane = pane;
        let size = (f32::from(pane.size.width), f32::from(pane.size.height));
        if !view.fit_pending || size.0 <= 0. || size.1 <= 0. {
            return false;
        }
        view.fit_pending = false;
        let mut covered = view.boxes.clone();
        covered.extend(view.tags.iter().map(|tag| tag.rect));
        let extent = layout::extent(&covered, self.metrics.padding);
        let fitted = Viewport::fit(extent, size);
        let changed = fitted != view.viewport;
        view.viewport = fitted;
        changed
    }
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
    /// Link-only tables (classifiers and the like): included, but not walked
    /// through either, and drawn as a tag beside each table that uses them
    /// rather than as one table joining them all.
    links: HashSet<u32>,
}

impl ModelForm {
    /// The tables the walk does not go through: the unticked and the
    /// link-only ones.
    fn stops(&self) -> HashSet<u32> {
        self.pruned.union(&self.links).copied().collect()
    }

    /// The ticked tables, the seed first, and which of them are link-only.
    fn chosen(&self) -> (Vec<u32>, HashSet<u32>) {
        let Some(Ok(graph)) = &self.graph else {
            return (Vec::new(), HashSet::new());
        };
        let oids: Vec<u32> = graph
            .reach(self.direction, self.depth, &self.stops())
            .iter()
            .map(|reached| reached.oid)
            .filter(|oid| !self.pruned.contains(oid))
            .collect();
        let links = oids
            .iter()
            .copied()
            .filter(|oid| self.links.contains(oid))
            .collect();
        (oids, links)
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
            links: HashSet::new(),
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
                    let (graph, conn) = (graph.clone(), state.conn.clone());
                    let (oids, links) = state.chosen();
                    let label = label.clone();
                    app.update(cx, |this, cx| {
                        let load_conn = conn.clone();
                        this.deliver_model(label, output, conn, cx, move || {
                            let mut catalog = db::Catalog::connect(&load_conn)?;
                            let model = graph.model(&mut catalog, &oids, &links)?;
                            Ok((graph, model))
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
                             the tables reached only through it. Mark a classifier or other \
                             lookup table “link only” to show it as a tag beside each table \
                             that uses it, rather than as one table joining them all.",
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
        load: impl FnOnce() -> Result<(Graph, DataModel), String> + Send + 'static,
    ) {
        self.set_status(format!("Reading the data model of {label}…"), cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { load() }).await;
            this.update(cx, |this, cx| {
                let (graph, model) = match result {
                    Ok(loaded) => loaded,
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
                        this.show_diagram(label, conn, graph, model, cx);
                        this.set_status(status, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Lay `model` out and show it in the active tab's Model view.
    fn show_diagram(
        &mut self,
        label: String,
        conn: String,
        graph: Graph,
        model: DataModel,
        cx: &mut Context<Self>,
    ) {
        let metrics = diagram_metrics(cx);
        let active = self.active_tab;
        let Some(tab) = self.tabs.get_mut(active) else {
            return;
        };
        let diagram = Diagram::new(label, conn, graph, model, metrics);
        tab.result.model = Some(Rc::new(diagram));
        self.reveal_bottom_view(BottomView::Model, cx);
        cx.notify();
    }

    /// Add table `ix`'s undrawn neighbours to `diagram`: read their columns
    /// from the diagram's connection, then swap the grown diagram in for
    /// the old one wherever it still is (the tab may have moved on, or been
    /// parked with its connection, meanwhile).
    pub(in crate::app) fn expand_diagram(
        &mut self,
        diagram: &Rc<Diagram>,
        ix: usize,
        cx: &mut Context<Self>,
    ) {
        let added = diagram.undrawn[ix].len();
        if added == 0 {
            return;
        }
        let name = qualified_table(diagram, ix);
        let oids: Vec<u32> = diagram
            .model
            .tables
            .iter()
            .map(|t| t.oid)
            .chain(diagram.model.links.iter().map(|l| l.oid))
            .chain(diagram.undrawn[ix].iter().copied())
            .collect();
        let (graph, conn) = (diagram.graph.clone(), diagram.conn.clone());
        let links: HashSet<u32> = diagram.model.links.iter().map(|l| l.oid).collect();
        let old = diagram.clone();
        let tables = if added == 1 { "table" } else { "tables" };
        self.set_status(format!("Adding {added} {tables} beside {name}…"), cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut catalog = db::Catalog::connect(&conn)?;
                    graph.model(&mut catalog, &oids, &links)
                })
                .await;
            this.update(cx, |this, cx| {
                let model = match result {
                    Ok(model) => model,
                    Err(err) => {
                        this.set_status(format!("Data model failed: {err}"), cx);
                        return;
                    }
                };
                if this.swap_diagram(&old, old.grown(model, Some(ix))) {
                    this.set_status(format!("Added {added} {tables} beside {name}"), cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Put `grown` in place of `old` wherever `old` still is — the tab may
    /// have moved on, or been parked with its connection, while `grown`
    /// was read. Whether it was found.
    fn swap_diagram(&mut self, old: &Rc<Diagram>, grown: Diagram) -> bool {
        let slot = self
            .tabs
            .iter_mut()
            .chain(self.workspaces.values_mut().flat_map(|w| w.tabs.iter_mut()))
            .filter_map(|tab| tab.result.model.as_mut())
            .find(|model| Rc::ptr_eq(model, old));
        match slot {
            Some(slot) => {
                *slot = Rc::new(grown);
                true
            }
            None => false,
        }
    }

    /// Whether the active tab holds a drawing read from the connection the
    /// window is on — what Add to Data Model in the browser needs.
    pub(in crate::app) fn has_active_diagram(&self) -> bool {
        self.tabs
            .get(self.active_tab)
            .and_then(|tab| tab.result.model.as_ref())
            .is_some_and(|diagram| diagram.conn == self.config.connection_string)
    }

    /// The drawing in the active tab, if it was read from the connection
    /// the window is on — the one whose tables the browser lists and the
    /// table picker offers. Otherwise reports why there is none.
    pub(in crate::app) fn active_diagram(&mut self, cx: &mut Context<Self>) -> Option<Rc<Diagram>> {
        let diagram = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| tab.result.model.clone());
        match diagram {
            None => {
                self.set_status("No data model in this tab — draw one first", cx);
                None
            }
            Some(diagram) if diagram.conn != self.config.connection_string => {
                self.set_status(
                    "The data model in this tab was read from another connection",
                    cx,
                );
                None
            }
            Some(diagram) => Some(diagram),
        }
    }

    /// Add table `schema.table` to the active tab's drawing: beside a drawn
    /// table a foreign key joins it to, else right of everything, panned
    /// into view. A link-only table becomes a box of its own.
    pub(in crate::app) fn add_to_diagram(
        &mut self,
        schema: String,
        table: String,
        cx: &mut Context<Self>,
    ) {
        let Some(old) = self.active_diagram(cx) else {
            return;
        };
        let name = format!("{schema}.{table}");
        self.reveal_bottom_view(BottomView::Model, cx);
        if let Some(drawn) = old
            .model
            .tables
            .iter()
            .find(|t| t.schema == schema && t.name == table)
        {
            old.reveal(drawn.oid);
            self.set_status(format!("{name} is already drawn"), cx);
            cx.notify();
            return;
        }
        let drawn: Vec<u32> = old
            .model
            .tables
            .iter()
            .map(|t| t.oid)
            .chain(old.model.links.iter().map(|l| l.oid))
            .collect();
        let links: HashSet<u32> = old.model.links.iter().map(|l| l.oid).collect();
        let (graph, conn) = (old.graph.clone(), old.conn.clone());
        self.set_status(format!("Adding {name}…"), cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut catalog = db::Catalog::connect(&conn)?;
                    let oid = data_model::find_table(&mut catalog, &schema, &table)?;
                    let mut oids = drawn;
                    if !oids.contains(&oid) {
                        oids.push(oid);
                    }
                    let mut links = links;
                    let was_link = links.remove(&oid);
                    let model = graph.model(&mut catalog, &oids, &links)?;
                    Ok::<_, String>((oid, was_link, model))
                })
                .await;
            this.update(cx, |this, cx| {
                let (oid, was_link, model) = match result {
                    Ok(loaded) => loaded,
                    Err(err) => {
                        this.set_status(format!("Adding {name} failed: {err}"), cx);
                        return;
                    }
                };
                let anchor = old.anchor_for(oid);
                let grown = old.grown(model, anchor);
                grown.reveal(oid);
                if this.swap_diagram(&old, grown) {
                    let place = match anchor {
                        Some(ix) => format!(" beside {}", qualified_table(&old, ix)),
                        None => " (no foreign key joins it to the drawing)".into(),
                    };
                    let what = if was_link { "Drew link-only" } else { "Added" };
                    this.set_status(format!("{what} {name}{place}"), cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The Model view's "Add table…": read the connection's tables, then
    /// offer them in a searchable list, those joined to the drawing first;
    /// picking one adds it (`add_to_diagram`).
    pub(in crate::app) fn show_table_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let Some(diagram) = self.active_diagram(cx) else {
            return;
        };
        let mut joined: HashMap<u32, usize> = HashMap::new();
        for oid in diagram.undrawn.iter().flatten() {
            *joined.entry(*oid).or_default() += 1;
        }
        let drawn = picker::Drawn {
            tables: diagram.model.tables.iter().map(|t| t.oid).collect(),
            links: diagram.model.links.iter().map(|l| l.oid).collect(),
            joined,
        };
        let conn = diagram.conn.clone();
        self.set_status("Reading the tables…", cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut catalog = db::Catalog::connect(&conn)?;
                    data_model::list_tables(&mut catalog)
                })
                .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(tables) => {
                    this.set_status("", cx);
                    Self::open_table_picker(picker::sections(tables, &drawn), window, cx);
                }
                Err(err) => this.set_status(format!("Reading the tables failed: {err}"), cx),
            })
            .ok();
        })
        .detach();
    }

    fn open_table_picker(
        sections: Vec<(SharedString, Vec<picker::Candidate>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let app = cx.weak_entity();
        let list = cx.new(|cx| {
            let delegate = picker::TablePicker::new(sections, move |pick, window, cx| {
                window.close_dialog(cx);
                let (schema, table) = (pick.schema.clone(), pick.name.clone());
                app.update(cx, |this, cx| this.add_to_diagram(schema, table, cx))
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
            dialog.title("Add Table to Data Model").w(px(520.)).child(
                div()
                    .h(px(400.))
                    .child(List::new(&list_in_dialog).search_placeholder("Search tables…")),
            )
        });
        list.update(cx, |state, cx| state.focus(window, cx));
    }

    /// Save `diagram`, as it is arranged now, to an SVG file the user picks.
    pub(in crate::app) fn export_diagram_svg(
        &mut self,
        diagram: &Diagram,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = {
            let view = diagram.view.borrow();
            data_model::svg::svg(
                &diagram.model,
                &view.boxes,
                &view.edges,
                &view.tags,
                &diagram.metrics,
            )
        };
        let seed = diagram
            .model
            .tables
            .first()
            .map_or("data-model", |t| t.name.as_str());
        let rx = cx.prompt_for_new_path(&self.start_dir(), Some(&format!("{seed}.svg")));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else { return };
            let written = path.clone();
            let result = cx
                .background_spawn(async move { std::fs::write(&written, text) })
                .await;
            this.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.set_status(format!("Saved the data model to {}", path.display()), cx);
                }
                Err(err) => this.set_status(format!("Save failed: {err}"), cx),
            })
            .ok();
        })
        .detach();
    }
}

/// `schema.name` of table `ix` of `diagram`.
fn qualified_table(diagram: &Diagram, ix: usize) -> String {
    let table = &diagram.model.tables[ix];
    format!("{}.{}", table.schema, table.name)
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
    for reached in graph.reach(state.direction, state.depth, &state.stops()) {
        if last_hops != Some(reached.hops) {
            last_hops = Some(reached.hops);
            let group = match reached.hops {
                0 => "Selected table".to_string(),
                1 => "1 hop".to_string(),
                n => format!("{n} hops"),
            };
            rows.push(note(group).pt_1().into_any_element());
        }
        rows.push(table_row(form, state, graph, reached.oid, cx));
    }
    if rows.len() == 2 {
        rows.push(note("No foreign keys lead anywhere from here.".into()).into_any_element());
    }
    list.child(v_flex().gap_1().children(rows))
}

/// One reached table: whether it is in the model, whether it is link-only,
/// and how many tables it is joined to — a classifier is joined to many,
/// which is what marking it link-only is for.
fn table_row(
    form: &Entity<ModelForm>,
    state: &ModelForm,
    graph: &Graph,
    oid: u32,
    cx: &App,
) -> AnyElement {
    let included = !state.pruned.contains(&oid);
    let seed = oid == graph.seed;
    let joined = graph.neighbours(oid).len();
    let (include, link) = (form.downgrade(), form.downgrade());
    h_flex()
        .gap_2()
        .items_center()
        .child(
            Checkbox::new(SharedString::from(format!("model-table-{oid}")))
                .label(graph.qualified_name(oid))
                .checked(included)
                .disabled(seed)
                .on_click(move |checked, window, cx| {
                    let checked = *checked;
                    update(&include, window, cx, |form| {
                        if checked {
                            form.pruned.remove(&oid);
                        } else {
                            form.pruned.insert(oid);
                        }
                    });
                }),
        )
        .child(
            div()
                .flex_1()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(if joined == 1 {
                    "1 link".to_string()
                } else {
                    format!("{joined} links")
                }),
        )
        .children((!seed).then(|| {
            Checkbox::new(SharedString::from(format!("model-link-{oid}")))
                .label("link only")
                .checked(state.links.contains(&oid))
                .disabled(!included)
                .on_click(move |checked, window, cx| {
                    let checked = *checked;
                    update(&link, window, cx, |form| {
                        if checked {
                            form.links.insert(oid);
                        } else {
                            form.links.remove(&oid);
                        }
                    });
                })
        }))
        .into_any_element()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_model::{Column, Table};

    const METRICS: Metrics = Metrics {
        char_width: 8.,
        row_height: 20.,
        header_height: 24.,
        padding: 10.,
        layer_gap: 60.,
        box_gap: 16.,
        min_width: 100.,
    };

    /// One table, `t (id)`, at the layout's (10, 10), shown 1:1.
    fn diagram() -> Diagram {
        let model = DataModel {
            links: Vec::new(),
            tables: vec![Table {
                oid: 1,
                schema: "app".into(),
                name: "t".into(),
                columns: vec![Column {
                    attnum: 1,
                    name: "id".into(),
                    data_type: "integer".into(),
                    not_null: true,
                    primary: true,
                }],
            }],
            foreign_keys: Vec::new(),
        };
        let graph = Graph::from_keys(1, Vec::new());
        Diagram::new("app.t".into(), String::new(), graph, model, METRICS)
    }

    fn origin(diagram: &Diagram) -> (f32, f32) {
        let b = diagram.view.borrow().boxes[0];
        (b.x, b.y)
    }

    #[test]
    fn a_still_press_on_a_header_is_a_click() {
        let diagram = diagram();
        diagram.press((20., 20.));
        assert!(!diagram.drag_to((22., 21.)));
        assert_eq!(diagram.release(), Some(Click::Table(0, Hit::Header)));
        assert_eq!(origin(&diagram), (10., 10.));
        // Below the header it is not.
        diagram.press((20., 40.));
        assert_eq!(diagram.release(), None);
    }

    #[test]
    fn dragging_a_table_moves_its_box_in_diagram_units() {
        let diagram = diagram();
        diagram.view.borrow_mut().viewport.zoom = 2.;
        diagram.press((30., 30.));
        assert!(diagram.drag_to((50., 70.)));
        assert_eq!(origin(&diagram), (20., 30.));
        // A drag that started on the header is not a click.
        assert_eq!(diagram.release(), None);
    }

    #[test]
    fn dragging_the_background_pans() {
        let diagram = diagram();
        diagram.press((500., 500.));
        assert!(diagram.drag_to((480., 530.)));
        assert_eq!(diagram.release(), None);
        assert_eq!(diagram.view.borrow().viewport.pan, (-20., 30.));
        assert_eq!(origin(&diagram), (10., 10.));
    }

    fn table(oid: u32, name: &str) -> Table {
        Table {
            oid,
            schema: "app".into(),
            name: name.into(),
            columns: vec![Column {
                attnum: 1,
                name: "id".into(),
                data_type: "integer".into(),
                not_null: true,
                primary: true,
            }],
        }
    }

    fn fk(child: u32, parent: u32) -> crate::data_model::ForeignKey {
        crate::data_model::ForeignKey {
            name: format!("fk_{child}_{parent}"),
            child,
            child_columns: vec![1],
            parent,
            parent_columns: vec![1],
            unique: false,
        }
    }

    #[test]
    fn growing_keeps_drawn_boxes_and_puts_parents_left_children_right() {
        // orders (2) is drawn alone; it references customers (1) and
        // order_events (3) references it.
        let keys = vec![fk(2, 1), fk(3, 2)];
        let model = DataModel {
            links: Vec::new(),
            tables: vec![table(2, "orders")],
            foreign_keys: Vec::new(),
        };
        let diagram = Diagram::new(
            "app.orders".into(),
            String::new(),
            Graph::from_keys(2, keys.clone()),
            model,
            METRICS,
        );
        assert_eq!(diagram.undrawn, vec![vec![1, 3]]);
        diagram.view.borrow_mut().boxes[0].x = 300.;
        let anchor = diagram.view.borrow().boxes[0];

        let grown = diagram.grown(
            DataModel {
                links: Vec::new(),
                tables: vec![
                    table(2, "orders"),
                    table(1, "customers"),
                    table(3, "events"),
                ],
                foreign_keys: keys,
            },
            Some(0),
        );
        let view = grown.view.borrow();
        assert_eq!(view.boxes[0], anchor);
        assert!(view.boxes[1].x + view.boxes[1].w < anchor.x);
        assert!(view.boxes[2].x > anchor.x + anchor.w);
        assert_eq!(view.edges.len(), 2);
        assert_eq!(grown.undrawn, vec![Vec::<u32>::new(); 3]);
        assert!(!view.fit_pending);
    }

    #[test]
    fn a_link_only_table_is_chosen_but_not_walked_through() {
        // customers (1) is a classifier: orders (2) and invoices (4) both
        // reference it.
        let form = ModelForm {
            conn: String::new(),
            graph: Some(Ok(Graph::from_keys(2, vec![fk(2, 1), fk(4, 1)]))),
            direction: Direction::Both,
            depth: 5,
            pruned: HashSet::new(),
            links: HashSet::from([1]),
        };
        let (oids, links) = form.chosen();
        assert_eq!(oids, vec![2, 1]);
        assert_eq!(links, HashSet::from([1]));
    }

    #[test]
    fn a_still_press_on_a_tag_opens_its_table() {
        let mut model = DataModel {
            tables: vec![table(2, "orders")],
            ..DataModel::default()
        };
        model.links.push(crate::data_model::LinkTable {
            oid: 1,
            schema: "app".into(),
            name: "customers".into(),
        });
        model.foreign_keys.push(fk(2, 1));
        let diagram = Diagram::new(
            "app.orders".into(),
            String::new(),
            Graph::from_keys(2, model.foreign_keys.clone()),
            model,
            METRICS,
        );
        assert_eq!(diagram.undrawn, vec![Vec::<u32>::new()]);
        let tag = diagram.view.borrow().tags[0].rect;
        let at = (tag.x + 2., tag.y + 2.);
        assert_eq!(diagram.tag_at(at), Some(0));
        diagram.press(at);
        assert_eq!(diagram.release(), Some(Click::Link(1)));
        // A press there that pans is not a click.
        diagram.press(at);
        assert!(diagram.drag_to((at.0 + 40., at.1)));
        assert_eq!(diagram.release(), None);
    }

    #[test]
    fn a_pending_fit_settles_once_the_pane_has_a_size() {
        let diagram = diagram();
        assert!(!diagram.settle(Bounds::default()));
        let pane = Bounds::new(gpui::point(px(0.), px(0.)), gpui::size(px(400.), px(300.)));
        assert!(diagram.settle(pane));
        assert!(!diagram.view.borrow().fit_pending);
        assert!(!diagram.settle(pane));
    }

    #[test]
    fn an_unjoined_table_goes_right_of_the_drawing_and_is_revealed() {
        // orders (2) → customers (1); audit (7) is joined to neither.
        let keys = vec![fk(2, 1)];
        let model = DataModel {
            links: Vec::new(),
            tables: vec![table(2, "orders"), table(1, "customers")],
            foreign_keys: keys.clone(),
        };
        let diagram = Diagram::new(
            "app.orders".into(),
            String::new(),
            Graph::from_keys(2, keys.clone()),
            model,
            METRICS,
        );
        assert_eq!(diagram.anchor_for(7), None);
        assert_eq!(diagram.anchor_for(1), Some(0));
        let pane = Bounds::new(gpui::point(px(0.), px(0.)), gpui::size(px(200.), px(300.)));
        diagram.settle(pane);
        let before = diagram.view.borrow().boxes.clone();

        let grown = diagram.grown(
            DataModel {
                links: Vec::new(),
                tables: vec![table(2, "orders"), table(1, "customers"), table(7, "audit")],
                foreign_keys: keys,
            },
            None,
        );
        grown.reveal(7);
        let view = grown.view.borrow();
        assert_eq!(view.boxes[..2], before[..]);
        let right = before.iter().map(|b| b.x + b.w).fold(f32::MIN, f32::max);
        let top = before.iter().map(|b| b.y).fold(f32::MAX, f32::min);
        assert!(view.boxes[2].x > right);
        assert!((view.boxes[2].y - top).abs() < f32::EPSILON);
        // Panned so the new box ends inside the 200px-wide pane.
        let (right_edge, _) = view
            .viewport
            .to_screen((view.boxes[2].x + view.boxes[2].w, 0.));
        assert!(right_edge <= 200.);
        assert!(grown.undrawn.iter().all(Vec::is_empty));
    }
}
