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

    let edges = edges(model, &boxes, metrics);
    Layout { boxes, edges }
}

/// Length of a line's end markers (the crow's foot and the bars).
pub const MARKER: f32 = 10.;

impl Edge {
    /// The two control points of the cubic curve from `from` to `to`: each
    /// end heads straight out of its side, further the further apart the
    /// ends are, so a loop back into the same side still bulges out.
    #[must_use]
    pub fn controls(&self) -> ((f32, f32), (f32, f32)) {
        let reach = ((self.to.0 - self.from.0).abs() / 2.).max(40.);
        (
            (self.from.0 + self.from_side.sign() * reach, self.from.1),
            (self.to.0 + self.to_side.sign() * reach, self.to.1),
        )
    }

    /// The end markers as line segments: a crow's foot at the child end
    /// when the parent can have many children (a bar there otherwise), and
    /// a bar at the parent end.
    #[must_use]
    pub fn marks(&self) -> Vec<((f32, f32), (f32, f32))> {
        let bar = |(x, y): (f32, f32), side: Side| {
            let x = x + side.sign() * MARKER * 0.7;
            ((x, y - MARKER / 2.), (x, y + MARKER / 2.))
        };
        let mut marks = Vec::with_capacity(4);
        if self.many {
            let (x, y) = self.from;
            let tip = (x + self.from_side.sign() * MARKER, y);
            for dy in [-MARKER / 2., 0., MARKER / 2.] {
                marks.push((tip, (x, y + dy)));
            }
        } else {
            marks.push(bar(self.from, self.from_side));
        }
        marks.push(bar(self.to, self.to_side));
        marks
    }
}

/// A box of `dimensions` beside `anchor` on `side`, a `gap` away, level
/// with its top or pushed down until it overlaps none of `occupied`.
#[must_use]
pub fn place_beside(
    anchor: Rect,
    side: Side,
    dimensions: (f32, f32),
    occupied: &[Rect],
    gap: f32,
) -> Rect {
    let x = match side {
        Side::Left => anchor.x - gap - dimensions.0,
        Side::Right => anchor.x + anchor.w + gap,
    };
    let mut rect = Rect {
        x,
        y: anchor.y,
        w: dimensions.0,
        h: dimensions.1,
    };
    // Each step clears the lowest box it overlaps, so this ends.
    while let Some(bottom) = occupied
        .iter()
        .filter(|o| overlaps(**o, rect, gap))
        .map(|o| o.y + o.h)
        .reduce(f32::max)
    {
        rect.y = bottom + gap;
    }
    rect
}

/// A box of `dimensions` clear of everything `occupied`: a `gap` to the
/// right of the rightmost box, level with the topmost — where a table
/// joined to nothing drawn goes. At the origin when nothing is drawn.
#[must_use]
pub fn place_apart(dimensions: (f32, f32), occupied: &[Rect], gap: f32) -> Rect {
    let (x, y) = occupied
        .iter()
        .map(|o| (o.x + o.w + gap, o.y))
        .reduce(|(x, y), (ox, oy)| (x.max(ox), y.min(oy)))
        .unwrap_or_default();
    Rect {
        x,
        y,
        w: dimensions.0,
        h: dimensions.1,
    }
}

/// Whether `a` and `b` come within `gap / 2` of each other.
fn overlaps(a: Rect, b: Rect, gap: f32) -> bool {
    let margin = gap / 2.;
    a.x < b.x + b.w + margin
        && b.x < a.x + a.w + margin
        && a.y < b.y + b.h + margin
        && b.y < a.y + a.h + margin
}

