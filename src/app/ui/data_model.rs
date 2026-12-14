//! The Model view: the active tab's last drawn data model. The geometry is
//! [`crate::data_model::layout`]'s and the drag/zoom state the
//! [`Diagram`]'s; this paints them — the foreign-key lines on a canvas
//! underneath, the tables as boxes over it — and wires the pointer.
//!
//! The canvas does all the pointer handling, through window-level mouse
//! listeners behind its own hitbox (the way gpui-component's flame graph
//! does), and the boxes are plain, listener-free divs: a drag that starts on
//! a box has to keep tracking once the pointer outruns it, which an
//! element's own move listener (hitbox-bound) would not, and a click on a
//! header has to be told apart from a drag that starts there.

use std::rc::Rc;

use gpui::{
    AnyElement, App, Context, CursorStyle, Hitbox, HitboxBehavior, Hsla, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, PathBuilder, PinchEvent,
    Pixels, Point, ScrollEvent, Styled as _, WeakEntity, Window, canvas, div, point, px,
};
use gpui_component::{ActiveTheme as _, Sizable as _, button::Button, h_flex, v_flex};

use crate::app::data_model::{Click, Diagram, Drag, Hit};
use crate::app::{BottomView, PgGuiApp};
use crate::data_model::layout::{Edge, Rect, Viewport};
use crate::data_model::{Table, mermaid};
use crate::db_tree::NodeKind;

