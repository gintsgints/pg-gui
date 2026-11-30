//! Where each table of a [`DataModel`] sits on the drawn diagram, and where
//! each foreign key's line runs. Pure geometry in pixels, so the renderer
//! only paints what this decides and the tests can check it.
//!
//! The layout is layered by foreign-key direction from the seed (the
//! model's first table): a table referenced from layer `n` goes to `n - 1`,
//! one referencing it to `n + 1`, first assignment wins — so the seed sits
//! between what it references (left) and what references it (right), and a
//! sibling (another child of the seed's parent) lands back in the seed's
//! layer. Within a layer the order is BFS order refined by a few barycenter
//! sweeps, the usual cheap way to cut line crossings.

use std::collections::{HashMap, VecDeque};

use super::{DataModel, Table};

/// Text and spacing sizes the layout is computed for.
#[derive(Clone, Copy)]
pub struct Metrics {
    /// Width of one character of the box font (monospace).
    pub char_width: f32,
    pub row_height: f32,
    pub header_height: f32,
    /// Inner horizontal padding of a box, and the margin around the diagram.
    pub padding: f32,
    /// Horizontal space between layers, where the lines run.
    pub layer_gap: f32,
    /// Vertical space between the boxes of a layer.
    pub box_gap: f32,
    pub min_width: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// The side of a box a line leaves or enters by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    /// `-1` to the left, `1` to the right.
    #[must_use]
    pub fn sign(self) -> f32 {
        match self {
            Side::Left => -1.,
            Side::Right => 1.,
        }
    }
}

/// One foreign key's line, from the referencing column's row on the child
/// box to the referenced column's row on the parent box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Edge {
    pub from: (f32, f32),
    pub from_side: Side,
    pub to: (f32, f32),
    pub to_side: Side,
    /// The parent can have many children over this key (it is not unique).
    pub many: bool,
}

pub struct Layout {
    /// One box per table, aligned with [`DataModel::tables`].
    pub boxes: Vec<Rect>,
    /// One line per foreign key, aligned with [`DataModel::foreign_keys`].
    pub edges: Vec<Edge>,
    pub width: f32,
    pub height: f32,
}

/// Lay `model` out for `metrics`.
#[must_use]
pub fn layout(model: &DataModel, metrics: &Metrics) -> Layout {
    let index: HashMap<u32, usize> = model
        .tables
        .iter()
        .enumerate()
        .map(|(ix, table)| (table.oid, ix))
        .collect();
    // (child, parent) box indices of every key.
    let links: Vec<(usize, usize)> = model
        .foreign_keys
        .iter()
        .filter_map(|fk| Some((*index.get(&fk.child)?, *index.get(&fk.parent)?)))
        .collect();

    let layer_of = assign_layers(model.tables.len(), &links);
    let layer_count = layer_of.iter().max().map_or(0, |max| max + 1);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); layer_count];
    for (ix, &layer) in layer_of.iter().enumerate() {
        layers[layer].push(ix);
    }
    order_layers(&mut layers, &links);

    let mut boxes = vec![
        Rect {
            x: 0.,
            y: 0.,
            w: 0.,
            h: 0.
        };
        model.tables.len()
    ];
    let mut x = metrics.padding;
    let mut layer_heights = Vec::with_capacity(layers.len());
    for layer in &layers {
        let width = layer
            .iter()
            .map(|&ix| box_width(&model.tables[ix], metrics))
            .fold(metrics.min_width, f32::max);
        let mut y = 0.;
        for &ix in layer {
            let h = box_height(&model.tables[ix], metrics);
            boxes[ix] = Rect { x, y, w: width, h };
            y += h + metrics.box_gap;
        }
        layer_heights.push((y - metrics.box_gap).max(0.));
        x += width + metrics.layer_gap;
    }
    // Centre every layer on the tallest one.
    let height = layer_heights.iter().copied().fold(0., f32::max);
    for (layer, layer_height) in layers.iter().zip(&layer_heights) {
        let offset = metrics.padding + (height - layer_height) / 2.;
        for &ix in layer {
            boxes[ix].y += offset;
        }
    }

    let edges = model
        .foreign_keys
        .iter()
        .zip(&links)
        .map(|(fk, &(child, parent))| {
            let (from_side, to_side) = match layer_of[parent].cmp(&layer_of[child]) {
                std::cmp::Ordering::Less => (Side::Left, Side::Right),
                std::cmp::Ordering::Greater => (Side::Right, Side::Left),
                // Same layer (a self-reference, or a diamond): loop out to
                // the right and back.
                std::cmp::Ordering::Equal => (Side::Right, Side::Right),
            };
            Edge {
                from: anchor(
                    &model.tables[child],
                    boxes[child],
                    fk.child_columns.first(),
                    from_side,
                    metrics,
                ),
                from_side,
                to: anchor(
                    &model.tables[parent],
                    boxes[parent],
                    fk.parent_columns.first(),
                    to_side,
                    metrics,
                ),
                to_side,
                many: !fk.unique,
            }
        })
        .collect();

    Layout {
        boxes,
        edges,
        width: (x - metrics.layer_gap + metrics.padding).max(0.),
        height: height + 2. * metrics.padding,
    }
}