/// One line per foreign key of `model` between `boxes` (aligned with its
/// tables), from geometry alone so it can be re-run as boxes are dragged.
/// A line leaves and enters by the sides that face each other; when the
/// two boxes overlap horizontally (a self-reference, a diamond's two
/// parents in one layer, a box dragged above another) it loops out to the
/// right and back.
#[must_use]
pub fn edges(model: &DataModel, boxes: &[Rect], metrics: &Metrics) -> Vec<Edge> {
    let index: HashMap<u32, usize> = model
        .tables
        .iter()
        .enumerate()
        .map(|(ix, table)| (table.oid, ix))
        .collect();
    model
        .foreign_keys
        .iter()
        .filter_map(|fk| {
            let (child, parent) = (*index.get(&fk.child)?, *index.get(&fk.parent)?);
            let (c, p) = (boxes[child], boxes[parent]);
            let (from_side, to_side) = if p.x + p.w < c.x {
                (Side::Left, Side::Right)
            } else if c.x + c.w < p.x {
                (Side::Right, Side::Left)
            } else {
                (Side::Right, Side::Right)
            };
            Some(Edge {
                from: anchor(
                    &model.tables[child],
                    c,
                    fk.child_columns.first(),
                    from_side,
                    metrics,
                ),
                from_side,
                to: anchor(
                    &model.tables[parent],
                    p,
                    fk.parent_columns.first(),
                    to_side,
                    metrics,
                ),
                to_side,
                many: !fk.unique,
            })
        })
        .collect()
}

/// A link-only table's tag beside a drawn table, and the line between them.
#[derive(Clone, Debug, PartialEq)]
pub struct Tag {
    /// The link-only table.
    pub oid: u32,
    pub label: String,
    pub rect: Rect,
    pub edge: Edge,
}

/// Horizontal space between a box and a tag, where the line and its
/// markers go.
const TAG_GAP: f32 = 36.;

/// One tag per foreign key between a drawn table and a link-only one,
/// beside the drawn table's column row: on its left for a key it holds
/// (the link-only table is its parent, and parents sit left), on its right
/// for a key held by the link-only table. Tags on the same row and side
/// stack downwards.
#[must_use]
pub fn tags(model: &DataModel, boxes: &[Rect], metrics: &Metrics) -> Vec<Tag> {
    let index: HashMap<u32, usize> = model
        .tables
        .iter()
        .enumerate()
        .map(|(ix, table)| (table.oid, ix))
        .collect();
    let mut stacked: HashMap<(usize, bool, i16), usize> = HashMap::new();
    let mut out = Vec::new();
    for fk in &model.foreign_keys {
        let (ix, link, attnum, on_left) = if let Some(link) = model.link(fk.parent) {
            let Some(&ix) = index.get(&fk.child) else {
                continue;
            };
            (ix, link, fk.child_columns.first(), true)
        } else if let Some(link) = model.link(fk.child) {
            let Some(&ix) = index.get(&fk.parent) else {
                continue;
            };
            (ix, link, fk.parent_columns.first(), false)
        } else {
            continue;
        };
        let table = &model.tables[ix];
        let b = boxes[ix];
        let label = if link.schema == table.schema {
            link.name.clone()
        } else {
            format!("{}.{}", link.schema, link.name)
        };
        let w = count(label.chars().count()) * metrics.char_width + metrics.padding;
        let h = metrics.row_height;
        let slot = stacked
            .entry((ix, on_left, attnum.copied().unwrap_or_default()))
            .or_default();
        let side = if on_left { Side::Left } else { Side::Right };
        let (_, row_y) = anchor(table, b, attnum, side, metrics);
        let y = row_y + count(*slot) * (h + 4.);
        *slot += 1;
        let (rect, edge) = if on_left {
            let rect = Rect {
                x: b.x - TAG_GAP - w,
                y: y - h / 2.,
                w,
                h,
            };
            let edge = Edge {
                from: (b.x, row_y),
                from_side: Side::Left,
                to: (rect.x + w, y),
                to_side: Side::Right,
                many: !fk.unique,
            };
            (rect, edge)
        } else {
            let rect = Rect {
                x: b.x + b.w + TAG_GAP,
                y: y - h / 2.,
                w,
                h,
            };
            let edge = Edge {
                from: (rect.x, y),
                from_side: Side::Left,
                to: (b.x + b.w, row_y),
                to_side: Side::Right,
                many: !fk.unique,
            };
            (rect, edge)
        };
        out.push(Tag {
            oid: link.oid,
            label,
            rect,
            edge,
        });
    }
    out
}

