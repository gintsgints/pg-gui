use std::collections::{BTreeSet, HashMap};

use gpui::{
    App, ClickEvent, Context, Div, FontId, InteractiveElement as _, IntoElement, Modifiers,
    MouseButton, MouseDownEvent, ParentElement as _, Pixels, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, font, prelude::FluentBuilder as _,
    px,
};
use gpui_component::{
    ActiveTheme as _,
    table::{Column, TableDelegate, TableState},
};

/// Rows measured to size a column, the header counting as one of them:
/// the name plus the first four values. A wider value further down is
/// clipped instead of re-flowing the whole table mid-scroll.
const SAMPLE_ROWS: usize = 5;
/// Both horizontal cell paddings (`Size::Medium`), which sit inside the
/// column's width.
const CELL_PADDING: Pixels = px(16.);
/// Breathing room beyond the padding, so a value never runs up against
/// the column's resize edge.
const CELL_GUTTER: Pixels = px(12.);
/// Floor for a column of one-character values, leaving its header
/// readable and its resize edge grabbable.
const MIN_COL_WIDTH: Pixels = px(48.);
/// Keeps one long text/JSON column from pushing the rest off-screen.
const MAX_COL_WIDTH: Pixels = px(450.);
/// A set with fewer columns than this leaves an empty strip beside it
/// that reads as a rendering fault, so its columns share the spare
/// width out. Wider sets keep their fitted widths and scroll.
const STRETCH_MAX_COLS: usize = 5;
/// Held back from the viewport so a stretched row never rounds its way
/// into a horizontal scrollbar.
const STRETCH_SLACK: Pixels = px(2.);
/// Anything longer is past `MAX_COL_WIDTH` regardless, so only this much
/// of a value is measured.
const MEASURE_CHARS: usize = 120;
/// How many rows short of the last fetched one the grid starts fetching
/// the next batch, so scrolling meets rows that are already there.
const PREFETCH_ROWS: usize = 50;
/// What a SQL NULL renders (and therefore measures) as.
const NULL_TEXT: &str = "NULL";
/// Space left of the widest row number in the gutter.
const ROW_NUMBER_PAD_LEFT: Pixels = px(2.);
/// Space between a row number and the gutter's border.
const ROW_NUMBER_PAD_RIGHT: Pixels = px(4.);
/// Row numbers draw at `text_xs`, three quarters of a rem.
const ROW_NUMBER_SCALE: f32 = 0.75;
/// The row-number gutter's index in the grid: a column pinned to the left
/// edge, before every column of the result set, standing in for the
/// table's own row header (which has no room for text, so it is hidden).
const ROW_NUMBER_COL: usize = 0;

/// Measures cell text in the font a table cell draws with.
///
/// Widths are summed per character rather than shaped as a line: full
/// shaping lives on `WindowTextSystem`, and the delegate is fed from
/// paths that carry no `Window` (a result arriving on a background tab,
/// say). The sum ignores kerning and ligatures, which for sizing is
/// within a pixel or two and always under the padding slack.
/// Per-character widths are cached — a result set's cells draw from a
/// handful of distinct characters.
struct CellMetrics {
    font_id: FontId,
    font_size: Pixels,
    /// Width used for a character the font has no glyph for.
    fallback: Pixels,
    widths: HashMap<char, Pixels>,
}

impl CellMetrics {
    fn new(cx: &App) -> Self {
        // A cell sets no text size of its own, so it draws at the root's
        // default of one rem, which `Root` sets from the theme.
        Self::scaled(1., cx)
    }

    /// Metrics for text drawn at `scale` rem.
    fn scaled(scale: f32, cx: &App) -> Self {
        let text_system = cx.text_system();
        let font_id = text_system.resolve_font(&font(cx.theme().font_family.clone()));
        let font_size = cx.theme().font_size * scale;
        let fallback = text_system
            .ch_advance(font_id, font_size)
            .unwrap_or(font_size);
        Self {
            font_id,
            font_size,
            fallback,
            widths: HashMap::new(),
        }
    }

    fn char_width(&mut self, ch: char, cx: &App) -> Pixels {
        if let Some(width) = self.widths.get(&ch) {
            return *width;
        }
        let width = cx
            .text_system()
            .advance(self.font_id, self.font_size, ch)
            .map_or(self.fallback, |advance| advance.width);
        self.widths.insert(ch, width);
        width
    }

