//! Data model export: the tables a table's foreign keys connect it to, copied
//! as a Mermaid `erDiagram` (see [`crate::data_model`]).

use gpui::{AppContext as _, ClipboardItem, Context, SharedString};

use crate::app::PgGuiApp;
use crate::{data_model, db, db_tree};

/// How many foreign-key hops from the chosen table the model reaches.
const DEPTH: usize = 1;

impl PgGuiApp {
    /// Copy the data model around the browser's table row `id` to the
    /// clipboard as Mermaid, reporting the outcome in the status bar.
    pub(in crate::app) fn copy_data_model(&mut self, id: &SharedString, cx: &mut Context<Self>) {
        let Some(node) = db_tree::find(&self.db_nodes, id) else {
            return;
        };
        let (schema, table) = (node.schema.to_string(), node.object.to_string());
        let conn = self.config.connection_string.clone();
        self.set_status(format!("Reading the data model of {schema}.{table}…"), cx);

        cx.spawn(async move |this, cx| {
            let (load_schema, load_table) = (schema.clone(), table.clone());
            let result = cx
                .background_spawn(async move {
                    let mut catalog = db::Catalog::connect(&conn)?;
                    data_model::load(&mut catalog, &load_schema, &load_table, DEPTH)
                })
                .await;
            this.update(cx, |this, cx| match result {
                Ok(model) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(data_model::mermaid(&model)));
                    let count = model.tables.len();
                    let tables = if count == 1 { "table" } else { "tables" };
                    this.set_status(
                        format!(
                            "Copied the data model of {schema}.{table} as Mermaid ({count} {tables})"
                        ),
                        cx,
                    );
                }
                Err(err) => this.set_status(format!("Data model failed: {err}"), cx),
            })
            .ok();
        })
        .detach();
    }
}