/// The area `boxes` cover, with `padding` to spare all round; empty when
/// there are none. Boxes may have been dragged past the origin.
#[must_use]
pub fn extent(boxes: &[Rect], padding: f32) -> Rect {
    let Some(first) = boxes.first() else {
        return Rect {
            x: 0.,
            y: 0.,
            w: 0.,
            h: 0.,
        };
    };
    let init = (first.x, first.y, first.x + first.w, first.y + first.h);
    let (x0, y0, x1, y1) = boxes.iter().fold(init, |(x0, y0, x1, y1), b| {
        (
            x0.min(b.x),
            y0.min(b.y),
            x1.max(b.x + b.w),
            y1.max(b.y + b.h),
        )
    });
    Rect {
        x: x0 - padding,
        y: y0 - padding,
        w: x1 - x0 + 2. * padding,
        h: y1 - y0 + 2. * padding,
    }
}

/// How the diagram sits in its pane: screen = `pan` + diagram × `zoom`, in
/// pixels relative to the pane's top-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub pan: (f32, f32),
    pub zoom: f32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            pan: (0., 0.),
            zoom: 1.,
        }
    }
}

impl Viewport {
    pub const MIN_ZOOM: f32 = 0.2;
    pub const MAX_ZOOM: f32 = 3.;

    #[must_use]
    pub fn to_screen(self, (x, y): (f32, f32)) -> (f32, f32) {
        (self.pan.0 + x * self.zoom, self.pan.1 + y * self.zoom)
    }

    #[must_use]
    pub fn to_diagram(self, (x, y): (f32, f32)) -> (f32, f32) {
        ((x - self.pan.0) / self.zoom, (y - self.pan.1) / self.zoom)
    }

    /// Scale by `factor` (clamped to the zoom range), keeping the diagram
    /// point under the pane point `at` where it is.
    pub fn zoom_at(&mut self, at: (f32, f32), factor: f32) {
        let zoom = (self.zoom * factor).clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
        let under = self.to_diagram(at);
        self.zoom = zoom;
        self.pan = (at.0 - under.0 * zoom, at.1 - under.1 * zoom);
    }

    /// Pan, at the same zoom, just far enough that the diagram area `area`
    /// sits inside a `pane` with `margin` to spare — the left/top edge
    /// winning when it is larger than the pane. Already in view, nothing
    /// moves.
    pub fn reveal(&mut self, area: Rect, pane: (f32, f32), margin: f32) {
        if pane.0 <= 0. || pane.1 <= 0. {
            return;
        }
        let (x0, y0) = self.to_screen((area.x, area.y));
        let (x1, y1) = (x0 + area.w * self.zoom, y0 + area.h * self.zoom);
        let shift = |lo: f32, hi: f32, size: f32| {
            if lo < margin {
                margin - lo
            } else if hi > size - margin {
                (size - margin - hi).max(margin - lo)
            } else {
                0.
            }
        };
        self.pan.0 += shift(x0, x1, pane.0);
        self.pan.1 += shift(y0, y1, pane.1);
    }

    /// The viewport that shows the diagram area `area` whole and centred in    /// The viewport that shows the diagram area `area` whole and centred in
    /// a `pane`, never enlarged past 1:1.
    #[must_use]
    pub fn fit(area: Rect, pane: (f32, f32)) -> Self {
        if area.w <= 0. || area.h <= 0. || pane.0 <= 0. || pane.1 <= 0. {
            return Self::default();
        }
        let zoom = (pane.0 / area.w)
            .min(pane.1 / area.h)
            .clamp(Self::MIN_ZOOM, 1.);
        Self {
            pan: (
                (pane.0 - area.w * zoom) / 2. - area.x * zoom,
                (pane.1 - area.h * zoom) / 2. - area.y * zoom,
            ),
            zoom,
        }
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
/// The size of `table`'s box.
#[must_use]
pub fn box_size(table: &Table, metrics: &Metrics) -> (f32, f32) {
    (box_width(table, metrics), box_height(table, metrics))
}

fn box_width(table: &Table, metrics: &Metrics) -> f32 {
    let header = table.name.chars().count() + EXPAND_CHARS;
    let row = table
        .columns
        .iter()
        .map(|c| c.name.chars().count() + c.data_type.chars().count() + KEY_CHARS)
        .max()
        .unwrap_or_default();
    count(header.max(row)) * metrics.char_width + 2. * metrics.padding
}

/// Characters the header reserves beyond the name, for the "+N" that adds
/// the table's undrawn neighbours.
pub const EXPAND_CHARS: usize = 4;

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
            links: Vec::new(),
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
        // The padding is the margin all round.
        let area = extent(&layout.boxes, METRICS.padding);
        assert_eq!((area.x, area.y), (0., 0.));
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
            links: Vec::new(),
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
        assert_eq!(extent(&layout.boxes, METRICS.padding).y, 0.);
    }

