//! The object browser: the database panel's schema tree.

use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, div, px,
};
use gpui_component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::Input,
    list::ListItem,
    menu::{PopupMenu, PopupMenuItem},
    tree::tree,
    v_flex,
};
use gpui_kit_assets::IconName;

use crate::RefreshDbTree;
use crate::app::data_model::Output;
use crate::app::{DbSchemaLoad, PgGuiApp};
use crate::db_tree::{self, NodeKind};

impl PgGuiApp {
    /// The database object browser (left panel): a header with a system-schema
    /// toggle and refresh button, a filter box, and the lazily-loaded tree.
    pub(in crate::app) fn render_db_panel(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let header = h_flex()
            .px_2()
            .py_1()
            .gap_1()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .truncate()
                    .child("Database"),
            )
            .child(
                Checkbox::new("db-system")
                    .label("System")
                    .checked(self.show_system_schemas)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_system_schemas(cx))),
            )
            .child(
                Button::new("db-refresh")
                    .ghost()
                    .xsmall()
                    .tooltip("Refresh")
                    .label("↻")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.refresh_db_tree(&RefreshDbTree, window, cx);
                    })),
            );

        let filter = div()
            .px_1()
            .pb_1()
            .child(Input::new(&self.db_filter_input).xsmall().cleanable(true));

        v_flex()
            .size_full()
            .child(header)
            .child(filter)
            .child(div().flex_1().min_h(px(0.)).child(self.render_db_body(cx)))
    }

    /// The browser panel's body: one of the empty/error/loading placeholders,
    /// or the object tree itself.
    fn render_db_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let message = |text: &str, danger: bool| {
            let color = if danger {
                cx.theme().danger
            } else {
                cx.theme().muted_foreground
            };
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .p_4()
                .child(div().text_sm().text_color(color).child(text.to_string()))
                .into_any_element()
        };

        if self.config.connection_string.is_empty() {
            message("Not connected", false)
        } else if let DbSchemaLoad::Failed(err) = &self.db_schema_load {
            message(err, true)
        } else if matches!(self.db_schema_load, DbSchemaLoad::Loading) && self.db_nodes.is_empty() {
            message("Loading…", false)
        } else if self.db_nodes.is_empty() {
            message("No schemas", false)
        } else {
            let view = cx.entity();
            let menu_view = view.clone();
            div()
                .size_full()
                .px_1()
                .child(
                    tree(
                        &self.db_tree_state,
                        move |ix, entry, _selected, _window, cx| {
                            view.update(cx, |this, cx| {
                                let item = entry.item();
                                // A text glyph rather than an `IconName` SVG:
                                // an arrow for expandable nodes, blank for leaves.
                                // See `tree_row_action` for why a tree row keeps
                                // its element count down — the kind icon after
                                // it is the one SVG a row spends.
                                let glyph = if !entry.is_folder() {
                                    ""
                                } else if entry.is_expanded() {
                                    "▾"
                                } else {
                                    "▸"
                                };
                                let icon = this
                                    .db_kinds
                                    .get(&item.id)
                                    .and_then(|kind| kind_icon(*kind))
                                    .map(|icon| {
                                        Icon::new(icon)
                                            .xsmall()
                                            .flex_none()
                                            .text_color(cx.theme().muted_foreground)
                                    });
                                let label_row = h_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .w_4()
                                            .flex_none()
                                            .text_center()
                                            // Sidebar foreground, not muted: the
                                            // arrow is a single thin glyph and the
                                            // muted tone all but disappears on a
                                            // dark theme.
                                            .text_color(cx.theme().sidebar_foreground)
                                            .child(glyph),
                                    )
                                    .children(icon)
                                    .child(item.label.clone());
                                let list_item = ListItem::new(ix)
                                    .w_full()
                                    .h(Self::tree_row_height(cx))
                                    .rounded(cx.theme().radius)
                                    .px_2()
                                    .pl(px(14.) * entry.depth() + px(8.));
                                if entry.is_folder() {
                                    // Folders expand through the tree's own click
                                    // handling; only object leaves open.
                                    list_item.child(
                                        h_flex()
                                            .group("db-row")
                                            .w_full()
                                            .items_center()
                                            .child(Self::clip_label(label_row.flex_1()))
                                            .children(this.db_folder_actions(&item.id, cx)),
                                    )
                                } else {
                                    let list_item =
                                        list_item.child(Self::clip_label(label_row.w_full()));
                                    let id = item.id.clone();
                                    list_item.on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_db_object(&id, window, cx);
                                    }))
                                }
                            })
                        },
                    )
                    .context_menu(move |_, entry, menu, _, cx| {
                        Self::db_row_menu(&menu_view, &entry.item().id, menu, cx)
                    }),
                )
                .into_any_element()
        }
    }

    /// The hover actions on a folder row: a refresh that re-fetches the
    /// folder's contents so objects created since the last load appear, and
    /// on a table row a copy of the data model around it.
    fn db_folder_actions(
        &self,
        id: &SharedString,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::Stateful<gpui::Div>> {
        let mut actions = Vec::new();
        if self.db_kinds.get(id) == Some(&NodeKind::Table) {
            let model_id = id.clone();
            actions.push(Self::tree_row_action(
                SharedString::from(format!("db-model-{id}")),
                "db-row",
                "⇄",
                "Data Model\u{2026}",
                cx,
                cx.listener(move |this, _, window, cx| {
                    this.show_data_model_dialog(&model_id, window, cx);
                }),
            ));
        }
        let refresh_id = id.clone();
        actions.push(Self::tree_row_action(
            SharedString::from(format!("db-refresh-{id}")),
            "db-row",
            "↻",
            "Refresh",
            cx,
            cx.listener(move |this, _, _, cx| this.refresh_db_node(refresh_id.clone(), cx)),
        ));
        actions
    }

    /// The right-click menu of a browser row: the data model items on a
    /// table, and Refresh on every folder. An object leaf gets none.
    fn db_row_menu(view: &Entity<Self>, id: &SharedString, menu: PopupMenu, cx: &App) -> PopupMenu {
        let Some(node) = db_tree::find(&view.read(cx).db_nodes, id) else {
            return menu;
        };
        if node.is_leaf() {
            return menu;
        }
        let menu = if node.kind == NodeKind::Table {
            let (dialog, draw, copy, add) =
                (view.clone(), view.clone(), view.clone(), view.clone());
            let (dialog_id, draw_id, copy_id) = (id.clone(), id.clone(), id.clone());
            let (schema, table) = (node.schema.to_string(), node.object.to_string());
            let can_add = view.read(cx).has_active_diagram();
            menu.item(
                PopupMenuItem::new("Data Model\u{2026}").on_click(move |_, window, cx| {
                    dialog.update(cx, |this, cx| {
                        this.show_data_model_dialog(&dialog_id, window, cx);
                    });
                }),
            )
            .item(
                PopupMenuItem::new("Draw Data Model").on_click(move |_, _, cx| {
                    draw.update(cx, |this, cx| {
                        this.quick_data_model(&draw_id, Output::Draw, cx);
                    });
                }),
            )
            .item(
                PopupMenuItem::new("Copy Data Model as Mermaid").on_click(move |_, _, cx| {
                    copy.update(cx, |this, cx| {
                        this.quick_data_model(&copy_id, Output::Copy, cx);
                    });
                }),
            )
            // Into the drawing in the active tab; disabled while there is
            // none (or it was read from another connection).
            .item(
                PopupMenuItem::new("Add to Data Model")
                    .disabled(!can_add)
                    .on_click(move |_, _, cx| {
                        let (schema, table) = (schema.clone(), table.clone());
                        add.update(cx, |this, cx| this.add_to_diagram(schema, table, cx));
                    }),
            )
            .separator()
        } else {
            menu
        };
        let (refresh, refresh_id) = (view.clone(), id.clone());
        menu.item(PopupMenuItem::new("Refresh").on_click(move |_, _, cx| {
            refresh.update(cx, |this, cx| this.refresh_db_node(refresh_id.clone(), cx));
        }))
    }
}

