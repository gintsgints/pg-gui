//! The Model view: the active tab's last drawn data model. The geometry is
//! all [`crate::data_model::layout`]'s; this paints it — the foreign-key
//! lines on a canvas underneath, the tables as boxes over it — in a pane
//! that scrolls both ways, since a model is rarely the pane's shape.

use std::rc::Rc;

use gpui::{
    AnyElement, Context, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    PathBuilder, Pixels, Point, StatefulInteractiveElement as _, Styled as _, Window, canvas, div,
    point, px,
};
use gpui_component::{ActiveTheme as _, Sizable as _, button::Button, h_flex, v_flex};

use crate::app::data_model::Diagram;
use crate::app::{BottomView, PgGuiApp};
use crate::data_model::layout::{Edge, Rect, Side};
use crate::data_model::{Table, mermaid};
use crate::db_tree::NodeKind;

/// Length of a line's end markers (the crow's foot and the bar), in pixels.
const MARKER: f32 = 10.;

impl PgGuiApp {
    pub(in crate::app) fn render_model_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(diagram) = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| tab.result.model.clone())
        else {
            return v_flex()
                .size_full()
                .p_2()
                .gap_1()
                .child(div().flex_1().text_color(cx.theme().muted_foreground).child(
                    "No data model yet — right-click a table in the database panel and pick \
                     Draw Data Model or Data Model….",
                ))
                .child(self.render_model_footer(None, cx))
                .into_any_element();
        };

        let tables = diagram.model.tables.len();
        let keys = diagram.model.foreign_keys.len();
        let header = format!(
            "Data model of {} — {tables} table(s), {keys} foreign key(s) · click a table's name \
             to open its definition",
            diagram.label,
        );
        v_flex()
            .size_full()
            .p_2()
            .gap_1()
            .child(div().text_color(cx.theme().muted_foreground).child(header))
            .child(
                div()
                    .id("model-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_scroll()
                    .child(Self::render_diagram(&diagram, cx)),
            )
            .child(self.render_model_footer(Some(&diagram), cx))
            .into_any_element()
    }

    /// The diagram at its full size: the lines' canvas, then a box per table
    /// placed where the layout put it.
    fn render_diagram(diagram: &Rc<Diagram>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let line = cx.theme().muted_foreground;
        let edges = diagram.clone();
        div()
            .relative()
            .w(px(diagram.layout.width))
            .h(px(diagram.layout.height))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        for edge in &edges.layout.edges {
                            paint_edge(edge, bounds.origin, line, window);
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .children(
                diagram
                    .model
                    .tables
                    .iter()
                    .zip(&diagram.layout.boxes)
                    .enumerate()
                    .map(|(ix, (table, rect))| {
                        Self::render_table_box(diagram, ix, table, *rect, cx)
                    }),
            )
    }

    /// One table: a header with its name (which opens its definition), then
    /// a row per column — name, type, and its PK/FK markers.
    fn render_table_box(
        diagram: &Diagram,
        ix: usize,
        table: &Table,
        rect: Rect,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let metrics = diagram.metrics;
        let seed = ix == 0;
        let referencing: Vec<i16> = diagram
            .model
            .foreign_keys
            .iter()
            .filter(|fk| fk.child == table.oid)
            .flat_map(|fk| fk.child_columns.iter().copied())
            .collect();
        let (schema, name) = (table.schema.clone(), table.name.clone());
        let header = h_flex()
            .id(("model-table", ix))
            .h(px(metrics.header_height))
            .px(px(metrics.padding))
            .items_center()
            .flex_none()
            .bg(if seed { theme.accent } else { theme.secondary })
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(|this| this.bg(theme.secondary_hover))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_object(NodeKind::TableDefinition, &schema, &name, &name, window, cx);
            }))
            .child(div().truncate().child(table.name.clone()));
        let rows = table.columns.iter().map(|column| {
            let marker = match (column.primary, referencing.contains(&column.attnum)) {
                (true, true) => "PK FK",
                (true, false) => "PK",
                (false, true) => "FK",
                (false, false) => "",
            };
            h_flex()
                .h(px(metrics.row_height))
                .px(px(metrics.padding))
                .gap(px(metrics.char_width))
                .items_center()
                .child(div().flex_1().truncate().child(column.name.clone()))
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(column.data_type.clone()),
                )
                .child(
                    div()
                        .w(px(metrics.char_width * 5.))
                        .flex_none()
                        .text_right()
                        .text_color(theme.primary)
                        .child(marker),
                )
        });
        v_flex()
            .absolute()
            .left(px(rect.x))
            .top(px(rect.y))
            .w(px(rect.w))
            .h(px(rect.h))
            .overflow_hidden()
            .rounded(theme.radius)
            .border_1()
            .border_color(if seed { theme.primary } else { theme.border })
            .bg(theme.background)
            .font_family(theme.mono_font_family.clone())
            .text_size(theme.mono_font_size)
            .child(header)
            .children(rows)
    }

    /// The Model view's bottom row: Copy as Mermaid once there is a model,
    /// then the switches to the other views.
    fn render_model_footer(
        &self,
        diagram: Option<&Rc<Diagram>>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        h_flex()
            .gap_2()
            .children(diagram.map(|diagram| {
                let diagram = diagram.clone();
                Button::new("model-copy-mermaid")
                    .outline()
                    .small()
                    .label("Copy as Mermaid")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(mermaid(
                            &diagram.model,
                        )));
                        this.set_status(
                            format!("Copied the data model of {} as Mermaid", diagram.label),
                            cx,
                        );
                    }))
            }))
            .child(div().flex_1())
            .children(self.plan_view_button(cx))
            .child(Self::bottom_view_button(
                BottomView::Data,
                "▦",
                "Show data",
                "model-view-data",
                cx,
            ))
            .child(Self::bottom_view_button(
                BottomView::Log,
                "☰",
                "Show log",
                "model-view-log",
                cx,
            ))
    }
}