    /// The drawn width of `text` in a cell.
    fn text_width(&mut self, text: &str, cx: &App) -> Pixels {
        text.chars()
            .take(MEASURE_CHARS)
            .map(|ch| self.char_width(ch, cx))
            .sum()
    }
}

/// What a left click on a row does to the multi-row selection, resolved
/// from its modifiers up front because which key is "secondary" (cmd or
/// ctrl) is a question for the running `App`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowClick {
    Plain,
    Extend,
    Toggle,
}

impl RowClick {
    fn from_modifiers(modifiers: Modifiers, cx: &App) -> Self {
        if modifiers.shift {
            Self::Extend
        } else if modifiers.secondary(cx) {
            Self::Toggle
        } else {
            Self::Plain
        }
    }
}

/// Starts fetching the next batch of rows.
pub type FetchMore = Box<dyn Fn(&mut Window, &mut App)>;

/// How the grid reaches past the rows it holds: whether the result set has
/// more on the server, and how to start fetching it. Supplied by the owner
/// of the table, which owns the cursor too.
pub struct MoreRows {
    pub available: Box<dyn Fn(&App) -> bool>,
    pub fetch: FetchMore,
}

/// Table delegate holding the current query result set as one continuous
/// grid, which grows as the cursor behind it is read on.
#[derive(Default)]
pub struct ResultsDelegate {
    /// The result set's own columns; the grid draws them after
    /// [`ROW_NUMBER_COL`], so a grid column index is one past these.
    columns: Vec<Column>,
    /// The row-number gutter, sized to the largest number it shows.
    row_numbers: Column,
    /// Each column's measured content width, kept apart from the width
    /// it draws at so stretching stays idempotent and reversible.
    fitted: Vec<Pixels>,
    /// Width of the table's column viewport, as of the last frame.
    viewport: Pixels,
    rows: Vec<Vec<Option<String>>>,
    /// Rows picked with shift/cmd-click or select-all, as indices into the
    /// result set. The table itself selects one row or cell at a time;
    /// this set lives beside that selection and is painted by `render_tr`.
    selected_rows: BTreeSet<usize>,
    /// Where a shift-click range starts: the row last clicked without
    /// shift, as a result-set index.
    anchor: Option<usize>,
    /// Scrolling to within [`PREFETCH_ROWS`] of the last row fetches the
    /// next batch through this, as Fetch More would.
    more: Option<MoreRows>,
}

impl ResultsDelegate {
    /// Fetch the next batch automatically as the grid is scrolled towards
    /// its last row.
    #[must_use]
    pub fn with_more_rows(mut self, more: MoreRows) -> Self {
        self.more = Some(more);
        self
    }

    pub fn set_data(&mut self, columns: Vec<String>, rows: Vec<Vec<Option<String>>>, cx: &App) {
        self.columns = columns
            .into_iter()
            .enumerate()
            .map(|(ix, name)| Column::new(format!("col-{ix}"), name))
            .collect();
        self.rows = rows;
        self.selected_rows.clear();
        self.anchor = None;
        self.measure_columns(false, cx);
    }

    /// Fit the row-number gutter to the widest number it shows, i.e. to
    /// the digit count of the last row's number.
    fn measure_row_numbers(&mut self, cx: &App) {
        let digits = self.rows.len().max(1).to_string().len();
        let width = CellMetrics::scaled(ROW_NUMBER_SCALE, cx).text_width(&"0".repeat(digits), cx);
        self.row_numbers = Column::new("row-number", "")
            .fixed_left()
            .p_0()
            .selectable(false)
            .resizable(false)
            .movable(false)
            .width(ROW_NUMBER_PAD_LEFT + width + ROW_NUMBER_PAD_RIGHT);
    }

    /// Append a fetched batch to the end of the current result set; the
    /// scroll position stays where the user has it.
    pub fn append_rows(&mut self, rows: Vec<Vec<Option<String>>>, cx: &App) {
        // A set shorter than the sample was sized on an incomplete one, so
        // the fetched rows can still widen a column.
        let undersampled = self.rows.len() < SAMPLE_ROWS - 1;
        self.rows.extend(rows);
        if undersampled {
            self.measure_columns(true, cx);
        } else {
            self.measure_row_numbers(cx);
        }
    }