/// Zoom step of the footer's buttons.
const ZOOM_STEP: f32 = 1.25;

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
            "Data model of {} — {tables} table(s), {keys} foreign key(s) · drag to move a table \
             or the view, ⌘-scroll or pinch to zoom, click a table's name to open it",
            diagram.label,
        );
        v_flex()
            .size_full()
            .p_2()
            .gap_1()
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .truncate()
                    .child(header),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(Self::render_diagram_canvas(&diagram, cx))
                    .children(Self::render_table_boxes(&diagram, cx))
                    .children(Self::render_tags(&diagram, cx)),
            )
            .child(self.render_model_footer(Some(&diagram), cx))
            .into_any_element()
    }

    /// The canvas under the boxes: it fits a pending diagram to the pane
    /// once it knows the pane's size, paints the lines, and owns the pointer.
    fn render_diagram_canvas(diagram: &Rc<Diagram>, cx: &mut Context<Self>) -> impl IntoElement {
        let line = cx.theme().muted_foreground;
        let app = cx.weak_entity();
        let (settle, paint) = (diagram.clone(), diagram.clone());
        canvas(
            move |bounds, window, _| {
                if settle.settle(bounds) {
                    // This frame's boxes were placed with the old viewport.
                    window.refresh();
                }
                window.insert_hitbox(bounds, HitboxBehavior::Normal)
            },
            move |bounds, hitbox, window, _| {
                let viewport = paint.view.borrow().viewport;
                let view = paint.view.borrow();
                let tag_edges = view.tags.iter().map(|tag| &tag.edge);
                for edge in view.edges.iter().chain(tag_edges) {
                    paint_edge(edge, viewport, bounds.origin, line, window);
                }
                drop(view);
                set_cursor(&paint, &hitbox, bounds.origin, window);
                listen(&paint, &hitbox, bounds.origin, &app, window);
            },
        )
        .absolute()
        .size_full()
    }

    /// The link-only tables' tags: a dashed pill with the table's name,
    /// placed and scaled like the boxes.
    fn render_tags(diagram: &Diagram, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let view = diagram.view.borrow();
        let zoom = view.viewport.zoom;
        view.tags
            .iter()
            .map(|tag| {
                let (x, y) = view.viewport.to_screen((tag.rect.x, tag.rect.y));
                h_flex()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(tag.rect.w * zoom))
                    .h(px(tag.rect.h * zoom))
                    .justify_center()
                    .items_center()
                    .overflow_hidden()
                    .rounded(theme.radius)
                    .border_1()
                    .border_dashed()
                    .border_color(theme.muted_foreground)
                    .bg(theme.background)
                    .font_family(theme.mono_font_family.clone())
                    .text_size(theme.mono_font_size * zoom)
                    .text_color(theme.muted_foreground)
                    .child(tag.label.clone())
                    .into_any_element()
            })
            .collect()
    }

    /// A box per table, placed and scaled by the viewport.
    fn render_table_boxes(diagram: &Diagram, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let view = diagram.view.borrow();
        diagram
            .model
            .tables
            .iter()
            .zip(&view.boxes)
            .enumerate()
            .map(|(ix, (table, rect))| {
                Self::render_table_box(diagram, ix, table, *rect, view.viewport, cx)
                    .into_any_element()
            })
            .collect()
    }

    /// One table: a header with its name, then a row per column — name,
    /// type, and its PK/FK markers. Everything is scaled by the zoom, the
    /// font included, so the rows stay where the lines meet them.
    fn render_table_box(
        diagram: &Diagram,
        ix: usize,
        table: &Table,
        rect: Rect,
        viewport: Viewport,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let zoom = viewport.zoom;
        let scaled = |v: f32| px(v * zoom);
        let metrics = diagram.metrics;
        let seed = ix == 0;
        let referencing: Vec<i16> = diagram
            .model
            .foreign_keys
            .iter()
            .filter(|fk| fk.child == table.oid)
            .flat_map(|fk| fk.child_columns.iter().copied())
            .collect();
        let header = h_flex()
            .h(scaled(metrics.header_height))
            .px(scaled(metrics.padding))
            .items_center()
            .flex_none()
            .bg(if seed { theme.accent } else { theme.secondary })
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .child(div().flex_1().truncate().child(table.name.clone()))
            .children((!diagram.undrawn[ix].is_empty()).then(|| {
                div()
                    .flex_none()
                    .w(scaled(diagram.expand_width() - metrics.padding))
                    .text_right()
                    .text_color(theme.primary)
                    .child(format!("+{}", diagram.undrawn[ix].len()))
            }));
        let rows = table.columns.iter().map(|column| {
            let marker = match (column.primary, referencing.contains(&column.attnum)) {
                (true, true) => "PK FK",
                (true, false) => "PK",
                (false, true) => "FK",
                (false, false) => "",
            };
            h_flex()
                .h(scaled(metrics.row_height))
                .px(scaled(metrics.padding))
                .gap(scaled(metrics.char_width))
                .items_center()
                .overflow_hidden()
                .child(div().flex_1().truncate().child(column.name.clone()))
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(column.data_type.clone()),
                )
                .child(
                    div()
                        .w(scaled(metrics.char_width * 5.))
                        .flex_none()
                        .text_right()
                        .text_color(theme.primary)
                        .child(marker),
                )
        });
        let (x, y) = viewport.to_screen((rect.x, rect.y));
        v_flex()
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(scaled(rect.w))
            .h(scaled(rect.h))
            .overflow_hidden()
            .rounded(theme.radius)
            .border_1()
            .border_color(if seed { theme.primary } else { theme.border })
            .bg(theme.background)
            .font_family(theme.mono_font_family.clone())
            .text_size(theme.mono_font_size * zoom)
            .child(header)
            .children(rows)
    }

    /// The footer's ways out of the app: an SVG file of the model as it is
    /// arranged, and Mermaid text on the clipboard.
    fn render_model_exports(
        diagram: &Rc<Diagram>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (svg, text) = (diagram.clone(), diagram.clone());
        h_flex()
            .gap_2()
            .child(
                button(
                    "model-export-svg",
                    "Export SVG…",
                    "Save the model, as arranged, to an SVG file",
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.export_diagram_svg(&svg, window, cx);
                })),
            )
            .child(
                button(
                    "model-copy-mermaid",
                    "Copy as Mermaid",
                    "Copy the model as a Mermaid erDiagram",
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(mermaid(&text.model)));
                    this.set_status(
                        format!("Copied the data model of {} as Mermaid", text.label),
                        cx,
                    );
                })),
            )
    }

    /// The Model view's bottom row: the zoom and layout controls and Copy as
    /// Mermaid once there is a model, then the switches to the other views.
    fn render_model_footer(
        &self,
        diagram: Option<&Rc<Diagram>>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let controls = diagram.map(|diagram| {
            let (out, into, fit, reset) = (
                diagram.clone(),
                diagram.clone(),
                diagram.clone(),
                diagram.clone(),
            );
            let zoom = (diagram.view.borrow().viewport.zoom * 100.).round();
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    button("model-zoom-out", "−", "Zoom out").on_click(move |_, window, _| {
                        out.zoom(None, 1. / ZOOM_STEP);
                        window.refresh();
                    }),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("{zoom}%")),
                )
                .child(
                    button("model-zoom-in", "+", "Zoom in").on_click(move |_, window, _| {
                        into.zoom(None, ZOOM_STEP);
                        window.refresh();
                    }),
                )
                .child(
                    button(
                        "model-add-table",
                        "Add table…",
                        "Add any table of this connection to the drawing",
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_table_picker(window, cx);
                    })),
                )
                .child(button("model-fit", "Fit", "Show the whole model").on_click(
                    move |_, window, _| {
                        fit.fit();
                        window.refresh();
                    },
                ))
                .child(
                    button(
                        "model-reset-layout",
                        "Reset layout",
                        "Put every table back where it was first drawn",
                    )
                    .on_click(move |_, window, _| {
                        reset.reset_layout();
                        window.refresh();
                    }),
                )
                .child(Self::render_model_exports(diagram, cx))
        });
        h_flex()
            .gap_2()
            .children(controls)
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
            .child(self.maximize_results_button(cx))
    }
}

