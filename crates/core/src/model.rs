//! Every type shared between the core and the GPUI app. SHARED CONTRACT: additions are fine,
//! do not rename or remove fields (ConnectionConfig is persisted as JSON in the app-state
//! SQLite file and must stay compatible with the Go version of DB Viewer: camelCase keys).
//!
//! "schema" everywhere means: MySQL database name, Postgres schema name, SQLite "main"
//! (or an attached database). An empty schema means the connection's default schema.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// Enumerations

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Driver {
    #[default]
    Postgres,
    Mysql,
    Sqlite,
}

impl Driver {
    pub fn label(self) -> &'static str {
        match self {
            Driver::Postgres => "PostgreSQL",
            Driver::Mysql => "MySQL",
            Driver::Sqlite => "SQLite",
        }
    }
    pub fn default_port(self) -> u16 {
        match self {
            Driver::Postgres => 5432,
            Driver::Mysql => 3306,
            Driver::Sqlite => 0,
        }
    }
}

/// Connection color (tints tabs; red = production: extra confirmations before writes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnColor {
    #[default]
    None,
    Green,
    Yellow,
    Orange,
    Red,
    Blue,
    Purple,
}

impl ConnColor {
    pub const ALL: [ConnColor; 7] = [
        ConnColor::None,
        ConnColor::Green,
        ConnColor::Yellow,
        ConnColor::Orange,
        ConnColor::Red,
        ConnColor::Blue,
        ConnColor::Purple,
    ];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PasswordMode {
    /// Stored in the app's secrets file (empty password = nothing stored).
    #[default]
    Save,
    /// Asked on every connect, passed to `Core::connect`.
    Ask,
}

// ---------------------------------------------------------------------------
// App state

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub sort_order: i64,
    /// Connections follow sort_order (set by dragging) instead of environment, then name.
    pub custom_order: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SshTunnel {
    pub enabled: bool,
    /// May be a ~/.ssh/config Host alias.
    pub host: String,
    /// 0 = ~/.ssh/config Port, else 22.
    pub port: u16,
    /// "" = config User, else the OS user.
    pub user: String,
    /// "auto" (agent + ~/.ssh/config + default keys) | "key" | "password". "" = auto.
    pub auth_method: String,
    pub key_path: String,
    /// Write-only secrets: None = keep the stored value, Some("") = clear, Some(v) = set.
    /// Never returned by the core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_passphrase: Option<String>,
    /// Read-only: whether a password / passphrase is stored.
    pub has_password: bool,
    pub has_key_passphrase: bool,
    /// Unknown JSON keys (written by other versions of DB Viewer), kept on save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnectionConfig {
    /// Empty on create.
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub driver: Driver,
    /// Network (postgres/mysql). Socket wins over host/port when set.
    /// Postgres: socket *directory*; MySQL: socket file path.
    pub host: String,
    /// 0 = driver default.
    pub port: u16,
    pub socket: String,
    pub user: String,
    pub password_mode: PasswordMode,
    /// Write-only: None = keep stored value, Some("") = clear, Some(v) = set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Read-only: a password is stored.
    pub has_password: bool,
    /// postgres/mysql: database to connect to (mysql: optional).
    pub database: String,
    /// sqlite: database file.
    pub file_path: String,
    /// postgres: e.g. "public"; mysql: defaults to `database`.
    pub default_schema: String,
    /// disable | prefer | require | verify-ca | verify-full; "" = driver default.
    pub ssl_mode: String,
    /// Extra driver params (e.g. {"charset":"utf8mb4"}).
    pub params: BTreeMap<String, String>,
    pub ssh: SshTunnel,
    pub color: ConnColor,
    pub read_only: bool,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
    /// Unknown JSON keys (written by other versions of DB Viewer), kept on save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TestResult {
    pub server_version: String,
    pub latency_ms: i64,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnectionStatus {
    pub conn_id: String,
    pub connected: bool,
    pub connecting: bool,
    /// e.g. "MySQL 8.4.3", "PostgreSQL 17.2", "SQLite 3.50.1"
    pub server_version: String,
    pub database: String,
    /// Schema used when a call passes "".
    pub default_schema: String,
    pub read_only: bool,
    /// Last connect error, "" if fine.
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QueryHistory {
    pub id: i64,
    pub conn_id: String,
    pub sql: String,
    /// RFC 3339
    pub ran_at: String,
    pub duration_ms: i64,
    /// Rows returned or affected, -1 unknown.
    pub row_count: i64,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SavedQuery {
    pub id: String,
    pub project_id: String,
    /// "" = project-wide.
    pub conn_id: String,
    pub name: String,
    pub sql: String,
    pub created_at: String,
    pub updated_at: String,
}

/// User settings, persisted as JSON in ui_state under `Settings::KEY`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// "dark" | "light" | "system"
    pub theme: String,
    /// UI zoom factor (0.7 ..= 1.6).
    pub zoom: f32,
    /// "compact" (22px rows) | "comfortable" (28px rows)
    pub density: String,
    /// Rows per page for newly opened tables (100, 250, 500, 1000, 5000).
    pub page_size: u32,
    /// "NULL" | "null" | "∅" | "empty"
    pub null_style: String,
    /// "iso" | "local"
    pub date_style: String,
    /// AI features (console prompts, filters, fix/explain).
    pub ai_enabled: bool,
    pub ai_model: String,
    /// Legacy (Ollama was removed): kept so old settings round-trip, unused.
    pub ollama_enabled: bool,
    pub ollama_url: String,
    pub ollama_model: String,
    pub ollama_keep_alive: String,
    pub ai_inline: bool,
    pub ai_inline_model: String,
    /// Legacy: always Claude after `normalized()`.
    pub ai_provider: AiProvider,
    /// Legacy: kept for compatibility, unused.
    pub ai_auto_run: bool,
    /// Provider / model for thread titles (AiTask::Name): fast and cheap. `NAME_OFF` = off.
    pub ai_name_provider: AiProvider,
    pub ai_name_model: String,
    /// Default thinking effort for the composer ("" = Claude's default).
    pub ai_effort: String,
    /// Path of the `claude` CLI ("" = auto-detect).
    pub claude_path: String,
    /// Claude config folder, passed as CLAUDE_CONFIG_DIR ("" = auto: the env var, else ~/.claude).
    pub claude_config_dir: String,
}

impl Settings {
    pub const KEY: &'static str = "rs:settings";
    /// Models offered for Claude ("" = the CLI's default).
    pub const CLAUDE_MODELS: [&'static str; 4] = ["", "haiku", "sonnet", "opus"];
    /// `ai_name_model` value meaning "no AI tab names" (the first words are used).
    pub const NAME_OFF: &'static str = "off";
    /// Thinking efforts the Claude CLI accepts ("" = its default).
    pub const EFFORTS: [&'static str; 6] = ["", "low", "medium", "high", "xhigh", "max"];

    /// Maps settings saved by older versions (Codex / Antigravity / Ollama providers and their
    /// model names) onto Claude. The legacy fields themselves are left as they are.
    pub fn normalized(mut self) -> Self {
        self.ai_provider = AiProvider::Claude;
        self.ai_name_provider = AiProvider::Claude;
        self.ai_model = self.ai_model.trim().to_string();
        if !is_claude_model(&self.ai_model) {
            self.ai_model.clear();
        }
        let name = self.ai_name_model.trim().to_string();
        self.ai_name_model = if name == Self::NAME_OFF || (!name.is_empty() && is_claude_model(&name)) { name } else { "haiku".into() };
        self.claude_path = self.claude_path.trim().to_string();
        self.claude_config_dir = self.claude_config_dir.trim().to_string();
        self
    }
}

/// A model name the Claude CLI accepts: an alias or a full `claude-*` id.
pub fn is_claude_model(m: &str) -> bool {
    let m = m.trim().to_ascii_lowercase();
    Settings::CLAUDE_MODELS.contains(&m.as_str()) || m.starts_with("claude-") || m.starts_with("claude_")
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: "dark".into(),
            zoom: 1.0,
            density: "compact".into(),
            page_size: 500,
            null_style: "NULL".into(),
            date_style: "iso".into(),
            ai_enabled: true,
            ai_model: String::new(),
            ollama_enabled: false,
            ollama_url: "http://localhost:11434".into(),
            ollama_model: String::new(),
            ollama_keep_alive: "5m".into(),
            ai_inline: false,
            ai_inline_model: String::new(),
            ai_provider: AiProvider::Claude,
            ai_auto_run: true,
            ai_name_provider: AiProvider::Claude,
            ai_name_model: "haiku".into(),
            ai_effort: String::new(),
            claude_path: String::new(),
            claude_config_dir: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// .env / URL import

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EnvImportResult {
    /// Prefilled, id empty; password set when found.
    pub config: ConnectionConfig,
    /// DB_* keys that were used (DB_PASSWORD masked as "••••").
    pub found: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub source_path: String,
}

// ---------------------------------------------------------------------------
// Metadata

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SchemaInfo {
    pub name: String,
    pub is_default: bool,
    /// information_schema, pg_catalog, mysql, sys, ...
    pub is_system: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableKind {
    #[default]
    Table,
    View,
    MaterializedView,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub kind: TableKind,
    /// Estimate from statistics, -1 unknown.
    pub est_rows: i64,
    /// -1 unknown.
    pub size_bytes: i64,
    pub comment: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FkRef {
    pub schema: String,
    pub table: String,
    pub column: String,
}

/// Value kind: tells the UI how to render / edit a column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueKind {
    Int,
    Float,
    /// Kept as text to preserve precision.
    Decimal,
    Bool,
    #[default]
    String,
    /// Long text (TEXT/CLOB).
    Text,
    Json,
    Date,
    Time,
    #[serde(rename = "datetime")]
    DateTime,
    Binary,
    Uuid,
    Other,
}

impl ValueKind {
    pub fn is_numeric(self) -> bool {
        matches!(self, ValueKind::Int | ValueKind::Float | ValueKind::Decimal)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Column {
    pub name: String,
    /// 1-based.
    pub ordinal: i32,
    /// Full display type, e.g. "varchar(255)", "decimal(20,4)", "int unsigned".
    #[serde(rename = "type")]
    pub type_name: String,
    /// Base type lowercased, e.g. "varchar".
    pub data_type: String,
    pub kind: ValueKind,
    pub nullable: bool,
    /// Raw SQL default expression, None = none.
    pub default: Option<String>,
    pub pk: bool,
    /// 1-based position in the PK, 0 = not in PK.
    pub pk_ordinal: i32,
    pub auto_increment: bool,
    pub generated: bool,
    pub comment: String,
    /// Single-column FK target (first one if several).
    pub fk: Option<FkRef>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Index {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
    /// btree, hash, gin, FULLTEXT, ...
    pub method: String,
    /// Partial index predicate (postgres).
    #[serde(rename = "where")]
    pub where_clause: String,
    /// Backs a PRIMARY KEY / UNIQUE / EXCLUDE constraint of the same name (postgres).
    pub constraint: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ForeignKey {
    pub name: String,
    pub schema: String,
    pub table: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_update: String,
    pub on_delete: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Trigger {
    pub name: String,
    /// BEFORE | AFTER | INSTEAD OF
    pub timing: String,
    /// INSERT | UPDATE | DELETE (comma separated if several)
    pub event: String,
    pub definition: String,
}

/// Everything the Structure tab shows, in one call.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TableStructure {
    pub table: Table,
    pub columns: Vec<Column>,
    pub indexes: Vec<Index>,
    /// Outgoing.
    pub foreign_keys: Vec<ForeignKey>,
    /// Incoming FKs from other tables.
    pub referenced_by: Vec<ForeignKey>,
    pub triggers: Vec<Trigger>,
    pub ddl: String,
}

/// Compact table+column list for fuzzy search and SQL autocomplete. One per (connection, schema).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SchemaIndex {
    pub conn_id: String,
    pub schema: String,
    pub tables: Vec<SchemaIndexTable>,
    pub built_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SchemaIndexTable {
    pub name: String,
    pub kind: TableKind,
    /// In ordinal order.
    pub columns: Vec<String>,
    /// Display types, parallel to `columns`.
    pub types: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchHitKind {
    #[default]
    Table,
    View,
    MaterializedView,
    Column,
    SavedQuery,
    Connection,
}

/// One match of a table/column/saved-query/connection search (command palette, sidebar).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SearchHit {
    pub conn_id: String,
    pub schema: String,
    /// "" for saved queries / connections.
    pub table: String,
    /// Set when the match was on a column name.
    pub column: String,
    pub kind: SearchHitKind,
    pub saved_id: String,
    /// Display text, e.g. "sales_order · customer_email".
    pub label: String,
    pub score: f64,
    /// Byte offsets into `label` of matched characters (for highlighting).
    pub positions: Vec<usize>,
}

// ---------------------------------------------------------------------------
// Values

/// One cell value. Text covers strings, decimals, dates/times, JSON, UUIDs and integers
/// outside i64 (unsigned 64-bit) as the database renders them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "$type", rename_all = "snake_case")]
pub enum Value {
    #[default]
    Null,
    Bool { v: bool },
    Int { v: i64 },
    Float { v: f64 },
    Text { v: String },
    /// Long text cut at `MAX_CELL_BYTES`; `size` is the full byte length.
    /// Load the full value with `Core::cell_value`.
    LongText { text: String, size: u64 },
    /// Binary data (possibly only a prefix when `truncated`); `size` is the full length.
    Binary { bytes: Vec<u8>, size: u64, truncated: bool },
    /// The DEFAULT keyword (only in RowInsert / RowUpdate values).
    Default,
}

/// Cells longer than this are sent as `Value::LongText` / truncated `Value::Binary`.
pub const MAX_CELL_BYTES: usize = 64 * 1024;

impl Value {
    pub fn text(s: impl Into<String>) -> Value {
        Value::Text { v: s.into() }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    /// Plain text rendering used for copy / display (NULL -> None). Binary -> "0x…" hex.
    pub fn as_display(&self) -> Option<String> {
        match self {
            Value::Null => None,
            Value::Bool { v } => Some(if *v { "true".into() } else { "false".into() }),
            Value::Int { v } => Some(v.to_string()),
            Value::Float { v } => Some(v.to_string()),
            Value::Text { v } => Some(v.clone()),
            Value::LongText { text, .. } => Some(text.clone()),
            Value::Binary { bytes, .. } => Some(format!("0x{}", hex::encode(bytes))),
            Value::Default => Some("DEFAULT".into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Data / query results

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ResultColumn {
    pub name: String,
    /// Display type.
    #[serde(rename = "type")]
    pub type_name: String,
    pub kind: ValueKind,
    pub nullable: bool,
    pub pk: bool,
    pub fk: Option<FkRef>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TableRef {
    pub conn_id: String,
    pub schema: String,
    pub table: String,
}

/// One result set (or one executed statement).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QueryResult {
    pub query_id: String,
    /// Statement index within a run_query call.
    pub index: usize,
    /// The SQL that ran.
    pub statement: String,
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<Value>>,
    /// false for INSERT/UPDATE/DDL.
    pub has_result_set: bool,
    /// -1 when not applicable.
    pub rows_affected: i64,
    /// Total matching rows when known, -1 unknown.
    pub total: i64,
    /// fetch_page without where/filters: the table's row estimate; -1 unknown.
    pub estimated_total: i64,
    /// Offset of rows[0].
    pub offset: i64,
    /// More rows exist beyond this page / max_rows.
    pub has_more: bool,
    /// Result was cut at max_rows (console) or cells truncated.
    pub truncated: bool,
    pub duration_ms: i64,
    /// Per-statement error (run_query); "" on success.
    pub error: String,
    /// run_query: the console session is inside a transaction after this statement (a failed
    /// Postgres transaction counts as open). Always false elsewhere.
    pub in_transaction: bool,
    /// Set when the result maps 1:1 to a single table with a PK, so the grid can allow editing.
    pub source: Option<TableRef>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    #[default]
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    Contains,
    NotContains,
    StartsWith,
    EndsWith,
    Like,
    NotLike,
    IsNull,
    NotNull,
    In,
    NotIn,
    Between,
}

/// One per-column filter. Values are bound as parameters (never interpolated).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ColumnFilter {
    pub column: String,
    pub op: FilterOp,
    /// Single-value ops.
    pub value: String,
    /// in / not_in (n values), between (2 values).
    pub values: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PageRequest {
    pub conn_id: String,
    pub schema: String,
    pub table: String,
    /// Raw SQL, without the WHERE keyword.
    #[serde(rename = "where")]
    pub where_clause: String,
    /// Raw SQL, without ORDER BY.
    pub order_by: String,
    /// Default 500, max 10000.
    pub limit: u32,
    pub offset: i64,
    /// AND-ed with `where_clause`.
    pub column_filters: Vec<ColumnFilter>,
    /// Also run COUNT(*) (may be slow on big tables).
    pub count_total: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QueryRequest {
    pub conn_id: String,
    /// Client generated (uuid), used by cancel_query.
    pub query_id: String,
    /// One or more statements separated by ';'.
    pub sql: String,
    /// Default schema/database for this run, "" = connection default.
    pub schema: String,
    /// Per result set, 0 = default (1000).
    pub max_rows: u32,
    /// Console tab id: runs with the same session id share one DB session (SET/USE/BEGIN carry
    /// over). Release with close_session.
    pub session_id: String,
}

/// One statement of a SQL text (split_statements).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StatementRange {
    /// Byte offset into the input, inclusive.
    pub start: usize,
    /// Byte offset, exclusive, excludes the trailing ';'.
    pub end: usize,
    pub sql: String,
    /// Main keyword, lowercase ("select", "update", …; WITH: the statement after the CTEs).
    pub kind: String,
    /// Changes data or the schema (DML, DDL, GRANT, CALL, …); not SET / USE / BEGIN / COMMIT.
    pub writes: bool,
    /// First table the statement references, unquoted ("" = none).
    pub table: String,
    /// UPDATE / DELETE without WHERE: affects every row.
    pub no_where: bool,
    pub target_schema: String,
    pub target_table: String,
}

/// Loads the full value of a truncated cell.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CellRequest {
    pub conn_id: String,
    pub schema: String,
    pub table: String,
    pub pk: BTreeMap<String, Value>,
    pub column: String,
}

// ---------------------------------------------------------------------------
// Changes (staged grid edits)

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RowUpdate {
    pub pk: BTreeMap<String, Value>,
    pub set: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RowInsert {
    /// Omitted columns get their DB default.
    pub values: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RowDelete {
    pub pk: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChangeSet {
    pub conn_id: String,
    pub schema: String,
    pub table: String,
    pub updates: Vec<RowUpdate>,
    pub inserts: Vec<RowInsert>,
    pub deletes: Vec<RowDelete>,
}

/// Transactional apply report. Statements in execution order: deletes, updates, inserts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ApplyResult {
    pub ok: bool,
    pub statements: Vec<String>,
    pub executed: usize,
    /// Index into statements, None if none failed.
    pub failed_index: Option<usize>,
    pub error: String,
    pub rows_affected: i64,
    pub duration_ms: i64,
}

/// Staged DDL change from the Structure tab. Order: drop indexes, drop columns, rename, add.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StructureChange {
    pub conn_id: String,
    pub schema: String,
    pub table: String,
    pub drop_columns: Vec<String>,
    /// old -> new
    pub rename_columns: BTreeMap<String, String>,
    pub drop_indexes: Vec<String>,
    pub add_columns: Vec<ColumnDef>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ColumnDef {
    pub name: String,
    /// SQL type as typed by the user.
    #[serde(rename = "type")]
    pub type_name: String,
    pub nullable: bool,
    /// Raw SQL default expression; None/"" = none.
    pub default: Option<String>,
    /// mysql only: position after this column ("" = last).
    pub after: String,
}

// ---------------------------------------------------------------------------
// Export / copy

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    #[default]
    Csv,
    Tsv,
    Json,
    /// INSERT statements.
    Sql,
    Markdown,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 5] =
        [ExportFormat::Csv, ExportFormat::Tsv, ExportFormat::Json, ExportFormat::Sql, ExportFormat::Markdown];
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Tsv => "tsv",
            ExportFormat::Json => "json",
            ExportFormat::Sql => "sql",
            ExportFormat::Markdown => "md",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExportRequest {
    pub conn_id: String,
    /// Exactly one source: a table page request (limit/offset ignored -> whole filtered table)
    /// or a SQL query (single SELECT).
    pub page: Option<PageRequest>,
    pub sql: String,
    pub format: ExportFormat,
    /// Output path (the UI asks for it with a save dialog).
    pub path: String,
    /// csv/tsv
    pub include_header: bool,
    /// Table name used in INSERT statements (sql format).
    pub sql_table: String,
    /// Subset/order of columns, empty = all.
    pub columns: Vec<String>,
    /// Default schema for a SQL source.
    pub schema: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExportResult {
    pub path: String,
    pub rows: i64,
    pub bytes: i64,
    pub duration_ms: i64,
}

/// Renders rows as INSERT/UPDATE statements in the connection's dialect.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CopySqlRequest {
    pub conn_id: String,
    pub schema: String,
    pub table: String,
    /// "insert" | "update"
    pub kind: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// update: columns used in WHERE.
    pub pk_cols: Vec<String>,
}

// ---------------------------------------------------------------------------
// Find in database

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FindRequest {
    pub conn_id: String,
    /// Client generated; cancel with cancel_query(search_id).
    pub search_id: String,
    pub schema: String,
    /// Empty = all tables in schema.
    pub tables: Vec<String>,
    pub term: String,
    /// "contains" | "exact" | "starts_with"
    pub mode: String,
    pub case_sensitive: bool,
    /// Default 50.
    pub limit_per_table: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FindProgress {
    pub search_id: String,
    pub table: String,
    pub done: usize,
    pub total: usize,
    /// Tables with matches so far.
    pub hits: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FindResult {
    pub schema: String,
    pub table: String,
    pub matched_columns: Vec<String>,
    pub result: QueryResult,
}

// ---------------------------------------------------------------------------
// AI (console threads, table filters)

/// Which AI backend answers: the headless Claude CLI (`claude -p`, tools disabled). The other
/// variants only exist so stored settings from older versions still load; they run as Claude.
/// Unknown values deserialize as Claude.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AiProvider {
    #[default]
    Claude,
    Codex,
    Antigravity,
    Ollama,
}

impl<'de> Deserialize<'de> for AiProvider {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        Ok(match v.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("codex") => AiProvider::Codex,
            Some("antigravity") => AiProvider::Antigravity,
            Some("ollama") => AiProvider::Ollama,
            _ => AiProvider::Claude,
        })
    }
}

impl AiProvider {
    /// Providers offered in the UI: Claude only. The other variants exist so saved settings with
    /// "codex", "antigravity" or "ollama" still load; they run as Claude.
    pub const ALL: [AiProvider; 1] = [AiProvider::Claude];
    pub fn label(self) -> &'static str {
        match self {
            AiProvider::Claude => "Claude",
            AiProvider::Codex => "Codex",
            AiProvider::Antigravity => "Antigravity",
            AiProvider::Ollama => "Ollama",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AiProviderInfo {
    pub provider: AiProvider,
    /// CLI found on PATH.
    pub available: bool,
    /// Path of the CLI binary ("" when not found); the custom path when one is set.
    pub location: String,
    /// Selectable models ("" first = the provider's default).
    pub models: Vec<String>,
    /// `location` comes from Settings instead of detection.
    pub custom_path: bool,
    /// Folder the CLI keeps its login and settings in.
    pub config_dir: String,
    /// Where `config_dir` comes from: "custom" | "env" | "shell" | "default".
    pub config_source: String,
    pub config_dir_exists: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiTask {
    /// Natural-language question in a console thread: answer with SQL (and/or text).
    #[default]
    Ask,
    /// Fix `sql` that failed with `error`.
    Fix,
    /// Explain `sql` (or its EXPLAIN plan in `context`) in plain language.
    Explain,
    /// Convert `sql` to the connection's dialect (source dialect in `context`).
    Convert,
    /// Plain-language table filter -> a WHERE clause for `table`.
    Filter,
    /// Summarize the result rows in `context` as an answer to `prompt` (after a query ran).
    Summarize,
    /// Short (2-5 words) title for a console thread.
    Name,
}

/// One earlier turn of a console thread, given to the AI as conversation context.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AiTurn {
    /// "user" | "assistant"
    pub role: String,
    /// The prompt, the AI's text, or the SQL that was run.
    pub text: String,
    /// SQL that ran in this turn, if any.
    pub sql: String,
    /// Compact result summary: columns + first rows (TSV, a few KB max) or the error.
    pub result: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AiRequest {
    /// Client generated; cancel with cancel_ai.
    pub request_id: String,
    pub conn_id: String,
    pub schema: String,
    pub provider: AiProvider,
    /// "" = provider default.
    pub model: String,
    pub task: AiTask,
    pub prompt: String,
    pub sql: String,
    pub error: String,
    /// Extra context (EXPLAIN output, result rows, source dialect, ...).
    pub context: String,
    /// Table for AiTask::Filter.
    pub table: String,
    /// Tables the user pinned with @mentions (always included in the schema context).
    pub tables: Vec<String>,
    pub history: Vec<AiTurn>,
    /// Let the AI run read-only exploration queries (distinct values, samples) before answering.
    pub allow_explore: bool,
    /// Thinking effort passed to `claude --effort` (low/medium/high/xhigh/max); "" = CLI default.
    pub effort: String,
}

/// Progress while an AI request runs (streamed to the UI).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AiEvent {
    /// Short status line, e.g. "Reading 4 tables", "Asking Claude".
    Status { text: String },
    /// Reasoning text delta (shown collapsed, like "Thought for 3s").
    Thinking { delta: String },
    /// Answer text delta (markdown).
    Text { delta: String },
    /// The AI looked at these tables' schema.
    ReadTables { tables: Vec<String> },
    /// The AI ran a read-only exploration query.
    Explored { sql: String, rows: i64, error: String },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AiAnswer {
    /// Explanation / answer text (markdown, may be empty when only SQL was produced).
    pub text: String,
    /// The SQL to run (Ask, Fix, Convert) or the WHERE clause (Filter); "" = none.
    pub sql: String,
    /// The SQL writes data/schema: never auto-run, needs a click (and confirmation on red conns).
    pub writes: bool,
    pub tables_read: Vec<String>,
    pub explored: Vec<String>,
    pub provider: AiProvider,
    pub model: String,
    pub duration_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_ai_settings_load_as_claude() {
        let raw = r#"{"theme":"light","aiProvider":"ollama","aiModel":"gemini-2.5-pro","ollamaEnabled":true,"ollamaUrl":"http://x:11434",
            "ollamaModel":"qwen2.5:0.5b","aiAutoRun":false,"aiNameProvider":"codex","aiNameModel":"llama3.2"}"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(s.ai_provider, AiProvider::Ollama);
        assert_eq!(s.ollama_model, "qwen2.5:0.5b");
        let n = s.normalized();
        assert_eq!((n.ai_provider, n.ai_name_provider), (AiProvider::Claude, AiProvider::Claude));
        assert_eq!(n.ai_model, "");
        assert_eq!(n.ai_name_model, "haiku");
        assert_eq!(n.theme, "light");
        assert!(n.ollama_enabled && !n.ai_auto_run, "legacy fields are kept as they are");
        // unknown providers do not reset the settings
        let s: Settings = serde_json::from_str(r#"{"aiProvider":"gemini","aiModel":"sonnet","aiNameModel":"off"}"#).unwrap();
        let n = s.normalized();
        assert_eq!((n.ai_provider, n.ai_model.as_str(), n.ai_name_model.as_str()), (AiProvider::Claude, "sonnet", Settings::NAME_OFF));
        assert!(is_claude_model("claude-sonnet-4-5") && !is_claude_model("gpt-5"));
    }

    #[test]
    fn claude_paths_default_to_auto_and_are_trimmed() {
        let s: Settings = serde_json::from_str(r#"{"theme":"light","aiModel":"opus"}"#).unwrap();
        assert_eq!((s.claude_path.as_str(), s.claude_config_dir.as_str()), ("", ""));
        let s: Settings = serde_json::from_str(r#"{"claudePath":" /opt/claude ","claudeConfigDir":" ~/.claude-work\n"}"#).unwrap();
        let n = s.normalized();
        assert_eq!((n.claude_path.as_str(), n.claude_config_dir.as_str()), ("/opt/claude", "~/.claude-work"));
    }
}
