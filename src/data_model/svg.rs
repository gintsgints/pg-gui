//! A drawn data model as a standalone SVG: the same boxes and lines the
//! Model view paints, at 1:1, in a fixed light palette so the file reads
//! the same wherever it is opened, whatever theme the app was in.

use std::fmt::Write as _;

use super::layout::{self, Edge, Metrics, Rect, Tag};
use super::{DataModel, Table};

const BACKGROUND: &str = "#ffffff";
const BOX_FILL: &str = "#ffffff";
const HEADER_FILL: &str = "#eef1f5";
const SEED_HEADER_FILL: &str = "#dbe7fb";
const BORDER: &str = "#9aa3ae";
const SEED_BORDER: &str = "#2f6fd6";
const TEXT: &str = "#1f2328";
const MUTED: &str = "#6b7280";
const KEY: &str = "#2f6fd6";
const LINE: &str = "#7b8491";

/// `model` drawn with its tables at `boxes`, its keys along `edges`, and
/// its link-only tables as `tags`.
#[must_use]
pub fn svg(
    model: &DataModel,
    boxes: &[Rect],
    edges: &[Edge],
    tags: &[Tag],
    metrics: &Metrics,
) -> String {
    let mut covered = boxes.to_vec();
    covered.extend(tags.iter().map(|tag| tag.rect));
    let area = layout::extent(&covered, metrics.padding);
    // Every coordinate is shifted so the area starts at the origin.
    let (dx, dy) = (-area.x, -area.y);
    let at = |(x, y): (f32, f32)| format!("{:.1} {:.1}", x + dx, y + dy);
    let font = metrics.row_height - 6.;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w:.0}\" height=\"{h:.0}\" \
         viewBox=\"0 0 {w:.0} {h:.0}\" font-family=\"ui-monospace, Menlo, Consolas, monospace\" \
         font-size=\"{font:.1}\">",
        w = area.w,
        h = area.h,
    );
    let _ = writeln!(
        out,
        "  <rect width=\"100%\" height=\"100%\" fill=\"{BACKGROUND}\"/>"
    );

    out.push_str("  <g fill=\"none\" stroke=\"");
    out.push_str(LINE);
    out.push_str("\" stroke-width=\"1.5\">\n");
    for edge in edges.iter().chain(tags.iter().map(|tag| &tag.edge)) {
        let (a, b) = edge.controls();
        let _ = writeln!(
            out,
            "    <path d=\"M {} C {}, {}, {}\"/>",
            at(edge.from),
            at(a),
            at(b),
            at(edge.to)
        );
        for (p, q) in edge.marks() {
            let _ = writeln!(out, "    <path d=\"M {} L {}\"/>", at(p), at(q));
        }
    }
    out.push_str("  </g>\n");

    for (ix, (table, rect)) in model.tables.iter().zip(boxes).enumerate() {
        write_table(&mut out, model, table, *rect, ix == 0, (dx, dy), metrics);
    }
    for tag in tags {
        let r = tag.rect;
        let _ = writeln!(
            out,
            "  <rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" height=\"{h:.1}\" rx=\"4\" \
             fill=\"{BOX_FILL}\" stroke=\"{MUTED}\" stroke-dasharray=\"4 3\"/>",
            x = r.x + dx,
            y = r.y + dy,
            w = r.w,
            h = r.h,
        );
        let _ = writeln!(
            out,
            "  <text x=\"{x:.1}\" y=\"{y:.1}\" dominant-baseline=\"central\" \
             text-anchor=\"middle\" fill=\"{MUTED}\">{label}</text>",
            x = r.x + dx + r.w / 2.,
            y = r.y + dy + r.h / 2.,
            label = escape(&tag.label),
        );
    }
    out.push_str("</svg>\n");
    out
}