/// The icon a browser row of `kind` draws before its label: a schema, a
/// table, a table's Definition, and an object-type folder, which draws the
/// icon of the objects it holds. Object leaves draw none.
fn kind_icon(kind: NodeKind) -> Option<IconName> {
    Some(match kind {
        NodeKind::Schema => IconName::Database,
        NodeKind::TablesFolder | NodeKind::Table => IconName::Table,
        NodeKind::TableDefinition => IconName::FileCode,
        NodeKind::ViewsFolder => IconName::Eye,
        NodeKind::MatViewsFolder => IconName::Layers,
        NodeKind::FunctionsFolder => IconName::SquareFunction,
        NodeKind::SequencesFolder => IconName::ListOrdered,
        NodeKind::TypesFolder => IconName::Type,
        NodeKind::IndexesFolder => IconName::ArrowDownAZ,
        NodeKind::ConstraintsFolder => IconName::KeyRound,
        NodeKind::TriggersFolder => IconName::Zap,
        NodeKind::ColumnsFolder => IconName::Columns3,
        NodeKind::View
        | NodeKind::MatView
        | NodeKind::Function
        | NodeKind::Sequence
        | NodeKind::Type
        | NodeKind::Index
        | NodeKind::Constraint
        | NodeKind::Trigger
        | NodeKind::Column => return None,
    })
}