/// Each table's layer, `0` the leftmost. Breadth-first from the seed (table
/// `0`); a table no key reaches shares the seed's layer.
fn assign_layers(count: usize, links: &[(usize, usize)]) -> Vec<usize> {
    let mut layer: Vec<Option<i64>> = vec![None; count];
    if count == 0 {
        return Vec::new();
    }
    layer[0] = Some(0);
    let mut queue = VecDeque::from([0]);
    while let Some(ix) = queue.pop_front() {
        let here = layer[ix].unwrap_or_default();
        for &(child, parent) in links {
            let (next, at) = if child == ix {
                (parent, here - 1)
            } else if parent == ix {
                (child, here + 1)
            } else {
                continue;
            };
            if layer[next].is_none() {
                layer[next] = Some(at);
                queue.push_back(next);
            }
        }
    }
    let min = layer.iter().flatten().copied().min().unwrap_or_default();
    layer
        .into_iter()
        .map(|l| usize::try_from(l.unwrap_or_default() - min).unwrap_or_default())
        .collect()
}

/// Reorder each layer by the mean position of its neighbours in the layer
/// beside it, sweeping left to right and back a few times.
fn order_layers(layers: &mut [Vec<usize>], links: &[(usize, usize)]) {
    const SWEEPS: usize = 4;
    let neighbours = |ix: usize| {
        links.iter().filter_map(move |&(child, parent)| {
            if child == ix {
                Some(parent)
            } else if parent == ix {
                Some(child)
            } else {
                None
            }
        })
    };
    let reorder = |layer: &mut Vec<usize>, beside: &[usize]| {
        let position: HashMap<usize, usize> = beside
            .iter()
            .enumerate()
            .map(|(pos, &ix)| (ix, pos))
            .collect();
        let mut keyed: Vec<(f32, usize)> = layer
            .iter()
            .enumerate()
            .map(|(pos, &ix)| {
                let (sum, n) = neighbours(ix)
                    .filter_map(|other| position.get(&other))
                    .fold((0usize, 0usize), |(sum, n), &p| (sum + p, n + 1));
                let key = if n == 0 {
                    count(pos)
                } else {
                    count(sum) / count(n)
                };
                (key, ix)
            })
            .collect();
        keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
        *layer = keyed.into_iter().map(|(_, ix)| ix).collect();
    };
    for _ in 0..SWEEPS {
        for l in 1..layers.len() {
            let (before, after) = layers.split_at_mut(l);
            reorder(&mut after[0], &before[l - 1]);
        }
        for l in (0..layers.len().saturating_sub(1)).rev() {
            let (before, after) = layers.split_at_mut(l + 1);
            reorder(&mut before[l], &after[0]);
        }
    }
}

/// A box wide enough for its header and its widest `name  type  PK` row.
fn box_width(table: &Table, metrics: &Metrics) -> f32 {
    let header = table.name.chars().count();
    let row = table
        .columns
        .iter()
        .map(|c| c.name.chars().count() + c.data_type.chars().count() + KEY_CHARS)
        .max()
        .unwrap_or_default();
    count(header.max(row)) * metrics.char_width + 2. * metrics.padding
}

/// Characters a row reserves beyond its name and type: the gap between the
/// two and the key marker column.
pub const KEY_CHARS: usize = 8;

fn box_height(table: &Table, metrics: &Metrics) -> f32 {
    metrics.header_height + count(table.columns.len()) * metrics.row_height
}

/// Where a line meets `table`'s box: the middle of the row of the column
/// `attnum` names, on `side`; the header when that column is not drawn.
fn anchor(
    table: &Table,
    rect: Rect,
    attnum: Option<&i16>,
    side: Side,
    metrics: &Metrics,
) -> (f32, f32) {
    let x = match side {
        Side::Left => rect.x,
        Side::Right => rect.x + rect.w,
    };
    let row = attnum.and_then(|n| table.columns.iter().position(|c| c.attnum == *n));
    let y = match row {
        Some(row) => {
            rect.y
                + metrics.header_height
                + count(row) * metrics.row_height
                + metrics.row_height / 2.
        }
        None => rect.y + metrics.header_height / 2.,
    };
    (x, y)
}

/// A count of rows, characters or boxes as a coordinate factor.
#[allow(clippy::cast_precision_loss)] // counts far below 2^23
fn count(n: usize) -> f32 {
    n as f32
}