    /// Fit every column to its header and its sampled values.
    /// `grow_only` keeps a column from narrowing under the user's eyes
    /// while a run is still feeding it rows; a zoom re-fits both ways.
    pub fn measure_columns(&mut self, grow_only: bool, cx: &App) {
        let mut metrics = CellMetrics::new(cx);
        self.fitted = self
            .columns
            .iter()
            .enumerate()
            .map(|(ix, col)| {
                let fitted = self.fitted_width(ix, &col.name, &mut metrics, cx);
                match self.fitted.get(ix) {
                    Some(previous) if grow_only => fitted.max(*previous),
                    _ => fitted,
                }
            })
            .collect();
        self.measure_row_numbers(cx);
        self.apply_widths();
    }

    /// Record the width the table's columns are drawn into. Returns
    /// whether that changed the column widths, i.e. whether the caller
    /// owes the table a refresh.
    pub fn set_viewport(&mut self, viewport: Pixels) -> bool {
        if (viewport - self.viewport).abs() < px(1.) {
            return false;
        }
        self.viewport = viewport;
        self.apply_widths();
        true
    }

    /// Draw the columns at their fitted widths, or — for a set narrow
    /// enough to leave a gap — at those widths scaled up in proportion
    /// until they fill the viewport.
    fn apply_widths(&mut self) {
        let total: Pixels = self.fitted.iter().copied().sum();
        let target = self.viewport - STRETCH_SLACK;
        let scale = if self.columns.len() < STRETCH_MAX_COLS && total > px(0.) && total < target {
            target / total
        } else {
            1.
        };
        for (col, fitted) in self.columns.iter_mut().zip(&self.fitted) {
            col.width = *fitted * scale;
        }
    }

    /// The width that fits `name` and the sampled values of column
    /// `col_ix` — [`SAMPLE_ROWS`] rows counting the header — clamped to
    /// the drawable range.
    fn fitted_width(
        &self,
        col_ix: usize,
        name: &str,
        metrics: &mut CellMetrics,
        cx: &App,
    ) -> Pixels {
        let mut width = metrics.text_width(name, cx);
        for row in self.rows.iter().take(SAMPLE_ROWS - 1) {
            let text = row
                .get(col_ix)
                .and_then(Option::as_deref)
                .unwrap_or(NULL_TEXT);
            width = width.max(metrics.text_width(text, cx));
        }
        (width + CELL_PADDING + CELL_GUTTER).clamp(MIN_COL_WIDTH, MAX_COL_WIDTH)
    }

    pub fn total_rows(&self) -> usize {
        self.rows.len()
    }

    /// Update the row selection for a left mouse-down on `row`:
    /// shift takes the range from the anchor, cmd/ctrl
    /// toggles the row, and a plain click drops the selection back to the
    /// table's own single row/cell and re-anchors.
    fn click_row(&mut self, row: usize, click: RowClick) {
        if row >= self.rows.len() {
            return;
        }
        if click == RowClick::Extend {
            let anchor = self.anchor.unwrap_or(row);
            self.selected_rows = (anchor.min(row)..=anchor.max(row)).collect();
            self.anchor = Some(anchor);
        } else if click == RowClick::Toggle {
            // The plainly clicked row the toggle starts from counts as
            // picked, as it does in a file list.
            if self.selected_rows.is_empty()
                && let Some(anchor) = self.anchor
            {
                self.selected_rows.insert(anchor);
            }
            if !self.selected_rows.remove(&row) {
                self.selected_rows.insert(row);
            }
            self.anchor = Some(row);
        } else {
            self.selected_rows.clear();
            self.anchor = Some(row);
        }
    }

    /// Select every row of the result set.
    pub fn select_all_rows(&mut self) {
        self.selected_rows = (0..self.rows.len()).collect();
    }

    /// Drop the multi-row selection. Returns whether there was one.
    pub fn clear_row_selection(&mut self) -> bool {
        let had = !self.selected_rows.is_empty();
        self.selected_rows.clear();
        had
    }