    #[test]
    fn a_self_reference_loops_out_on_the_right() {
        let model = DataModel {
            links: Vec::new(),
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
            links: Vec::new(),
            tables: vec![table(1, "t", &["a_rather_long_column_name"])],
            foreign_keys: Vec::new(),
        };
        let layout = layout(&model, &METRICS);
        let chars = "a_rather_long_column_name".len() + "integer".len() + KEY_CHARS;
        assert!(chars > 1 + EXPAND_CHARS);
        assert_eq!(layout.boxes[0].w, count(chars) * 8. + 20.);
    }

    #[test]
    fn a_dragged_box_turns_its_lines_around() {
        let model = shop();
        let mut boxes = layout(&model, &METRICS).boxes;
        // Move customers (the parent) to the right of orders.
        boxes[1].x = boxes[2].x + boxes[2].w + 50.;
        let edge = edges(&model, &boxes, &METRICS)[0];
        assert_eq!((edge.from_side, edge.to_side), (Side::Right, Side::Left));
        assert_eq!(edge.to.0, boxes[1].x);
        // Directly above it, they overlap horizontally: loop on the right.
        boxes[1].x = boxes[0].x;
        let edge = edges(&model, &boxes, &METRICS)[0];
        assert_eq!((edge.from_side, edge.to_side), (Side::Right, Side::Right));
    }

    #[test]
    fn a_placed_box_sits_beside_its_anchor_clear_of_others() {
        let rect = |x, y, w, h| Rect { x, y, w, h };
        let anchor = rect(100., 100., 80., 60.);
        let placed = place_beside(anchor, Side::Right, (50., 40.), &[anchor], 20.);
        assert_eq!(placed, rect(200., 100., 50., 40.));
        let placed = place_beside(anchor, Side::Left, (50., 40.), &[anchor], 20.);
        assert_eq!(placed, rect(30., 100., 50., 40.));
        // Something already there pushes it down past it.
        let taken = [anchor, rect(200., 90., 50., 100.)];
        let placed = place_beside(anchor, Side::Right, (50., 40.), &taken, 20.);
        assert_eq!(placed, rect(200., 210., 50., 40.));
    }

    #[test]
    fn an_unjoined_box_goes_right_of_everything_level_with_the_top() {
        let rect = |x, y, w, h| Rect { x, y, w, h };
        let taken = [rect(0., 50., 80., 60.), rect(200., 120., 100., 40.)];
        assert_eq!(
            place_apart((50., 40.), &taken, 20.),
            rect(320., 50., 50., 40.)
        );
        assert_eq!(place_apart((50., 40.), &[], 20.), rect(0., 0., 50., 40.));
    }

    #[test]
    fn reveal_pans_just_enough_to_show_an_area() {
        let area = Rect {
            x: 500.,
            y: 10.,
            w: 100.,
            h: 50.,
        };
        // Past the right edge: pan left until it clears the margin.
        let mut view = Viewport::default();
        view.reveal(area, (400., 300.), 20.);
        assert_eq!(view.pan, (-220., 10.));
        // Already in view: nothing moves.
        let before = view;
        view.reveal(area, (400., 300.), 20.);
        assert_eq!(view, before);
        // Wider than the pane: its left edge wins.
        let mut view = Viewport::default();
        view.reveal(Rect { w: 1000., ..area }, (400., 300.), 20.);
        assert_eq!(view.pan.0, -480.);
    }