/// One foreign key's line: a curve leaving the child box's referencing row
/// and entering the parent box's referenced row, each end heading straight
/// out of its side; a crow's foot at the child end when the parent can have
/// many children, a bar there otherwise, and a bar at the parent end.
fn paint_edge(edge: &Edge, origin: Point<Pixels>, color: Hsla, window: &mut Window) {
    let at = |(x, y): (f32, f32)| origin + point(px(x), px(y));
    let (from, to) = (edge.from, edge.to);
    let (out_from, out_to) = (edge.from_side.sign(), edge.to_side.sign());
    let reach = ((to.0 - from.0).abs() / 2.).max(40.);

    let mut curve = PathBuilder::stroke(px(1.5));
    curve.move_to(at(from));
    curve.cubic_bezier_to(
        at(to),
        at((from.0 + out_from * reach, from.1)),
        at((to.0 + out_to * reach, to.1)),
    );
    if let Ok(path) = curve.build() {
        window.paint_path(path, color);
    }

    let mut marks = PathBuilder::stroke(px(1.5));
    if edge.many {
        // Three prongs meeting a marker's length out from the box.
        let tip = (from.0 + out_from * MARKER, from.1);
        for dy in [-MARKER / 2., 0., MARKER / 2.] {
            marks.move_to(at(tip));
            marks.line_to(at((from.0, from.1 + dy)));
        }
    } else {
        bar(&mut marks, from, edge.from_side, at);
    }
    bar(&mut marks, to, edge.to_side, at);
    if let Ok(path) = marks.build() {
        window.paint_path(path, color);
    }
}

/// A short bar across the line, a little way out from the box at `end`.
fn bar(
    marks: &mut PathBuilder,
    end: (f32, f32),
    side: Side,
    at: impl Fn((f32, f32)) -> Point<Pixels>,
) {
    let x = end.0 + side.sign() * MARKER * 0.7;
    marks.move_to(at((x, end.1 - MARKER / 2.)));
    marks.line_to(at((x, end.1 + MARKER / 2.)));
}