/// A small outline button of the Model view's footer.
fn button(id: &'static str, label: &'static str, tooltip: &'static str) -> Button {
    Button::new(id)
        .outline()
        .small()
        .label(label)
        .tooltip(tooltip)
}

/// `position` relative to the pane at `origin`, in plain pixels.
fn relative(position: Point<Pixels>, origin: Point<Pixels>) -> (f32, f32) {
    let at = position - origin;
    (f32::from(at.x), f32::from(at.y))
}

/// A grabbing hand while dragging, a pointer over a header or a tag (which
/// open the table, or on a header's "+N" add its neighbours), an open hand
/// elsewhere.
fn set_cursor(diagram: &Diagram, hitbox: &Hitbox, origin: Point<Pixels>, window: &mut Window) {
    let style = if diagram.view.borrow().drag.is_some() {
        CursorStyle::ClosedHand
    } else if diagram
        .table_at(relative(window.mouse_position(), origin))
        .is_some_and(|(_, hit)| hit != Hit::Body)
        || diagram
            .tag_at(relative(window.mouse_position(), origin))
            .is_some()
    {
        CursorStyle::PointingHand
    } else {
        CursorStyle::OpenHand
    };
    window.set_cursor_style(style, hitbox);
}

/// The pane's pointer handling, registered for the next frame: press and
/// drag move a table or the view, a click on a header opens the table,
/// scrolling pans, ⌘/ctrl-scroll and pinching zoom about the pointer. The
/// press needs the pane under the pointer; moves and the release do not,
/// so a drag keeps going when the pointer leaves the pane.
fn listen(
    diagram: &Rc<Diagram>,
    hitbox: &Hitbox,
    origin: Point<Pixels>,
    app: &WeakEntity<PgGuiApp>,
    window: &mut Window,
) {
    window.on_mouse_event({
        let (diagram, hitbox) = (diagram.clone(), hitbox.clone());
        move |event: &MouseDownEvent, phase, window: &mut Window, _: &mut App| {
            if phase.bubble() && event.button == MouseButton::Left && hitbox.is_hovered(window) {
                diagram.press(relative(event.position, origin));
                window.refresh();
            }
        }
    });
    window.on_mouse_event({
        let diagram = diagram.clone();
        move |event: &MouseMoveEvent, phase, window: &mut Window, _: &mut App| {
            if phase.bubble()
                && event.pressed_button == Some(MouseButton::Left)
                && diagram.drag_to(relative(event.position, origin))
            {
                window.refresh();
            }
        }
    });
    window.on_mouse_event({
        let (diagram, app) = (diagram.clone(), app.clone());
        move |event: &MouseUpEvent, phase, window: &mut Window, cx: &mut App| {
            if !phase.bubble() || event.button != MouseButton::Left {
                return;
            }
            let dragging = matches!(diagram.view.borrow().drag, Some(Drag::Table { .. }));
            let opened = match diagram.release() {
                Some(Click::Table(ix, Hit::Expand)) => {
                    app.update(cx, |this, cx| this.expand_diagram(&diagram, ix, cx))
                        .ok();
                    return;
                }
                Some(Click::Table(ix, _)) => {
                    let table = &diagram.model.tables[ix];
                    Some((table.schema.clone(), table.name.clone()))
                }
                Some(Click::Link(oid)) => diagram
                    .model
                    .link(oid)
                    .map(|link| (link.schema.clone(), link.name.clone())),
                None => None,
            };
            if let Some((schema, name)) = opened {
                app.update(cx, |this, cx| {
                    this.open_object(NodeKind::TableDefinition, &schema, &name, &name, window, cx);
                })
                .ok();
            } else if dragging {
                window.refresh();
            }
        }
    });
    window.on_mouse_event({
        let (diagram, hitbox) = (diagram.clone(), hitbox.clone());
        move |event: &ScrollEvent, phase, window: &mut Window, cx: &mut App| {
            if !phase.bubble() || !hitbox.is_hovered(window) {
                return;
            }
            let delta = event.delta.pixel_delta(px(20.));
            let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
            if event.modifiers.platform || event.modifiers.control {
                let factor = (1. + dy * 0.01).clamp(0.5, 2.);
                diagram.zoom(Some(relative(event.position, origin)), factor);
            } else {
                diagram.pan_by((dx, dy));
            }
            cx.stop_propagation();
            window.refresh();
        }
    });
    window.on_mouse_event({
        let (diagram, hitbox) = (diagram.clone(), hitbox.clone());
        move |event: &PinchEvent, phase, window: &mut Window, cx: &mut App| {
            if phase.bubble() && hitbox.is_hovered(window) {
                diagram.zoom(Some(relative(event.position, origin)), 1. + event.delta);
                cx.stop_propagation();
                window.refresh();
            }
        }
    });
}

/// One foreign key's line, in pane pixels: the curve and the end marks
/// [`Edge`] works out, which the SVG export draws too.
fn paint_edge(
    edge: &Edge,
    viewport: Viewport,
    origin: Point<Pixels>,
    color: Hsla,
    window: &mut Window,
) {
    let at = |p: (f32, f32)| {
        let (x, y) = viewport.to_screen(p);
        origin + point(px(x), px(y))
    };
    let (a, b) = edge.controls();
    let mut curve = PathBuilder::stroke(px(1.5));
    curve.move_to(at(edge.from));
    curve.cubic_bezier_to(at(edge.to), at(a), at(b));
    if let Ok(path) = curve.build() {
        window.paint_path(path, color);
    }
    let mut marks = PathBuilder::stroke(px(1.5));
    for (p, q) in edge.marks() {
        marks.move_to(at(p));
        marks.line_to(at(q));
    }
    if let Ok(path) = marks.build() {
        window.paint_path(path, color);
    }
}