#[cfg(test)]
mod tests {
    use super::super::{Column, ForeignKey};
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

    fn table(oid: u32, name: &str, columns: &[&str]) -> Table {
        Table {
            oid,
            schema: "app".into(),
            name: name.into(),
            columns: columns
                .iter()
                .zip(1..)
                .map(|(name, attnum)| Column {
                    attnum,
                    name: (*name).into(),
                    data_type: "integer".into(),
                    not_null: true,
                    primary: attnum == 1,
                })
                .collect(),
        }
    }

    fn fk(child: u32, child_column: i16, parent: u32) -> ForeignKey {
        ForeignKey {
            name: format!("fk_{child}_{parent}"),
            child,
            child_columns: vec![child_column],
            parent,
            parent_columns: vec![1],
            unique: false,
        }
    }

    /// `orders` (seed) → `customers`, `order_events` → `orders`.
    fn shop() -> DataModel {
        DataModel {
            tables: vec![
                table(2, "orders", &["id", "customer_id"]),
                table(1, "customers", &["id"]),
                table(3, "order_events", &["id", "order_id"]),
            ],
            foreign_keys: vec![fk(2, 2, 1), fk(3, 2, 2)],
        }
    }

    #[test]
    fn parents_sit_left_of_the_seed_and_children_right() {
        let layout = layout(&shop(), &METRICS);
        let [orders, customers, events] = [0, 1, 2].map(|ix| layout.boxes[ix]);
        assert!(customers.x < orders.x, "{layout:?}", layout = layout.boxes);
        assert!(orders.x < events.x);
        assert_eq!(customers.x, METRICS.padding);
        assert_eq!(layout.width, events.x + events.w + METRICS.padding);
    }

    #[test]
    fn a_line_runs_from_the_referencing_row_to_the_referenced_row() {
        let layout = layout(&shop(), &METRICS);
        let (orders, customers) = (layout.boxes[0], layout.boxes[1]);
        let edge = layout.edges[0];
        assert_eq!(edge.from_side, Side::Left);
        assert_eq!(edge.to_side, Side::Right);
        // orders.customer_id is row 1, customers.id row 0.
        assert_eq!(edge.from, (orders.x, orders.y + 24. + 20. + 10.));
        assert_eq!(
            edge.to,
            (customers.x + customers.w, customers.y + 24. + 10.)
        );
        assert!(edge.many);
    }

    #[test]
    fn siblings_share_a_layer_without_overlapping() {
        // Both `orders` (seed) and `invoices` reference `customers`.
        let model = DataModel {
            tables: vec![
                table(2, "orders", &["id", "customer_id"]),
                table(1, "customers", &["id"]),
                table(4, "invoices", &["id", "customer_id", "total", "due"]),
            ],
            foreign_keys: vec![fk(2, 2, 1), fk(4, 2, 1)],
        };
        let layout = layout(&model, &METRICS);
        let (orders, invoices) = (layout.boxes[0], layout.boxes[2]);
        assert_eq!(orders.x, invoices.x);
        let (upper, lower) = if orders.y < invoices.y {
            (orders, invoices)
        } else {
            (invoices, orders)
        };
        assert!(upper.y + upper.h + METRICS.box_gap <= lower.y + 0.01);
        for rect in &layout.boxes {
            assert!(rect.y >= METRICS.padding);
            assert!(rect.y + rect.h <= layout.height - METRICS.padding + 0.01);
        }
    }

    #[test]
    fn a_self_reference_loops_out_on_the_right() {
        let model = DataModel {
            tables: vec![table(1, "employees", &["id", "manager_id"])],
            foreign_keys: vec![fk(1, 2, 1)],
        };
        let layout = layout(&model, &METRICS);
        let edge = layout.edges[0];
        assert_eq!((edge.from_side, edge.to_side), (Side::Right, Side::Right));
        assert!(edge.from.1 > edge.to.1);
    }

    #[test]
    fn boxes_fit_their_widest_row() {
        let model = DataModel {
            tables: vec![table(1, "t", &["a_rather_long_column_name"])],
            foreign_keys: Vec::new(),
        };
        let layout = layout(&model, &METRICS);
        let chars = "a_rather_long_column_name".len() + "integer".len() + KEY_CHARS;
        assert_eq!(layout.boxes[0].w, count(chars) * 8. + 20.);
    }

    #[test]
    fn an_empty_model_lays_out_to_nothing() {
        let model = DataModel {
            tables: Vec::new(),
            foreign_keys: Vec::new(),
        };
        let layout = layout(&model, &METRICS);
        assert_eq!(layout.boxes, Vec::new());
        assert_eq!(layout.width, 0.);
    }
}
