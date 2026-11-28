//! Schema comparison: two [`SchemaModel`]s diffed into the script that turns
//! the target into the source (design record: `docs/schema-diff/DESIGN.md`).
//!
//! The engine never cares where a model came from. A [`ModelSource`] produces
//! one — today only a live connection, later the working folder replayed into
//! a shadow database — and everything after loading (`diff`, `script`) is pure
//! and works on models alone.

pub mod diff;
pub mod load;
pub mod model;
pub mod script;

pub use model::SchemaModel;

/// Something a [`SchemaModel`] can be loaded from.
pub trait ModelSource {
    /// What the script header calls this side (a connection's saved name, the
    /// working folder's path).
    fn label(&self) -> String;

    /// Load every object of the chosen schemas. Blocking: call it on the
    /// background executor.
    fn load(&self, schemas: &[String]) -> Result<SchemaModel, String>;
}