    pub fn selected_row_count(&self) -> usize {
        self.selected_rows.len()
    }

    /// The selected rows as copy text, in result-set order: one line per
    /// row, cells joined by tabs (NULL as the empty string, as
    /// `cell_text` has it). When every row is selected — the whole table,
    /// as cmd-a picks it — the column names head the text as a line of
    /// their own (issue #40), so it pastes into a spreadsheet as a table.
    /// `None` when no rows are selected.
    pub fn selected_rows_text(&self) -> Option<String> {
        if self.selected_rows.is_empty() {
            return None;
        }
        let header = (self.selected_rows.len() == self.rows.len()).then(|| {
            self.columns
                .iter()
                .map(|col| col.name.as_ref())
                .collect::<Vec<&str>>()
                .join("\t")
        });
        let rows = self
            .selected_rows
            .iter()
            .filter_map(|&row| self.rows.get(row))
            .map(|row| {
                row.iter()
                    .map(|value| value.as_deref().unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("\t")
            });
        Some(
            header
                .into_iter()
                .chain(rows)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    /// The grid's columns that hold the result set's values, i.e. all but
    /// the row-number column.
    pub fn value_columns(&self) -> std::ops::Range<usize> {
        ROW_NUMBER_COL + 1..ROW_NUMBER_COL + 1 + self.columns.len()
    }

    /// The value of the cell at grid column `col_ix`, `None` for a SQL
    /// NULL (or a row/column outside the result set, the row-number
    /// column included).
    fn cell_value(&self, row_ix: usize, col_ix: usize) -> Option<String> {
        let col_ix = col_ix.checked_sub(ROW_NUMBER_COL + 1)?;
        self.rows
            .get(row_ix)
            .and_then(|r| r.get(col_ix))
            .cloned()
            .flatten()
    }
}

impl ResultsDelegate {
    /// A row's number in the gutter, drawn like the table's own row header:
    /// a plain click selects the row (shift/cmd-clicks are `render_tr`'s).
    fn render_row_number(row_ix: usize, cx: &mut Context<TableState<Self>>) -> Stateful<Div> {
        div()
            .id(("row-number", row_ix))
            .size_full()
            .flex()
            .items_center()
            .justify_end()
            .pl(ROW_NUMBER_PAD_LEFT)
            .pr(ROW_NUMBER_PAD_RIGHT)
            .text_xs()
            .bg(cx.theme().tokens.table_head)
            .text_color(cx.theme().muted_foreground)
            .child((row_ix + 1).to_string())
            .on_click(cx.listener(move |table, event: &ClickEvent, _, cx| {
                cx.stop_propagation();
                let modifiers = event.modifiers();
                if !(modifiers.shift || modifiers.secondary(cx)) {
                    table.set_selected_row(row_ix, cx);
                }
            }))
    }
}

impl TableDelegate for ResultsDelegate {
    /// The result set's columns plus the row numbers, which a set with no
    /// columns (nothing run yet, or a command) leaves out with the rest.
    fn columns_count(&self, _: &App) -> usize {
        if self.columns.is_empty() {
            0
        } else {
            self.columns.len() + 1
        }
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        if col_ix == ROW_NUMBER_COL {
            self.row_numbers.clone()
        } else {
            self.columns[col_ix - 1].clone()
        }
    }

    /// A click on the header's top-left corner — the row-number gutter's
    /// head, left of the columns' viewport — selects every row, as in a
    /// spreadsheet. The table draws that corner without a click handler of
    /// its own, so it is found by position on the header row instead.
    fn render_header(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        div().id("header").on_mouse_down(
            MouseButton::Left,
            cx.listener(|table, event: &MouseDownEvent, _, cx| {
                let columns_left = table.horizontal_scroll_handle.bounds().origin.x;
                if event.position.x < columns_left {
                    table.delegate_mut().select_all_rows();
                    cx.notify();
                }
            }),
        )
    }

    /// Paints rows of the multi-row selection and feeds left mouse-downs
    /// (which bubble up from the cells and the row header alike) to
    /// `click_row`, since the table's own click handling ignores modifiers.
    fn render_tr(
        &mut self,
        row_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let selected = self.selected_rows.contains(&row_ix);
        div()
            .id(("row", row_ix))
            .when(selected, |tr| tr.bg(cx.theme().tokens.table_active))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |table, event: &MouseDownEvent, _, cx| {
                    let click = RowClick::from_modifiers(event.modifiers, cx);
                    table.delegate_mut().click_row(row_ix, click);
                    cx.notify();
                }),
            )
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if col_ix == ROW_NUMBER_COL {
            return Self::render_row_number(row_ix, cx).into_any_element();
        }
        match self.cell_value(row_ix, col_ix) {
            Some(v) => div().child(v),
            None => div().text_color(cx.theme().muted_foreground).child("NULL"),
        }
        .into_any_element()
    }

    fn has_more(&self, cx: &App) -> bool {
        self.more.as_ref().is_some_and(|more| (more.available)(cx))
    }

    fn load_more_threshold(&self) -> usize {
        PREFETCH_ROWS
    }

    fn load_more(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if let Some(more) = &self.more {
            (more.fetch)(window, cx);
        }
    }

    /// Copy/export text of a cell. A NULL copies as the empty string, so a
    /// pasted value is the value itself and never the word "NULL".
    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        self.cell_value(row_ix, col_ix).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delegate(rows: usize) -> ResultsDelegate {
        ResultsDelegate {
            rows: (0..rows)
                .map(|ix| vec![Some(ix.to_string()), None])
                .collect(),
            ..ResultsDelegate::default()
        }
    }

    fn selected(delegate: &ResultsDelegate) -> Vec<usize> {
        delegate.selected_rows.iter().copied().collect()
    }

    #[test]
    fn shift_click_takes_range_from_anchor() {
        let mut delegate = delegate(10);
        delegate.click_row(5, RowClick::Plain);
        assert_eq!(selected(&delegate), Vec::<usize>::new());
        delegate.click_row(2, RowClick::Extend);
        assert_eq!(selected(&delegate), [2, 3, 4, 5]);
        delegate.click_row(7, RowClick::Extend);
        assert_eq!(selected(&delegate), [5, 6, 7]);
    }

    #[test]
    fn secondary_click_toggles_and_keeps_anchor_row() {
        let mut delegate = delegate(10);
        delegate.click_row(1, RowClick::Plain);
        delegate.click_row(4, RowClick::Toggle);
        assert_eq!(selected(&delegate), [1, 4]);
        delegate.click_row(1, RowClick::Toggle);
        assert_eq!(selected(&delegate), [4]);
        delegate.click_row(0, RowClick::Plain);
        assert_eq!(selected(&delegate), Vec::<usize>::new());
    }

    #[test]
    fn row_numbers_come_before_the_values() {
        let mut delegate = delegate(3);
        delegate.columns = vec![Column::new("a", "a"), Column::new("b", "b")];
        assert_eq!(delegate.value_columns(), 1..3);
        assert_eq!(delegate.cell_value(2, ROW_NUMBER_COL), None);
        assert_eq!(delegate.cell_value(2, 1).as_deref(), Some("2"));
        assert_eq!(delegate.cell_value(2, 2), None);
    }

    #[test]
    fn select_all_copies_every_row() {
        let mut delegate = delegate(5);
        delegate.click_row(1, RowClick::Plain);
        delegate.click_row(3, RowClick::Extend);
        assert_eq!(selected(&delegate), [1, 2, 3]);
        // A click past the last row is ignored.
        delegate.click_row(7, RowClick::Plain);
        assert_eq!(selected(&delegate), [1, 2, 3]);

        // A partial selection copies the rows alone.
        assert_eq!(
            delegate.selected_rows_text().as_deref(),
            Some("1\t\n2\t\n3\t")
        );

        // The whole table copies with its column names on top.
        delegate.columns = vec![Column::new("col-0", "a"), Column::new("col-1", "b")];
        delegate.select_all_rows();
        assert_eq!(delegate.selected_row_count(), 5);
        assert_eq!(
            delegate.selected_rows_text().as_deref(),
            Some("a\tb\n0\t\n1\t\n2\t\n3\t\n4\t")
        );
        assert!(delegate.clear_row_selection());
        assert_eq!(delegate.selected_rows_text(), None);
    }
}
