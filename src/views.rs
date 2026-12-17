//! Contract between the shell (tabs) and the content views (table, terminal, chat, structure).
//! SHARED CONTRACT: owned by the data agent, used by the shell agent.
use dbviewer_core::{QueryResult, TableRef};

/// Events every content view emits; the shell listens to update tabs or open new ones.
#[derive(Clone, Debug)]
pub enum ViewEvent {
    /// `title()` / `is_dirty()` / `status_text()` changed: re-render the tab and status bar.
    TitleChanged,
    /// Open a table in a (new or existing) tab, e.g. FK navigation.
    OpenTable(TableRef),
    /// Open a table with a WHERE clause (and optionally ORDER BY, "" = none) applied: FK
    /// navigation (`"id" = 42`) or a terminal / chat query opened as a table. The shell opens a new
    /// TableView with `TableView::new_query`, or calls `TableView::navigate_query` on an
    /// existing tab of that table.
    OpenTableFiltered { table: TableRef, where_clause: String, order_by: String },
    /// Open a terminal / chat result full-tab (`result_view::ResultView::new`). Not persisted with its
    /// rows: on restore the shell re-runs `sql`.
    OpenResult { conn_id: String, schema: String, sql: String, result: Box<QueryResult> },
    /// Open the Structure tab of a table.
    OpenStructure(TableRef),
    /// Open a new terminal (SQL editor) for a connection, optionally prefilled.
    OpenTerminal { conn_id: String, schema: String, sql: Option<String> },
    /// The connection's schema changed (DDL ran): the sidebar should reload its tables.
    SchemaChanged { conn_id: String, schema: String },
}
