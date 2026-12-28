pub mod bookmarks;
// Raw schema reads run SQL, so outside the crate only the `test-db-layer`
// feature (tests only) can reach them; everyone else uses `Gate::schema`.
#[cfg(feature = "test-db-layer")]
pub mod catalog;
#[cfg(not(feature = "test-db-layer"))]
pub(crate) mod catalog;
pub(crate) mod connection;
pub mod explain;
pub(crate) mod fsutil;
pub mod history;
pub mod query_cache;
pub mod query_plan;
mod role_check;
mod schema;

pub use connection::{
    CancelFailure, Database, QueryError, QueryResult, DEFAULT_MAX_CELL_BYTES,
    DEFAULT_MAX_RESULT_BYTES, DEFAULT_MAX_ROWS, DEFAULT_STATEMENT_TIMEOUT,
};
pub use history::{HistoryEntry, QueryHistory};
pub use role_check::{RoleCheck, READ_ONLY_ROLE_GUIDE};
pub use schema::{ColumnInfo, SchemaInfo, TableInfo, TableKind, TableSpecial};
