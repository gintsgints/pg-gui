//! The Model view's "Add table…" picker: a searchable list of the
//! connection's tables, those a foreign key joins to the drawing first.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    App, Context, IntoElement, ParentElement as _, SharedString, Styled as _, Task, Window, div,
};
use gpui_component::{
    ActiveTheme as _, IndexPath, h_flex,
    list::{ListDelegate, ListItem, ListState},
};

use crate::data_model::TableRef;

/// One table the picker offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct Candidate {
    pub(in crate::app) schema: String,
    pub(in crate::app) name: String,
    /// What it already is to the drawing, shown beside it: link only, or
    /// how many drawn tables a foreign key joins it to.
    note: Option<SharedString>,
    /// `schema.name`, lowercased, what a query matches against.
    key: String,
}

/// A titled group of candidates.
type Section = (SharedString, Vec<Candidate>);

/// What the picker calls with the table picked.
type OnPick = Rc<dyn Fn(&Candidate, &mut Window, &mut App)>;

/// What the drawing already holds, by oid: its drawn tables, its link-only
/// ones, and for every undrawn neighbour how many drawn tables it joins.
pub(in crate::app) struct Drawn {
    pub(in crate::app) tables: Vec<u32>,
    pub(in crate::app) links: Vec<u32>,
    pub(in crate::app) joined: HashMap<u32, usize>,
}

/// `tables` grouped for the picker: those the drawing already uses as a
/// link or a foreign key joins to it first, then the rest; the drawn
/// tables are left out. Each group keeps `tables`' order.
pub(in crate::app) fn sections(tables: Vec<TableRef>, drawn: &Drawn) -> Vec<Section> {
    let mut near = Vec::new();
    let mut other = Vec::new();
    for table in tables {
        if drawn.tables.contains(&table.oid) {
            continue;
        }
        let note = if drawn.links.contains(&table.oid) {
            Some("link only".into())
        } else {
            drawn.joined.get(&table.oid).map(|&n| {
                let tables = if n == 1 { "table" } else { "tables" };
                format!("joined to {n} drawn {tables}").into()
            })
        };
        let candidate = Candidate {
            key: format!("{}.{}", table.schema, table.name).to_lowercase(),
            schema: table.schema,
            name: table.name,
            note: note.clone(),
        };
        if note.is_some() {
            near.push(candidate);
        } else {
            other.push(candidate);
        }
    }
    [
        ("Joined to the drawing".into(), near),
        ("Other tables".into(), other),
    ]
    .into_iter()
    .filter(|(_, entries)| !entries.is_empty())
    .collect()
}

/// Whether every whitespace-separated word of `query` occurs in the
/// candidate's `schema.name`, ignoring case.
fn matches(candidate: &Candidate, query: &str) -> bool {
    query
        .to_lowercase()
        .split_whitespace()
        .all(|word| candidate.key.contains(word))
}

pub(in crate::app) struct TablePicker {
    all: Vec<Section>,
    filtered: Vec<Section>,
    selected: Option<IndexPath>,
    on_pick: OnPick,
}

impl TablePicker {
    pub(in crate::app) fn new(
        sections: Vec<Section>,
        on_pick: impl Fn(&Candidate, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            filtered: sections.clone(),
            all: sections,
            selected: Some(IndexPath::default()),
            on_pick: Rc::new(on_pick),
        }
    }

    fn filter(&mut self, query: &str) {
        self.filtered = self
            .all
            .iter()
            .map(|(label, entries)| {
                let kept = entries
                    .iter()
                    .filter(|c| matches(c, query))
                    .cloned()
                    .collect();
                (label.clone(), kept)
            })
            .filter(|(_, entries): &Section| !entries.is_empty())
            .collect();
        self.selected = (!self.filtered.is_empty()).then(IndexPath::default);
    }

    fn entry(&self, ix: IndexPath) -> Option<&Candidate> {
        self.filtered.get(ix.section)?.1.get(ix.row)
    }
}

impl ListDelegate for TablePicker {
    type Item = ListItem;

    fn sections_count(&self, _: &App) -> usize {
        self.filtered.len()
    }

    fn items_count(&self, section: usize, _: &App) -> usize {
        self.filtered.get(section).map_or(0, |(_, e)| e.len())
    }

    fn perform_search(
        &mut self,
        query: &str,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        self.filter(query);
        Task::ready(())
    }

    fn render_section_header(
        &mut self,
        section: usize,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<impl IntoElement> {
        let (label, _) = self.filtered.get(section)?;
        Some(
            h_flex()
                .px_3()
                .py_1()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(label.clone()),
        )
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let candidate = self.entry(ix)?;
        let muted = cx.theme().muted_foreground;
        Some(
            ListItem::new(ix).selected(self.selected == Some(ix)).child(
                h_flex()
                    .py_1()
                    .gap_2()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .child(format!("{}.{}", candidate.schema, candidate.name)),
                    )
                    .children(
                        candidate
                            .note
                            .clone()
                            .map(|note| div().text_xs().text_color(muted).child(note)),
                    ),
            ),
        )
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> impl IntoElement {
        h_flex()
            .size_full()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child("No other tables match")
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix;
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(candidate) = self.selected.and_then(|ix| self.entry(ix)).cloned() else {
            return;
        };
        (self.on_pick)(&candidate, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(oid: u32, schema: &str, name: &str) -> TableRef {
        TableRef {
            oid,
            schema: schema.into(),
            name: name.into(),
        }
    }

    fn names(section: &Section) -> Vec<String> {
        section
            .1
            .iter()
            .map(|c| format!("{}.{}", c.schema, c.name))
            .collect()
    }

    #[test]
    fn joined_and_link_only_tables_come_first_and_drawn_ones_are_left_out() {
        let tables = vec![
            table(1, "app", "audit"),
            table(2, "app", "customers"),
            table(3, "app", "orders"),
            table(4, "app", "status"),
            table(5, "app", "zones"),
        ];
        let drawn = Drawn {
            tables: vec![3],
            links: vec![4],
            joined: HashMap::from([(2, 1), (5, 2)]),
        };
        let sections = sections(tables, &drawn);
        assert_eq!(sections.len(), 2);
        assert_eq!(
            names(&sections[0]),
            ["app.customers", "app.status", "app.zones"]
        );
        let notes: Vec<_> = sections[0].1.iter().map(|c| c.note.clone()).collect();
        assert_eq!(
            notes,
            [
                Some("joined to 1 drawn table".into()),
                Some("link only".into()),
                Some("joined to 2 drawn tables".into()),
            ]
        );
        assert_eq!(names(&sections[1]), ["app.audit"]);
    }

    #[test]
    fn every_query_word_must_occur_in_the_qualified_name() {
        let drawn = Drawn {
            tables: Vec::new(),
            links: Vec::new(),
            joined: HashMap::new(),
        };
        let mut picker = TablePicker::new(
            sections(
                vec![
                    table(1, "app", "Order_Items"),
                    table(2, "billing", "orders"),
                ],
                &drawn,
            ),
            |_, _, _| {},
        );
        picker.filter("order ITEM");
        assert_eq!(names(&picker.filtered[0]), ["app.Order_Items"]);
        picker.filter("billing.");
        assert_eq!(names(&picker.filtered[0]), ["billing.orders"]);
        picker.filter("nothing");
        assert_eq!(picker.filtered.len(), 0);
        assert_eq!(picker.selected, None);
    }
}