/// One table's box: its outline, header and name, and a row per column.
fn write_table(
    out: &mut String,
    model: &DataModel,
    table: &Table,
    rect: Rect,
    seed: bool,
    (dx, dy): (f32, f32),
    metrics: &Metrics,
) {
    let (x, y) = (rect.x + dx, rect.y + dy);
    let referencing: Vec<i16> = model
        .foreign_keys
        .iter()
        .filter(|fk| fk.child == table.oid)
        .flat_map(|fk| fk.child_columns.iter().copied())
        .collect();
    let _ = writeln!(out, "  <g>");
    let _ = writeln!(
        out,
        "    <rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" height=\"{h:.1}\" rx=\"4\" \
         fill=\"{BOX_FILL}\" stroke=\"{stroke}\"/>",
        w = rect.w,
        h = rect.h,
        stroke = if seed { SEED_BORDER } else { BORDER },
    );
    let _ = writeln!(
        out,
        "    <path d=\"M {x0:.1} {y1:.1} V {y0r:.1} Q {x0:.1} {y0:.1} {x0r:.1} {y0:.1} \
         H {x1r:.1} Q {x1:.1} {y0:.1} {x1:.1} {y0r:.1} V {y1:.1} Z\" fill=\"{fill}\" \
         stroke=\"{stroke}\"/>",
        x0 = x,
        x1 = x + rect.w,
        y0 = y,
        y1 = y + metrics.header_height,
        x0r = x + 4.,
        x1r = x + rect.w - 4.,
        y0r = y + 4.,
        fill = if seed { SEED_HEADER_FILL } else { HEADER_FILL },
        stroke = if seed { SEED_BORDER } else { BORDER },
    );
    let _ = writeln!(
        out,
        "    <text x=\"{tx:.1}\" y=\"{ty:.1}\" dominant-baseline=\"central\" \
         font-weight=\"600\" fill=\"{TEXT}\">{name}</text>",
        tx = x + metrics.padding,
        ty = y + metrics.header_height / 2.,
        name = escape(&table.name),
    );
    let marker_x = x + rect.w - metrics.padding;
    let type_x = marker_x - metrics.char_width * 6.;
    for (row, column) in table.columns.iter().enumerate() {
        let ty = y
            + metrics.header_height
            + layout_count(row) * metrics.row_height
            + metrics.row_height / 2.;
        let marker = match (column.primary, referencing.contains(&column.attnum)) {
            (true, true) => "PK FK",
            (true, false) => "PK",
            (false, true) => "FK",
            (false, false) => "",
        };
        let _ = writeln!(
            out,
            "    <text x=\"{tx:.1}\" y=\"{ty:.1}\" dominant-baseline=\"central\" \
             fill=\"{TEXT}\">{name}</text>",
            tx = x + metrics.padding,
            name = escape(&column.name),
        );
        let _ = writeln!(
            out,
            "    <text x=\"{type_x:.1}\" y=\"{ty:.1}\" dominant-baseline=\"central\" \
             text-anchor=\"end\" fill=\"{MUTED}\">{data_type}</text>",
            data_type = escape(&column.data_type),
        );
        if !marker.is_empty() {
            let _ = writeln!(
                out,
                "    <text x=\"{marker_x:.1}\" y=\"{ty:.1}\" dominant-baseline=\"central\" \
                 text-anchor=\"end\" fill=\"{KEY}\">{marker}</text>",
            );
        }
    }
    out.push_str("  </g>\n");
}

/// A row index as a coordinate factor.
#[allow(clippy::cast_precision_loss)] // row counts far below 2^23
fn layout_count(n: usize) -> f32 {
    n as f32
}

/// `text` safe inside an SVG text node.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::super::layout::{Metrics, layout};
    use super::super::{Column, ForeignKey, Table};
    use super::*;

    const METRICS: Metrics = Metrics {
        char_width: 8.,
        row_height: 20.,
        header_height: 24.,
        padding: 10.,
        layer_gap: 60.,
        box_gap: 16.,
        min_width: 100.,
    };

    fn model() -> DataModel {
        let column = |attnum, name: &str, primary| Column {
            attnum,
            name: name.into(),
            data_type: "integer".into(),
            not_null: true,
            primary,
        };
        DataModel {
            links: Vec::new(),
            tables: vec![
                Table {
                    oid: 2,
                    schema: "app".into(),
                    name: "orders".into(),
                    columns: vec![column(1, "id", true), column(2, "customer_id", false)],
                },
                Table {
                    oid: 1,
                    schema: "app".into(),
                    name: "<customers>".into(),
                    columns: vec![column(1, "id", true)],
                },
            ],
            foreign_keys: vec![ForeignKey {
                name: "orders_customer_id_fkey".into(),
                child: 2,
                child_columns: vec![2],
                parent: 1,
                parent_columns: vec![1],
                unique: false,
            }],
        }
    }

    #[test]
    fn svg_draws_every_table_column_and_line() {
        let model = model();
        let layout = layout(&model, &METRICS);
        let text = svg(&model, &layout.boxes, &layout.edges, &[], &METRICS);
        assert!(text.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(text.ends_with("</svg>\n"));
        assert!(text.contains(">orders</text>"));
        assert!(text.contains(">&lt;customers&gt;</text>"), "{text}");
        assert!(text.contains(">customer_id</text>"));
        assert!(text.contains(">FK</text>"));
        assert_eq!(text.matches(">PK</text>").count(), 2);
        // One curve, a crow's foot (three prongs) and the parent's bar.
        assert_eq!(text.matches(" C ").count(), 1);
        assert_eq!(text.matches(" L ").count(), 4);
    }

    #[test]
    fn svg_draws_link_only_tables_as_dashed_tags() {
        let mut model = model();
        // Make customers link-only.
        let customers = model.tables.remove(1);
        model.links.push(super::super::LinkTable {
            oid: customers.oid,
            schema: customers.schema,
            name: "customers".into(),
        });
        let layout = layout(&model, &METRICS);
        let tags = layout::tags(&model, &layout.boxes, &METRICS);
        let text = svg(&model, &layout.boxes, &layout.edges, &tags, &METRICS);
        assert!(text.contains("stroke-dasharray"));
        assert!(text.contains(">customers</text>"));
        assert_eq!(text.matches(" C ").count(), 1);
        assert!(!text.contains("=\"-"), "{text}");
    }

    #[test]
    fn svg_starts_at_the_origin_whatever_the_boxes_moved_to() {
        let model = model();
        let mut boxes = layout(&model, &METRICS).boxes;
        for b in &mut boxes {
            b.x -= 500.;
            b.y -= 300.;
        }
        let edges = layout::edges(&model, &boxes, &METRICS);
        let text = svg(&model, &boxes, &edges, &[], &METRICS);
        assert!(!text.contains("=\"-"), "{text}");
        assert!(!text.contains(" -"), "{text}");
    }
}