    #[test]
    fn link_only_tables_become_tags_beside_each_table_that_uses_them() {
        use super::super::LinkTable;
        // orders and invoices both reference the `status` classifier (9),
        // and the `audit` log (8) references orders.
        let mut model = DataModel {
            links: vec![
                LinkTable {
                    oid: 9,
                    schema: "app".into(),
                    name: "status".into(),
                },
                LinkTable {
                    oid: 8,
                    schema: "log".into(),
                    name: "audit".into(),
                },
            ],
            tables: vec![
                table(2, "orders", &["id", "status_id"]),
                table(4, "invoices", &["id", "status_id"]),
            ],
            foreign_keys: vec![fk(2, 2, 9), fk(4, 2, 9), fk(8, 1, 2)],
        };
        model.foreign_keys[1].unique = true;
        let layout = layout(&model, &METRICS);
        // The classifier does not join the two tables into one layer chain.
        assert_eq!(layout.edges, Vec::new());
        let tags = tags(&model, &layout.boxes, &METRICS);
        assert_eq!(tags.len(), 3);
        let orders = layout.boxes[0];

        let status = &tags[0];
        assert_eq!((status.oid, status.label.as_str()), (9, "status"));
        assert!(status.rect.x + status.rect.w < orders.x);
        assert_eq!(status.edge.from, (orders.x, orders.y + 24. + 20. + 10.));
        assert!(status.edge.many);
        assert!(!tags[1].edge.many);

        // Another schema is named; a key held by the link-only table goes
        // on the right, from the tag to the referenced row.
        let audit = &tags[2];
        assert_eq!(audit.label, "log.audit");
        assert!(audit.rect.x > orders.x + orders.w);
        assert_eq!(audit.edge.to, (orders.x + orders.w, orders.y + 24. + 10.));
        assert_eq!(audit.edge.from.0, audit.rect.x);
    }

    #[test]
    fn tags_on_one_row_stack() {
        use super::super::LinkTable;
        let link = |oid, name: &str| LinkTable {
            oid,
            schema: "app".into(),
            name: name.into(),
        };
        let model = DataModel {
            links: vec![link(8, "a"), link(9, "b")],
            tables: vec![table(1, "t", &["id"])],
            foreign_keys: vec![fk(8, 1, 1), fk(9, 1, 1)],
        };
        let boxes = layout(&model, &METRICS).boxes;
        let tags = tags(&model, &boxes, &METRICS);
        assert_eq!(tags[1].rect.y, tags[0].rect.y + 24.);
    }

    #[test]
    fn extent_covers_every_box() {
        let boxes = [
            Rect {
                x: 10.,
                y: 10.,
                w: 100.,
                h: 50.,
            },
            Rect {
                x: 200.,
                y: -5.,
                w: 40.,
                h: 200.,
            },
        ];
        let area = extent(&boxes, 10.);
        assert_eq!(
            area,
            Rect {
                x: 0.,
                y: -15.,
                w: 250.,
                h: 220.
            }
        );
        assert_eq!(extent(&[], 10.).w, 0.);
    }

    #[test]
    fn zooming_keeps_the_point_under_the_cursor() {
        let mut view = Viewport {
            pan: (30., -20.),
            zoom: 1.,
        };
        let at = (200., 120.);
        let under = view.to_diagram(at);
        view.zoom_at(at, 2.);
        assert_eq!(view.zoom, 2.);
        assert_eq!(view.to_screen(under), at);
        view.zoom_at(at, 100.);
        assert_eq!(view.zoom, Viewport::MAX_ZOOM);
    }

    #[test]
    fn fit_shrinks_to_the_pane_and_centres() {
        let area = |x, y, w, h| Rect { x, y, w, h };
        let view = Viewport::fit(area(0., 0., 1000., 400.), (500., 400.));
        assert_eq!(view.zoom, 0.5);
        assert_eq!(view.pan, (0., 100.));
        // Never enlarged past 1:1.
        let view = Viewport::fit(area(0., 0., 100., 100.), (500., 300.));
        assert_eq!(view.zoom, 1.);
        assert_eq!(view.pan, (200., 100.));
        // An area left of the origin is moved into view.
        let view = Viewport::fit(area(-100., 0., 100., 100.), (500., 300.));
        assert_eq!(view.to_screen((-100., 0.)), (200., 100.));
        assert_eq!(
            Viewport::fit(area(0., 0., 0., 0.), (500., 300.)),
            Viewport::default()
        );
    }

    #[test]
    fn an_empty_model_lays_out_to_nothing() {
        let model = DataModel {
            links: Vec::new(),
            tables: Vec::new(),
            foreign_keys: Vec::new(),
        };
        let layout = layout(&model, &METRICS);
        assert_eq!(layout.boxes, Vec::new());
        assert_eq!(layout.edges, Vec::new());
    }
}
