//! Reusable virtualized data grid (table view + console result blocks). OWNER: data agent.
//!
//! Custom painted: only the visible rows *and* columns are shaped and painted, so 100k+ cells
//! scroll smoothly. Supports cell/range/row/column selection, keyboard navigation, copy
//! (TSV / CSV / JSON / Markdown / SQL), paste from spreadsheets, inline editing with staged
//! changes (dirty cells, inserted and deleted rows), FK navigation, sorting from the header,
//! resizable columns (persisted) and a long-value viewer.
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use dbviewer_core::copy::{self, CopyFormat};
use dbviewer_core::{
    ChangeSet, Column, CopySqlRequest, Driver, FkRef, ForeignKey, ResultColumn, RowDelete, RowInsert, RowUpdate,
    TableRef, Value, ValueKind, sqltext,
};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, IconNamed as _, Sizable as _, WindowExt as _, h_flex};

use crate::data_ui::{self, DIcon};
use crate::state;

pub const HEADER_H: Pixels = px(30.);
const PAD: Pixels = px(10.);
const BAR: Pixels = px(8.);
const MIN_COL_W: Pixels = px(48.);
const MAX_AUTO_W: Pixels = px(340.);
const RESIZE_GRAB: Pixels = px(4.);
const FILTER_HOT: Pixels = px(18.);
/// Characters of a cell value that are shaped at most (the rest is cut with "…").
const MAX_CELL_CHARS: usize = 400;

/// Row height for the current density setting.
pub fn row_height(cx: &App) -> Pixels {
    if state::settings(cx).density == "comfortable" { px(32.) } else { px(26.) }
}

/// The NULL marker from the settings ("" for "empty").
pub fn null_text(cx: &App) -> String {
    match state::settings(cx).null_style.as_str() {
        "empty" => String::new(),
        s => s.to_string(),
    }
}

/// SQL literal for a value (FK navigation, filters). Quoted for the dialect: a MySQL value
/// ending in a backslash must not escape the closing quote.
pub fn sql_literal(driver: Driver, v: &Value) -> Option<String> {
    Some(match v {
        Value::Null | Value::Default => return None,
        Value::Bool { v } => if *v { "TRUE".into() } else { "FALSE".into() },
        Value::Int { v } => v.to_string(),
        Value::Float { v } => v.to_string(),
        Value::Text { v } => sqltext::quote_literal(driver, v),
        Value::LongText { text, .. } => sqltext::quote_literal(driver, text),
        Value::Binary { bytes, .. } => format!("X'{}'", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()),
    })
}

/// `"col" = literal AND ...`
pub fn where_of(driver: Driver, pairs: &[(&str, &Value)]) -> Option<String> {
    let mut parts = Vec::new();
    for (col, v) in pairs {
        parts.push(format!("{} = {}", sqltext::quote_ident(driver, col), sql_literal(driver, v)?));
    }
    (!parts.is_empty()).then(|| parts.join(" AND "))
}

#[derive(Clone, Debug, Default)]
pub struct GridColumn {
    pub name: String,
    pub type_name: String,
    pub kind: ValueKind,
    pub nullable: bool,
    pub pk: bool,
    pub fk: Option<FkRef>,
    pub has_default: bool,
    pub auto_increment: bool,
}

impl GridColumn {
    pub fn from_result(c: &ResultColumn) -> Self {
        GridColumn {
            name: c.name.clone(),
            type_name: c.type_name.clone(),
            kind: c.kind,
            nullable: c.nullable,
            pk: c.pk,
            fk: c.fk.clone(),
            has_default: false,
            auto_increment: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub r0: usize,
    pub r1: usize,
    pub c0: usize,
    pub c1: usize,
}

impl Rect {
    fn new(a: (usize, usize), b: (usize, usize)) -> Rect {
        Rect { r0: a.0.min(b.0), r1: a.0.max(b.0), c0: a.1.min(b.1), c1: a.1.max(b.1) }
    }
    pub fn contains(&self, r: usize, c: usize) -> bool {
        r >= self.r0 && r <= self.r1 && c >= self.c0 && c <= self.c1
    }
    fn cells(&self) -> usize {
        (self.r1 - self.r0 + 1) * (self.c1 - self.c0 + 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum SelKind {
    #[default]
    Cells,
    Rows,
    Cols,
}

#[derive(Clone, Debug, Default)]
struct Selection {
    /// None = nothing selected.
    anchor: Option<(usize, usize)>,
    cursor: (usize, usize),
    kind: SelKind,
    extra: Vec<Rect>,
}

/// Aggregates of the selected cells for the status bar.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SelStats {
    pub cells: usize,
    pub rows: usize,
    pub numeric: usize,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
}

impl SelStats {
    pub fn text(&self) -> Option<SharedString> {
        if self.cells <= 1 {
            return None;
        }
        let mut s = format!("{} cells", data_ui::fmt_count(self.cells as i64));
        if self.rows > 1 {
            s = format!("{} rows · {s}", data_ui::fmt_count(self.rows as i64));
        }
        if self.numeric > 0 {
            let f = |v: f64| if v.fract() == 0.0 && v.abs() < 1e15 { data_ui::fmt_count(v as i64) } else { format!("{v:.4}").trim_end_matches('0').trim_end_matches('.').to_string() };
            s.push_str(&format!(
                " · Σ {} · avg {} · min {} · max {}",
                f(self.sum),
                f(self.sum / self.numeric as f64),
                f(self.min),
                f(self.max)
            ));
        }
        Some(s.into())
    }
}

pub enum GridEvent {
    SelectionChanged,
    EditsChanged,
    /// Header click: toggle sort on a column (shift = add as secondary sort).
    Sort { col: usize, additive: bool },
    /// Header menu: set the sort of a column explicitly (None = clear).
    SortSet { col: usize, desc: Option<bool> },
    /// The filter icon of a column header was clicked; bounds of the header cell (window coords).
    FilterColumn { col: usize, bounds: Bounds<Pixels> },
    /// "Filter by this value" from the context menu.
    FilterByValue { col: usize, value: Value, exclude: bool },
    /// Open a table filtered to a row (FK navigation).
    Navigate { table: TableRef, where_clause: String },
    /// An edit was attempted on a read-only grid.
    EditBlocked,
    /// "Search whole table" from the find bar: filter the table by `term` in its text columns.
    SearchTable { term: String, case_sensitive: bool },
}

#[derive(Clone, Copy, Debug)]
enum Drag {
    Select,
    Resize { col: usize, start_x: Pixels, start_w: Pixels },
    VBar { grab: Pixels },
    HBar { grab: Pixels },
}

#[derive(Clone, Copy, Debug, Default)]
struct Layout {
    bounds: Bounds<Pixels>,
    gutter_w: Pixels,
    char_w: Pixels,
}

struct FindBar {
    input: Entity<InputState>,
    case_sensitive: bool,
    whole_word: bool,
    matches: Vec<(usize, usize)>,
    set: std::collections::HashSet<(usize, usize)>,
    current: Option<usize>,
    capped: bool,
    _sub: Subscription,
}

const MAX_MATCHES: usize = 100_000;

struct CellEditor {
    row: usize,
    col: usize,
    input: Entity<InputState>,
    _sub: Subscription,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hover {
    Header(usize),
    Cell(usize, usize),
}

#[derive(Clone, PartialEq)]
struct EditSnap {
    inserted: Vec<Vec<Value>>,
    edits: HashMap<(usize, usize), Value>,
    deleted: BTreeSet<usize>,
}

pub struct DataGrid {
    focus: FocusHandle,
    columns: Vec<GridColumn>,
    widths: Vec<Pixels>,
    rows: Vec<Vec<Value>>,
    inserted: Vec<Vec<Value>>,
    edits: HashMap<(usize, usize), Value>,
    deleted: BTreeSet<usize>,
    /// Staged-edit history for ⌘Z / ⇧⌘Z (snapshots of inserted / edits / deleted).
    undo: Vec<EditSnap>,
    redo: Vec<EditSnap>,
    /// Set while one user action makes several changes (paste): one undo step.
    undo_hold: bool,
    source: Option<TableRef>,
    driver: Driver,
    editable: bool,
    /// Row numbers start at `row_offset + 1` (paging).
    row_offset: i64,
    /// Sort indicators: (column name, desc), in priority order.
    sort: Vec<(String, bool)>,
    /// Columns with an active per-column filter (accent funnel in the header).
    filtered: BTreeSet<String>,
    /// Outgoing + incoming FKs of the source table (extra navigation targets).
    links: (Vec<ForeignKey>, Vec<ForeignKey>),
    sel: Selection,
    stats: SelStats,
    scroll: Point<Pixels>,
    layout: Rc<Cell<Layout>>,
    drag: Option<Drag>,
    hover: Option<Hover>,
    cmd_down: bool,
    editor: Option<CellEditor>,
    find: Option<FindBar>,
    pending_find: bool,
    /// Data is being (re)loaded: skeleton when empty, dimmed rows otherwise.
    loading: bool,
    /// Header clicks sort the loaded rows locally (console results).
    client_sort: bool,
    /// The rows in their original order while a client sort is active.
    unsorted: Option<Vec<Vec<Value>>>,
    /// Gutter digits reserved up front (page size) so the gutter never widens after loading.
    min_digits: usize,
    /// More rows exist than are loaded (offers "Search whole table").
    more_rows: bool,
    /// Inline console grids: a tiny find box over the header instead of the full find bar.
    compact_find: bool,
    width_key: Option<String>,
    saved_widths: BTreeMap<String, f32>,
    row_h: Pixels,
    null_text: SharedString,
    empty_text: SharedString,
    /// UI zoom (window rem size / 14).
    scale: f32,
    /// Connection of console results (FK navigation without a source table).
    console_conn: Option<String>,
}

impl EventEmitter<GridEvent> for DataGrid {}

impl Focusable for DataGrid {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DataGrid {
    pub fn new(cx: &mut Context<Self>) -> Self {
        DataGrid {
            focus: cx.focus_handle(),
            columns: Vec::new(),
            widths: Vec::new(),
            rows: Vec::new(),
            inserted: Vec::new(),
            edits: HashMap::new(),
            deleted: BTreeSet::new(),
            source: None,
            driver: Driver::Postgres,
            editable: false,
            row_offset: 0,
            sort: Vec::new(),
            filtered: BTreeSet::new(),
            links: (Vec::new(), Vec::new()),
            sel: Selection::default(),
            stats: SelStats::default(),
            scroll: Point::default(),
            layout: Rc::new(Cell::new(Layout::default())),
            drag: None,
            hover: None,
            cmd_down: false,
            editor: None,
            find: None,
            pending_find: false,
            undo: Vec::new(),
            redo: Vec::new(),
            undo_hold: false,
            loading: false,
            client_sort: false,
            unsorted: None,
            min_digits: 3,
            more_rows: false,
            compact_find: false,
            width_key: None,
            saved_widths: BTreeMap::new(),
            row_h: row_height(cx),
            null_text: null_text(cx).into(),
            empty_text: "No rows".into(),
            scale: 1.0,
            console_conn: None,
        }
    }

    // ---- data ----------------------------------------------------------------------------

    /// Replaces the data. Staged edits are dropped. `keep_view` keeps scroll + selection
    /// (refresh); otherwise they reset.
    pub fn set_data(&mut self, columns: Vec<GridColumn>, rows: Vec<Vec<Value>>, keep_view: bool, cx: &mut Context<Self>) {
        let same_cols = self.columns.len() == columns.len()
            && self.columns.iter().zip(&columns).all(|(a, b)| a.name == b.name);
        let meta: HashMap<String, GridColumn> = self.columns.drain(..).map(|c| (c.name.clone(), c)).collect();
        self.columns = columns
            .into_iter()
            .map(|mut c| {
                if let Some(m) = meta.get(&c.name) {
                    c.has_default |= m.has_default;
                    c.auto_increment |= m.auto_increment;
                }
                c
            })
            .collect();
        if !same_cols || self.widths.len() != self.columns.len() {
            self.widths = self.auto_widths(&rows);
        }
        self.rows = rows;
        self.unsorted = None;
        if self.client_sort {
            self.sort.clear();
        }
        self.inserted.clear();
        if self.find.is_some() {
            self.pending_find = true;
        }
        self.edits.clear();
        self.deleted.clear();
        self.undo.clear();
        self.redo.clear();
        self.editor = None;
        if !keep_view || !same_cols {
            self.scroll = Point::default();
            self.sel = Selection::default();
        } else {
            self.clamp_selection();
            self.clamp_scroll();
        }
        self.refresh_stats(cx);
        cx.notify();
    }

    pub fn set_result(&mut self, columns: &[ResultColumn], rows: Vec<Vec<Value>>, keep_view: bool, cx: &mut Context<Self>) {
        self.set_data(columns.iter().map(GridColumn::from_result).collect(), rows, keep_view, cx);
    }

    /// Adds metadata the result columns lack (defaults, auto increment, nullability).
    pub fn set_column_meta(&mut self, cols: &[Column], cx: &mut Context<Self>) {
        for c in &mut self.columns {
            if let Some(m) = cols.iter().find(|m| m.name == c.name) {
                c.has_default = m.default.is_some() || m.generated;
                c.auto_increment = m.auto_increment;
                c.nullable = m.nullable;
                if c.fk.is_none() {
                    c.fk = m.fk.clone();
                }
                if !c.pk {
                    c.pk = m.pk;
                }
            }
        }
        cx.notify();
    }

    pub fn set_source(&mut self, source: Option<TableRef>, driver: Driver) {
        self.source = source;
        self.driver = driver;
    }
    pub fn set_editable(&mut self, editable: bool, cx: &mut Context<Self>) {
        self.editable = editable;
        if !editable {
            self.editor = None;
        }
        cx.notify();
    }
    pub fn set_row_offset(&mut self, offset: i64) {
        self.row_offset = offset;
    }
    pub fn set_sort_indicators(&mut self, sort: Vec<(String, bool)>, cx: &mut Context<Self>) {
        self.sort = sort;
        cx.notify();
    }
    pub fn set_filtered_columns(&mut self, cols: BTreeSet<String>, cx: &mut Context<Self>) {
        self.filtered = cols;
        cx.notify();
    }
    pub fn set_links(&mut self, out: Vec<ForeignKey>, inn: Vec<ForeignKey>) {
        self.links = (out, inn);
    }
    /// Header clicks sort the loaded rows locally (asc → desc → off) instead of emitting Sort.
    pub fn set_compact_find(&mut self, on: bool) {
        self.compact_find = on;
    }

    pub fn set_client_sort(&mut self, on: bool) {
        self.client_sort = on;
    }

    pub(crate) fn toggle_client_sort(&mut self, col: usize, cx: &mut Context<Self>) {
        let Some(name) = self.columns.get(col).map(|c| c.name.clone()) else { return };
        let next = match self.sort.first() {
            Some((n, false)) if *n == name => Some(true),
            Some((n, true)) if *n == name => None,
            _ => Some(false),
        };
        let original = self.unsorted.take().unwrap_or_else(|| self.rows.clone());
        match next {
            None => {
                self.rows = original;
                self.sort.clear();
            }
            Some(desc) => {
                let numeric = self.columns[col].kind.is_numeric();
                let mut rows = original.clone();
                rows.sort_by(|a, b| {
                    let (x, y) = (a.get(col).unwrap_or(&Value::Null), b.get(col).unwrap_or(&Value::Null));
                    match (x.is_null(), y.is_null()) {
                        (true, true) => return std::cmp::Ordering::Equal,
                        (true, false) => return std::cmp::Ordering::Greater,
                        (false, true) => return std::cmp::Ordering::Less,
                        _ => {}
                    }
                    let ord = compare_values(x, y, numeric);
                    if desc { ord.reverse() } else { ord }
                });
                self.rows = rows;
                self.unsorted = Some(original);
                self.sort = vec![(name, desc)];
            }
        }
        self.sel = Selection::default();
        if self.find.is_some() {
            self.run_find(false, cx);
        }
        self.refresh_stats(cx);
        cx.emit(GridEvent::SelectionChanged);
        cx.notify();
    }

    pub fn set_loading(&mut self, loading: bool, cx: &mut Context<Self>) {
        if self.loading != loading {
            self.loading = loading;
            cx.notify();
        }
    }

    /// Reserves gutter width for row numbers up to `max_row` (offset + page size).
    pub fn reserve_rows(&mut self, max_row: i64) {
        self.min_digits = max_row.max(1).to_string().len().max(3);
    }

    pub fn set_console_conn(&mut self, conn: Option<String>, driver: Driver) {
        self.console_conn = conn;
        self.driver = driver;
    }
    pub fn set_empty_text(&mut self, text: impl Into<SharedString>) {
        self.empty_text = text.into();
    }

    /// Persists column widths under `key` in ui_state (and loads the saved ones).
    pub fn set_width_key(&mut self, key: String, cx: &mut Context<Self>) {
        if self.width_key.as_deref() == Some(&key) {
            return;
        }
        self.width_key = Some(key.clone());
        let load_key = key.clone();
        let task = state::run(cx, move |core| data_ui::load_ui_json::<BTreeMap<String, f32>>(core, &load_key));
        cx.spawn(async move |this, cx| {
            let saved = task.await.unwrap_or_default();
            this.update(cx, |this, cx| {
                // the grid moved on to another key while this one loaded
                if this.width_key.as_deref() != Some(key.as_str()) {
                    return;
                }
                this.saved_widths = saved;
                this.apply_saved_widths();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn apply_saved_widths(&mut self) {
        for (i, c) in self.columns.iter().enumerate() {
            if let (Some(w), Some(slot)) = (self.saved_widths.get(&c.name), self.widths.get_mut(i)) {
                *slot = px(*w).max(MIN_COL_W);
            }
        }
    }

    fn save_widths(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.width_key.clone() else { return };
        for (c, w) in self.columns.iter().zip(&self.widths) {
            self.saved_widths.insert(c.name.clone(), f32::from(*w).round());
        }
        data_ui::save_ui_json(cx, key, &self.saved_widths);
    }

    fn auto_widths(&self, rows: &[Vec<Value>]) -> Vec<Pixels> {
        let cw = 8.2f32 * self.scale;
        self.columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if let Some(w) = self.saved_widths.get(&c.name) {
                    return px(*w).max(MIN_COL_W);
                }
                let header = (c.name.chars().count() as f32 * 7.6 + c.type_name.chars().count().min(18) as f32 * 6.4 + 50.) * self.scale;
                let mut longest = 0usize;
                for r in rows.iter().take(60) {
                    if let Some(v) = r.get(i) {
                        let n = match v {
                            Value::Null => 4,
                            Value::Text { v } => v.chars().take(60).count(),
                            Value::LongText { .. } => 40,
                            _ => v.as_display().map(|s| s.chars().count()).unwrap_or(4),
                        };
                        longest = longest.max(n);
                    }
                }
                let data = longest as f32 * cw + 2. * f32::from(self.pad()) + 2.;
                px(header.max(data)).max(MIN_COL_W * self.scale).min((MAX_AUTO_W * self.scale).max(px(header)))
            })
            .collect()
    }

    pub fn header_h(&self) -> Pixels {
        HEADER_H * self.scale
    }
    fn pad(&self) -> Pixels {
        PAD * self.scale
    }
    fn bar(&self) -> Pixels {
        BAR * self.scale
    }
    fn grab(&self) -> Pixels {
        RESIZE_GRAB * self.scale
    }
    fn hot(&self) -> Pixels {
        FILTER_HOT * self.scale
    }

    pub fn columns(&self) -> &[GridColumn] {
        &self.columns
    }
    pub fn row_count(&self) -> usize {
        self.rows.len() + self.inserted.len()
    }
    pub fn stats(&self) -> &SelStats {
        &self.stats
    }
    pub fn is_editable(&self) -> bool {
        self.editable
    }

    /// The value shown in a cell (staged edits applied).
    pub fn value(&self, r: usize, c: usize) -> &Value {
        static NULL: Value = Value::Null;
        if r < self.rows.len() {
            self.edits.get(&(r, c)).unwrap_or_else(|| self.rows[r].get(c).unwrap_or(&NULL))
        } else {
            self.inserted.get(r - self.rows.len()).and_then(|row| row.get(c)).unwrap_or(&NULL)
        }
    }

    pub fn row_values(&self, r: usize) -> Vec<Value> {
        (0..self.columns.len()).map(|c| self.value(r, c).clone()).collect()
    }

    pub fn is_inserted(&self, r: usize) -> bool {
        r >= self.rows.len()
    }
    pub fn is_deleted(&self, r: usize) -> bool {
        self.deleted.contains(&r)
    }
    pub fn is_dirty_cell(&self, r: usize, c: usize) -> bool {
        self.edits.contains_key(&(r, c))
    }

    // ---- staged changes ------------------------------------------------------------------

    pub fn has_changes(&self) -> bool {
        !self.edits.is_empty() || !self.inserted.is_empty() || !self.deleted.is_empty()
    }

    /// (updated rows, inserted rows, deleted rows)
    pub fn change_counts(&self) -> (usize, usize, usize) {
        let updated: BTreeSet<usize> = self.edits.keys().map(|(r, _)| *r).filter(|r| !self.deleted.contains(r)).collect();
        (updated.len(), self.inserted.len(), self.deleted.len())
    }

    pub fn discard_changes(&mut self, cx: &mut Context<Self>) {
        if self.has_changes() {
            self.push_undo();
        }
        self.edits.clear();
        self.inserted.clear();
        self.deleted.clear();
        self.editor = None;
        self.clamp_selection();
        self.refresh_stats(cx);
        self.edits_changed(cx);
        cx.notify();
    }

    /// Staged edits changed: tell the owner and re-run an open find (matches are cell positions).
    fn edits_changed(&mut self, cx: &mut Context<Self>) {
        if self.find.is_some() {
            self.pending_find = true;
        }
        cx.emit(GridEvent::EditsChanged);
    }

    fn pk_cols(&self) -> Vec<usize> {
        self.columns.iter().enumerate().filter(|(_, c)| c.pk).map(|(i, _)| i).collect()
    }

    /// The staged edits as a ChangeSet for `table`.
    pub fn change_set(&self, table: &TableRef) -> ChangeSet {
        let pk = self.pk_cols();
        let pk_of = |r: usize| -> BTreeMap<String, Value> {
            pk.iter().map(|&c| (self.columns[c].name.clone(), self.rows[r][c].clone())).collect()
        };
        let mut by_row: BTreeMap<usize, BTreeMap<String, Value>> = BTreeMap::new();
        for ((r, c), v) in &self.edits {
            if self.deleted.contains(r) {
                continue;
            }
            by_row.entry(*r).or_default().insert(self.columns[*c].name.clone(), v.clone());
        }
        ChangeSet {
            conn_id: table.conn_id.clone(),
            schema: table.schema.clone(),
            table: table.table.clone(),
            updates: by_row.into_iter().map(|(r, set)| RowUpdate { pk: pk_of(r), set }).collect(),
            inserts: self
                .inserted
                .iter()
                .map(|row| RowInsert {
                    values: row
                        .iter()
                        .enumerate()
                        .filter(|(_, v)| !matches!(v, Value::Default))
                        .map(|(c, v)| (self.columns[c].name.clone(), v.clone()))
                        .collect(),
                })
                .collect(),
            deletes: self.deleted.iter().map(|&r| RowDelete { pk: pk_of(r) }).collect(),
        }
    }

    fn guard_edit(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.editable {
            cx.emit(GridEvent::EditBlocked);
            return false;
        }
        true
    }

    fn snap(&self) -> EditSnap {
        EditSnap { inserted: self.inserted.clone(), edits: self.edits.clone(), deleted: self.deleted.clone() }
    }

    /// Records the staged edits before a change (one undo step).
    fn push_undo(&mut self) {
        if self.undo_hold {
            return;
        }
        let s = self.snap();
        self.record_undo(s);
    }

    fn record_undo(&mut self, s: EditSnap) {
        if self.undo.last() == Some(&s) {
            return;
        }
        self.undo.push(s);
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    fn restore(&mut self, s: EditSnap, cx: &mut Context<Self>) {
        self.inserted = s.inserted;
        self.edits = s.edits;
        self.deleted = s.deleted;
        self.editor = None;
        self.clamp_selection();
        self.refresh_stats(cx);
        self.edits_changed(cx);
        cx.notify();
    }

    /// ⌘Z: reverts the last staged change (cell edit, paste, new / deleted row, discard).
    pub fn undo(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(s) = self.undo.pop() else { return false };
        self.redo.push(self.snap());
        self.restore(s, cx);
        true
    }

    /// ⇧⌘Z: re-applies the last undone change.
    pub fn redo(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(s) = self.redo.pop() else { return false };
        self.undo.push(self.snap());
        self.restore(s, cx);
        true
    }

    /// Stages new values for cells (no-op edits are dropped).
    pub fn set_cells(&mut self, cells: Vec<((usize, usize), Value)>, cx: &mut Context<Self>) {
        if !self.guard_edit(cx) {
            return;
        }
        let before = (!self.undo_hold).then(|| self.snap());
        for ((r, c), v) in cells {
            if c >= self.columns.len() {
                continue;
            }
            if r < self.rows.len() {
                if self.rows[r].get(c) == Some(&v) {
                    self.edits.remove(&(r, c));
                } else {
                    self.edits.insert((r, c), v);
                }
            } else if let Some(row) = self.inserted.get_mut(r - self.rows.len()) {
                if let Some(slot) = row.get_mut(c) {
                    *slot = v;
                }
            }
        }
        // one undo step, only when something changed (re-typing a value is not a step)
        if let Some(before) = before.filter(|b| *b != self.snap()) {
            self.record_undo(before);
        }
        self.refresh_stats(cx);
        self.edits_changed(cx);
        cx.notify();
    }

    /// Sets every selected cell to `v` (NULL / DEFAULT / a typed value).
    pub fn set_selected(&mut self, v: Value, cx: &mut Context<Self>) {
        let cells: Vec<_> = self.selected_cells().into_iter().map(|rc| (rc, v.clone())).collect();
        self.set_cells(cells, cx);
    }

    /// Appends a new row (all DEFAULT), selects its first cell. Returns its index.
    pub fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<usize> {
        if !self.guard_edit(cx) {
            return None;
        }
        self.push_undo();
        self.inserted.push(vec![Value::Default; self.columns.len()]);
        let r = self.row_count() - 1;
        let c = self.columns.iter().position(|c| !c.auto_increment && !c.has_default).unwrap_or(0);
        self.select_cell(r, c, false, cx);
        self.edits_changed(cx);
        self.start_edit(None, window, cx);
        Some(r)
    }

    /// Duplicates the selected rows as new rows (auto-increment keys reset to DEFAULT).
    pub fn duplicate_selected_rows(&mut self, cx: &mut Context<Self>) {
        if !self.guard_edit(cx) {
            return;
        }
        let rows = self.selected_rows();
        if !rows.is_empty() {
            self.push_undo();
        }
        for r in &rows {
            let mut vals = self.row_values(*r);
            for (c, col) in self.columns.iter().enumerate() {
                if col.auto_increment || (col.pk && col.has_default) {
                    vals[c] = Value::Default;
                }
            }
            self.inserted.push(vals);
        }
        if !rows.is_empty() {
            let last = self.row_count() - 1;
            self.select_cell(last, 0, false, cx);
            self.edits_changed(cx);
        }
        cx.notify();
    }

    /// Toggles deletion of the selected rows (new rows are removed right away).
    pub fn delete_selected_rows(&mut self, cx: &mut Context<Self>) {
        if !self.guard_edit(cx) {
            return;
        }
        if self.pk_cols().is_empty() && self.selected_rows().iter().any(|r| *r < self.rows.len()) {
            cx.emit(GridEvent::EditBlocked);
            return;
        }
        let rows = self.selected_rows();
        self.push_undo();
        let all_deleted = rows.iter().filter(|r| **r < self.rows.len()).all(|r| self.deleted.contains(r));
        let mut remove_new: Vec<usize> = Vec::new();
        for r in rows {
            if r >= self.rows.len() {
                remove_new.push(r - self.rows.len());
            } else if all_deleted {
                self.deleted.remove(&r);
            } else {
                self.deleted.insert(r);
            }
        }
        remove_new.sort_unstable();
        for i in remove_new.into_iter().rev() {
            if i < self.inserted.len() {
                self.inserted.remove(i);
            }
        }
        self.clamp_selection();
        self.refresh_stats(cx);
        self.edits_changed(cx);
        cx.notify();
    }

    // ---- selection -----------------------------------------------------------------------

    fn current_rect(&self) -> Option<Rect> {
        let a = self.sel.anchor?;
        let (nr, nc) = (self.row_count(), self.columns.len());
        if nr == 0 || nc == 0 {
            return None;
        }
        let mut rect = Rect::new(a, self.sel.cursor);
        match self.sel.kind {
            SelKind::Cells => {}
            SelKind::Rows => {
                rect.c0 = 0;
                rect.c1 = nc - 1;
            }
            SelKind::Cols => {
                rect.r0 = 0;
                rect.r1 = nr - 1;
            }
        }
        rect.r1 = rect.r1.min(nr - 1);
        rect.c1 = rect.c1.min(nc - 1);
        Some(rect)
    }

    pub fn ranges(&self) -> Vec<Rect> {
        let mut v = self.sel.extra.clone();
        v.extend(self.current_rect());
        v
    }

    fn is_selected(&self, r: usize, c: usize) -> bool {
        self.ranges().iter().any(|g| g.contains(r, c))
    }

    pub fn has_selection(&self) -> bool {
        self.sel.anchor.is_some()
    }

    /// The cursor cell.
    pub fn cursor(&self) -> Option<(usize, usize)> {
        self.sel.anchor.map(|_| self.sel.cursor)
    }

    pub fn selected_rows(&self) -> Vec<usize> {
        let mut set = BTreeSet::new();
        for g in self.ranges() {
            set.extend(g.r0..=g.r1);
        }
        set.into_iter().collect()
    }

    pub fn selected_cols(&self) -> Vec<usize> {
        let mut set = BTreeSet::new();
        for g in self.ranges() {
            set.extend(g.c0..=g.c1);
        }
        set.into_iter().collect()
    }

    pub fn selected_cells(&self) -> Vec<(usize, usize)> {
        let mut set = BTreeSet::new();
        for g in self.ranges() {
            for r in g.r0..=g.r1 {
                for c in g.c0..=g.c1 {
                    set.insert((r, c));
                }
            }
        }
        set.into_iter().collect()
    }

    pub fn select_cell(&mut self, r: usize, c: usize, extend: bool, cx: &mut Context<Self>) {
        let (nr, nc) = (self.row_count(), self.columns.len());
        if nr == 0 || nc == 0 {
            return;
        }
        let (r, c) = (r.min(nr - 1), c.min(nc - 1));
        if extend && self.sel.anchor.is_some() {
            self.sel.cursor = (r, c);
        } else {
            self.sel = Selection { anchor: Some((r, c)), cursor: (r, c), kind: SelKind::Cells, extra: Vec::new() };
        }
        self.scroll_to(r, Some(c));
        self.selection_changed(cx);
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let (nr, nc) = (self.row_count(), self.columns.len());
        if nr == 0 || nc == 0 {
            return;
        }
        self.sel = Selection { anchor: Some((0, 0)), cursor: (nr - 1, nc - 1), kind: SelKind::Cells, extra: Vec::new() };
        self.selection_changed(cx);
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.sel = Selection::default();
        self.selection_changed(cx);
    }

    fn selection_changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_stats(cx);
        cx.emit(GridEvent::SelectionChanged);
        cx.notify();
    }

    fn clamp_selection(&mut self) {
        let (nr, nc) = (self.row_count(), self.columns.len());
        if nr == 0 || nc == 0 {
            self.sel = Selection::default();
            return;
        }
        let clamp = |p: (usize, usize)| (p.0.min(nr - 1), p.1.min(nc - 1));
        if let Some(a) = self.sel.anchor {
            self.sel.anchor = Some(clamp(a));
            self.sel.cursor = clamp(self.sel.cursor);
        }
        self.sel.extra.retain(|g| g.r0 < nr && g.c0 < nc);
        for g in &mut self.sel.extra {
            g.r1 = g.r1.min(nr - 1);
            g.c1 = g.c1.min(nc - 1);
        }
    }

    fn refresh_stats(&mut self, _cx: &mut Context<Self>) {
        let mut st = SelStats { min: f64::INFINITY, max: f64::NEG_INFINITY, ..Default::default() };
        let ranges = self.ranges();
        let total: usize = ranges.iter().map(|g| g.cells()).sum();
        if total > 2_000_000 {
            self.stats = SelStats { cells: total, ..Default::default() };
            return;
        }
        // A single rectangle (the usual case) needs no de-duplication.
        let cells: Box<dyn Iterator<Item = (usize, usize)>> = match ranges.as_slice() {
            [g] => {
                let g = *g;
                st.cells = g.cells();
                st.rows = g.r1 - g.r0 + 1;
                Box::new((g.r0..=g.r1).flat_map(move |r| (g.c0..=g.c1).map(move |c| (r, c))))
            }
            _ => {
                let cells = self.selected_cells();
                st.cells = cells.len();
                st.rows = self.selected_rows().len();
                Box::new(cells.into_iter())
            }
        };
        for (r, c) in cells {
            let n = match self.value(r, c) {
                Value::Int { v } => Some(*v as f64),
                Value::Float { v } => Some(*v),
                Value::Text { v } if self.columns.get(c).is_some_and(|c| c.kind.is_numeric()) => v.trim().parse::<f64>().ok(),
                _ => None,
            };
            if let Some(n) = n {
                st.numeric += 1;
                st.sum += n;
                st.min = st.min.min(n);
                st.max = st.max.max(n);
            }
        }
        self.stats = st;
    }

    // ---- geometry ------------------------------------------------------------------------

    fn content_w(&self) -> Pixels {
        self.widths.iter().fold(px(0.), |a, w| a + *w)
    }
    fn content_h(&self) -> Pixels {
        self.row_h * self.row_count() as f32
    }

    /// Height that shows all rows (header + rows + horizontal bar room) — for compact blocks.
    pub fn natural_height(&self) -> Pixels {
        self.header_h() + self.content_h() + self.bar() + px(2.)
    }
    pub fn row_h(&self) -> Pixels {
        self.row_h
    }

    fn gutter_w(&self) -> Pixels {
        let max = self.row_offset + self.row_count() as i64;
        let digits = max.max(1).to_string().len().max(self.min_digits).max(2);
        px((digits as f32 * 8.0 + 22.) * self.scale)
    }

    /// Body viewport (window coords) from the last layout.
    fn body(&self) -> Bounds<Pixels> {
        let l = self.layout.get();
        let b = l.bounds;
        Bounds::new(
            point(b.origin.x + l.gutter_w, b.origin.y + self.header_h()),
            size((b.size.width - l.gutter_w).max(px(0.)), (b.size.height - self.header_h()).max(px(0.))),
        )
    }

    fn max_scroll(&self) -> Point<Pixels> {
        let body = self.body();
        point(
            (self.content_w() - body.size.width + self.bar()).max(px(0.)),
            (self.content_h() - body.size.height + self.bar()).max(px(0.)),
        )
    }

    fn clamp_scroll(&mut self) {
        let m = self.max_scroll();
        self.scroll.x = self.scroll.x.clamp(px(0.), m.x);
        self.scroll.y = self.scroll.y.clamp(px(0.), m.y);
    }

    fn col_x(&self, c: usize) -> Pixels {
        self.widths[..c.min(self.widths.len())].iter().fold(px(0.), |a, w| a + *w)
    }

    /// Scrolls so the row (and column) are visible.
    pub fn scroll_to(&mut self, r: usize, c: Option<usize>) {
        let body = self.body();
        if body.size.height <= px(0.) {
            return;
        }
        let top = self.row_h * r as f32;
        let vis_h = body.size.height - self.bar();
        if top < self.scroll.y {
            self.scroll.y = top;
        } else if top + self.row_h > self.scroll.y + vis_h {
            self.scroll.y = top + self.row_h - vis_h;
        }
        if let Some(c) = c.filter(|c| *c < self.widths.len()) {
            let x = self.col_x(c);
            let w = self.widths[c];
            let vis_w = body.size.width - self.bar();
            if x < self.scroll.x {
                self.scroll.x = x;
            } else if x + w > self.scroll.x + vis_w {
                self.scroll.x = (x + w - vis_w).min(x);
            }
        }
        self.clamp_scroll();
    }

    /// Column at content x (None past the last column).
    fn col_at(&self, x: Pixels) -> Option<usize> {
        let mut acc = px(0.);
        for (i, w) in self.widths.iter().enumerate() {
            if x >= acc && x < acc + *w {
                return Some(i);
            }
            acc += *w;
        }
        None
    }

    fn visible_cols(&self, body_w: Pixels) -> std::ops::Range<usize> {
        let mut acc = px(0.);
        let mut start = None;
        let mut end = self.widths.len();
        for (i, w) in self.widths.iter().enumerate() {
            if start.is_none() && acc + *w > self.scroll.x {
                start = Some(i);
            }
            if acc >= self.scroll.x + body_w {
                end = i;
                break;
            }
            acc += *w;
        }
        start.unwrap_or(self.widths.len())..end
    }

    fn header_edge_at(&self, pos: Point<Pixels>) -> Option<usize> {
        let body = self.body();
        let x = pos.x - body.origin.x + self.scroll.x;
        let mut acc = px(0.);
        for (i, w) in self.widths.iter().enumerate() {
            acc += *w;
            if (x - acc).abs() <= self.grab() {
                return Some(i);
            }
        }
        None
    }

    /// (row, col) under a window position in the body; values may be past the end.
    fn cell_at(&self, pos: Point<Pixels>) -> (Option<usize>, Option<usize>) {
        let body = self.body();
        let y = pos.y - body.origin.y + self.scroll.y;
        let x = pos.x - body.origin.x + self.scroll.x;
        let r = if y < px(0.) { None } else { Some((y / self.row_h).floor() as usize) };
        (r.filter(|r| *r < self.row_count()), self.col_at(x))
    }

    fn cell_bounds(&self, r: usize, c: usize) -> Bounds<Pixels> {
        let body = self.body();
        Bounds::new(
            point(body.origin.x + self.col_x(c) - self.scroll.x, body.origin.y + self.row_h * r as f32 - self.scroll.y),
            size(self.widths.get(c).copied().unwrap_or(px(80.)), self.row_h),
        )
    }

    /// Window position of the middle of a cell (debug input simulation).
    #[cfg(debug_assertions)]
    pub fn debug_cell_center(&self, r: usize, c: usize) -> Point<Pixels> {
        self.cell_bounds(r, c).center()
    }

    // ---- mouse ---------------------------------------------------------------------------

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let l = self.layout.get();
        let b = l.bounds;
        if !b.contains(&ev.position) {
            return;
        }
        // Clicks inside the open cell editor belong to the editor.
        if let Some(ed) = &self.editor {
            let cb = self.cell_bounds(ed.row, ed.col);
            let eb = Bounds::new(cb.origin, size(cb.size.width.max(px(140.)), cb.size.height));
            if eb.contains(&ev.position) {
                return;
            }
        }
        if ev.button == MouseButton::Left {
            self.commit_edit(window, cx);
        }
        window.focus(&self.focus, cx);
        let body = self.body();
        let pos = ev.position;
        let in_header = pos.y < b.origin.y + self.header_h();
        let in_gutter = pos.x < b.origin.x + l.gutter_w;
        let m = self.max_scroll();

        // Scrollbars.
        if ev.button == MouseButton::Left && !in_header {
            if m.y > px(0.) && pos.x >= b.right() - self.bar() {
                let (thumb_y, thumb_h) = self.vthumb(body);
                let grab = if pos.y >= thumb_y && pos.y <= thumb_y + thumb_h { pos.y - thumb_y } else { thumb_h / 2. };
                self.drag = Some(Drag::VBar { grab });
                self.drag_vbar(pos, cx);
                return;
            }
            if m.x > px(0.) && pos.y >= b.bottom() - self.bar() && !in_gutter {
                let (thumb_x, thumb_w) = self.hthumb(body);
                let grab = if pos.x >= thumb_x && pos.x <= thumb_x + thumb_w { pos.x - thumb_x } else { thumb_w / 2. };
                self.drag = Some(Drag::HBar { grab });
                self.drag_hbar(pos, cx);
                return;
            }
        }

        if in_header {
            if in_gutter {
                if ev.button == MouseButton::Left {
                    self.select_all(cx);
                }
                return;
            }
            if ev.button != MouseButton::Left {
                return;
            }
            if let Some(col) = self.header_edge_at(pos) {
                if ev.click_count >= 2 {
                    self.autofit(col, cx);
                    return;
                }
                self.drag = Some(Drag::Resize { col, start_x: pos.x, start_w: self.widths[col] });
                cx.notify();
                return;
            }
            let x = pos.x - body.origin.x + self.scroll.x;
            let Some(col) = self.col_at(x) else { return };
            let cell_right = body.origin.x + self.col_x(col) + self.widths[col] - self.scroll.x;
            if pos.x >= cell_right - self.hot() - self.grab() && self.source.is_some() && !self.client_sort {
                let hb = Bounds::new(
                    point(cell_right - self.widths[col], b.origin.y),
                    size(self.widths[col], self.header_h()),
                );
                cx.emit(GridEvent::FilterColumn { col, bounds: hb });
                return;
            }
            if ev.modifiers.alt || ev.modifiers.platform {
                // Column selection.
                let nr = self.row_count();
                if nr == 0 {
                    return;
                }
                if ev.modifiers.shift && self.sel.kind == SelKind::Cols && self.sel.anchor.is_some() {
                    self.sel.cursor = (nr - 1, col);
                } else {
                    if ev.modifiers.platform {
                        if let Some(r) = self.current_rect() {
                            self.sel.extra.push(r);
                        }
                    } else {
                        self.sel.extra.clear();
                    }
                    self.sel.anchor = Some((0, col));
                    self.sel.cursor = (nr - 1, col);
                    self.sel.kind = SelKind::Cols;
                }
                self.selection_changed(cx);
                return;
            }
            if self.client_sort {
                self.toggle_client_sort(col, cx);
            } else if self.source.is_some() {
                cx.emit(GridEvent::Sort { col, additive: ev.modifiers.shift });
            }
            return;
        }

        let (row, col) = self.cell_at(pos);
        let Some(row) = row else {
            if ev.button == MouseButton::Left {
                self.clear_selection(cx);
            }
            return;
        };

        if in_gutter {
            if ev.button == MouseButton::Right && self.selected_rows().contains(&row) {
                return;
            }
            let nc = self.columns.len();
            if nc == 0 {
                return;
            }
            if ev.modifiers.shift && self.sel.anchor.is_some() {
                self.sel.cursor = (row, nc - 1);
                self.sel.kind = SelKind::Rows;
            } else {
                if ev.modifiers.platform {
                    if let Some(r) = self.current_rect() {
                        self.sel.extra.push(r);
                    }
                } else {
                    self.sel.extra.clear();
                }
                self.sel.anchor = Some((row, 0));
                self.sel.cursor = (row, nc - 1);
                self.sel.kind = SelKind::Rows;
            }
            self.drag = (ev.button == MouseButton::Left).then_some(Drag::Select);
            self.selection_changed(cx);
            return;
        }

        let Some(col) = col else { return };
        if ev.button == MouseButton::Right {
            if !self.is_selected(row, col) {
                self.select_cell(row, col, false, cx);
            }
            return;
        }
        if ev.modifiers.platform && !ev.modifiers.shift {
            // ⌘-click on an FK value navigates; elsewhere it adds a range.
            if self.columns[col].fk.is_some() && self.navigate_fk(row, col, cx) {
                return;
            }
            if let Some(r) = self.current_rect() {
                self.sel.extra.push(r);
            }
            self.sel.anchor = Some((row, col));
            self.sel.cursor = (row, col);
            self.sel.kind = SelKind::Cells;
            self.drag = Some(Drag::Select);
            self.selection_changed(cx);
            return;
        }
        if ev.modifiers.shift && self.sel.anchor.is_some() {
            self.sel.cursor = (row, col);
            if self.sel.kind != SelKind::Cells {
                self.sel.kind = SelKind::Cells;
            }
            self.selection_changed(cx);
            return;
        }
        if ev.click_count >= 2 {
            self.sel = Selection { anchor: Some((row, col)), cursor: (row, col), kind: SelKind::Cells, extra: Vec::new() };
            if self.editable && !self.is_deleted(row) {
                self.start_edit(None, window, cx);
            } else {
                self.explain_read_only(cx);
                self.open_viewer(row, col, window, cx);
            }
            return;
        }
        self.sel = Selection { anchor: Some((row, col)), cursor: (row, col), kind: SelKind::Cells, extra: Vec::new() };
        self.drag = Some(Drag::Select);
        self.selection_changed(cx);
    }

    fn on_drag_move(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(drag) = self.drag else { return };
        match drag {
            Drag::Resize { col, start_x, start_w } => {
                if let Some(w) = self.widths.get_mut(col) {
                    *w = (start_w + pos.x - start_x).max(MIN_COL_W);
                    cx.notify();
                }
            }
            Drag::VBar { .. } => self.drag_vbar(pos, cx),
            Drag::HBar { .. } => self.drag_hbar(pos, cx),
            Drag::Select => {
                let body = self.body();
                // Auto-scroll when dragging past the edges.
                let mut scrolled = false;
                if pos.y > body.bottom() - self.bar() {
                    self.scroll.y += self.row_h;
                    scrolled = true;
                } else if pos.y < body.top() {
                    self.scroll.y -= self.row_h;
                    scrolled = true;
                }
                if pos.x > body.right() - self.bar() {
                    self.scroll.x += px(24.);
                    scrolled = true;
                } else if pos.x < body.left() {
                    self.scroll.x -= px(24.);
                    scrolled = true;
                }
                if scrolled {
                    self.clamp_scroll();
                }
                let clamped = point(
                    pos.x.clamp(body.left(), body.right() - px(1.)),
                    pos.y.clamp(body.top(), body.bottom() - px(1.)),
                );
                let y = clamped.y - body.origin.y + self.scroll.y;
                let x = clamped.x - body.origin.x + self.scroll.x;
                let nr = self.row_count();
                if nr == 0 {
                    return;
                }
                let r = ((y / self.row_h).floor() as usize).min(nr - 1);
                let c = self.col_at(x).unwrap_or(self.columns.len().saturating_sub(1));
                let new = match self.sel.kind {
                    SelKind::Rows => (r, self.columns.len().saturating_sub(1)),
                    _ => (r, c),
                };
                if new != self.sel.cursor || scrolled {
                    self.sel.cursor = new;
                    self.selection_changed(cx);
                }
            }
        }
    }

    fn on_drag_end(&mut self, cx: &mut Context<Self>) {
        if let Some(Drag::Resize { .. }) = self.drag {
            self.save_widths(cx);
        }
        self.drag = None;
        cx.notify();
    }

    fn vthumb(&self, body: Bounds<Pixels>) -> (Pixels, Pixels) {
        let track = body.size.height - self.bar();
        let ch = self.content_h().max(px(1.));
        let h = (track * (track / ch).min(1.)).max(px(24.)).min(track);
        let m = self.max_scroll().y.max(px(1.));
        let y = body.origin.y + (track - h) * (self.scroll.y / m).clamp(0., 1.);
        (y, h)
    }

    fn hthumb(&self, body: Bounds<Pixels>) -> (Pixels, Pixels) {
        let track = body.size.width - self.bar();
        let cw = self.content_w().max(px(1.));
        let w = (track * (track / cw).min(1.)).max(px(24.)).min(track);
        let m = self.max_scroll().x.max(px(1.));
        let x = body.origin.x + (track - w) * (self.scroll.x / m).clamp(0., 1.);
        (x, w)
    }

    fn drag_vbar(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(Drag::VBar { grab }) = self.drag else { return };
        let body = self.body();
        let (_, h) = self.vthumb(body);
        let track = body.size.height - self.bar() - h;
        if track <= px(0.) {
            return;
        }
        let frac = ((pos.y - grab - body.origin.y) / track).clamp(0., 1.);
        self.scroll.y = self.max_scroll().y * frac;
        cx.notify();
    }

    fn drag_hbar(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(Drag::HBar { grab }) = self.drag else { return };
        let body = self.body();
        let (_, w) = self.hthumb(body);
        let track = body.size.width - self.bar() - w;
        if track <= px(0.) {
            return;
        }
        let frac = ((pos.x - grab - body.origin.x) / track).clamp(0., 1.);
        self.scroll.x = self.max_scroll().x * frac;
        cx.notify();
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let mut d = ev.delta.pixel_delta(self.row_h);
        if ev.modifiers.shift && d.x == px(0.) {
            d = point(d.y, px(0.));
        }
        let before = self.scroll;
        self.scroll.x -= d.x;
        self.scroll.y -= d.y;
        self.clamp_scroll();
        if self.scroll != before {
            cx.stop_propagation();
            cx.notify();
        } else if d.x != px(0.) && d.y.abs() < d.x.abs() {
            // Horizontal swipes never scroll the parent.
            cx.stop_propagation();
        }
    }

    fn on_hover(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.drag.is_some() {
            return;
        }
        let l = self.layout.get();
        let pos = ev.position;
        let hover = if !l.bounds.contains(&pos) || pos.x < l.bounds.origin.x + l.gutter_w {
            None
        } else if pos.y < l.bounds.origin.y + self.header_h() {
            let body = self.body();
            self.col_at(pos.x - body.origin.x + self.scroll.x).map(Hover::Header)
        } else {
            match self.cell_at(pos) {
                (Some(r), Some(c)) => Some(Hover::Cell(r, c)),
                _ => None,
            }
        };
        let cmd = ev.modifiers.platform;
        if hover != self.hover || cmd != self.cmd_down {
            self.hover = hover;
            self.cmd_down = cmd;
            cx.notify();
        }
    }

    fn autofit(&mut self, col: usize, cx: &mut Context<Self>) {
        let cw = self.layout.get().char_w.max(px(7.));
        let c = &self.columns[col];
        let header = (c.name.chars().count() as f32 * 7.6 + c.type_name.chars().count().min(18) as f32 * 6.4 + 50.) * self.scale;
        let mut longest = 0usize;
        for r in 0..self.row_count().min(2000) {
            let n = display_text(self.value(r, col), &self.null_text).chars().count().min(120);
            longest = longest.max(n);
        }
        let w = px(header).max(cw * longest as f32 + self.pad() * 2. + px(2.)).max(MIN_COL_W).min(px(900.));
        self.widths[col] = w;
        self.save_widths(cx);
        cx.notify();
    }

    // ---- keyboard ------------------------------------------------------------------------

    fn page_rows(&self) -> usize {
        ((self.body().size.height / self.row_h).floor() as usize).saturating_sub(1).max(1)
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keys typed in child inputs (cell editor, find bar) bubble here: ignore them.
        if self.editor.is_some() || !self.focus.is_focused(window) {
            return;
        }
        let k = &ev.keystroke;
        let m = k.modifiers;
        let (nr, nc) = (self.row_count(), self.columns.len());
        if nr == 0 || nc == 0 {
            return;
        }
        let key = k.key.as_str();
        let cur = self.sel.cursor;
        let has = self.sel.anchor.is_some();
        let go = |this: &mut Self, r: isize, c: isize, cx: &mut Context<Self>| {
            let r = r.clamp(0, nr as isize - 1) as usize;
            let c = c.clamp(0, nc as isize - 1) as usize;
            if m.shift && has {
                this.sel.cursor = (r, c);
                if this.sel.kind != SelKind::Cells {
                    this.sel.kind = SelKind::Cells;
                }
                this.scroll_to(r, Some(c));
                this.selection_changed(cx);
            } else {
                this.select_cell(r, c, false, cx);
            }
            cx.stop_propagation();
        };
        let (r, c) = (cur.0 as isize, cur.1 as isize);
        if m.platform {
            match key {
                "f" if !m.shift => {
                    self.open_find(window, cx);
                    cx.stop_propagation();
                }
                "g" => {
                    if self.find.is_some() {
                        self.find_step(!m.shift, cx);
                        cx.stop_propagation();
                    }
                }
                "a" => {
                    self.select_all(cx);
                    cx.stop_propagation();
                }
                "c" => {
                    self.copy(CopyFormat::Tsv, m.shift, window, cx);
                    cx.stop_propagation();
                }
                "v" => {
                    self.paste(window, cx);
                    cx.stop_propagation();
                }
                "up" => go(self, 0, c, cx),
                "down" => go(self, nr as isize - 1, c, cx),
                "left" => go(self, r, 0, cx),
                "right" => go(self, r, nc as isize - 1, cx),
                "home" => go(self, 0, 0, cx),
                "end" => go(self, nr as isize - 1, nc as isize - 1, cx),
                "backspace" | "delete" => {
                    if self.editable {
                        self.delete_selected_rows(cx);
                        cx.stop_propagation();
                    }
                }
                _ => {}
            }
            return;
        }
        if m.control && !m.alt && key == "f" {
            self.open_find(window, cx);
            cx.stop_propagation();
            return;
        }
        if m.control || m.alt {
            return;
        }
        if !has {
            if matches!(key, "up" | "down" | "left" | "right" | "pageup" | "pagedown" | "home" | "end" | "tab") {
                self.select_cell(0, 0, false, cx);
                cx.stop_propagation();
            }
            return;
        }
        let page = self.page_rows() as isize;
        match key {
            "up" => go(self, r - 1, c, cx),
            "down" => go(self, r + 1, c, cx),
            "left" => go(self, r, c - 1, cx),
            "right" => go(self, r, c + 1, cx),
            "pageup" => go(self, r - page, c, cx),
            "pagedown" => go(self, r + page, c, cx),
            "home" => go(self, r, 0, cx),
            "end" => go(self, r, nc as isize - 1, cx),
            "tab" => {
                let (r2, c2) = step_horiz(cur, nr, nc, if m.shift { -1 } else { 1 });
                self.select_cell(r2, c2, false, cx);
                cx.stop_propagation();
            }
            "enter" | "f2" => {
                if self.editable && !self.is_deleted(cur.0) {
                    self.start_edit(None, window, cx);
                } else {
                    self.explain_read_only(cx);
                    self.open_viewer(cur.0, cur.1, window, cx);
                }
                cx.stop_propagation();
            }
            "space" if m.shift => {
                self.sel.anchor = Some((cur.0, 0));
                self.sel.cursor = (cur.0, nc - 1);
                self.sel.kind = SelKind::Rows;
                self.sel.extra.clear();
                self.selection_changed(cx);
                cx.stop_propagation();
            }
            "escape" => {
                if self.sel.anchor.is_some() {
                    self.clear_selection(cx);
                    cx.stop_propagation();
                }
            }
            "backspace" | "delete" => {
                if !self.guard_edit(cx) {
                    return;
                }
                let full_rows = self.sel.kind == SelKind::Rows || self.selected_rows().len() > 1 && self.ranges().iter().any(|g| g.c0 == 0 && g.c1 == nc - 1);
                if full_rows {
                    self.delete_selected_rows(cx);
                } else {
                    let cells = self.selected_cells();
                    let vals: Vec<_> = cells
                        .into_iter()
                        .map(|(r, c)| ((r, c), if self.columns[c].nullable { Value::Null } else { Value::text("") }))
                        .collect();
                    self.set_cells(vals, cx);
                }
                cx.stop_propagation();
            }
            _ => {
                if let Some(ch) = k.key_char.as_ref().filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control())) {
                    if self.editable && !self.is_deleted(cur.0) {
                        let ch = ch.clone();
                        self.start_edit(Some(ch), window, cx);
                        cx.stop_propagation();
                    } else if !self.editable {
                        cx.emit(GridEvent::EditBlocked);
                    }
                }
            }
        }
    }

    // ---- find ----------------------------------------------------------------------------

    pub fn set_more_rows(&mut self, more: bool, cx: &mut Context<Self>) {
        if self.more_rows != more {
            self.more_rows = more;
            cx.notify();
        }
    }

    /// Opens (or focuses) the find bar; the selected cell's text seeds it when empty.
    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = &self.find {
            f.input.update(cx, |s, cx| {
                s.focus(window, cx);
                s.select_all(window, cx);
            });
            return;
        }
        let placeholder = if self.compact_find { "Find" } else { "Find in rows" };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _window, cx| match ev {
            InputEvent::Change => this.run_find(true, cx),
            InputEvent::PressEnter { shift, .. } => this.find_step(!*shift, cx),
            _ => {}
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        self.find = Some(FindBar {
            input,
            case_sensitive: false,
            whole_word: false,
            matches: Vec::new(),
            set: Default::default(),
            current: None,
            capped: false,
            _sub: sub,
        });
        cx.notify();
    }

    /// Opens the find bar with `term` (also used for offscreen screenshots).
    #[cfg_attr(not(debug_assertions), allow(dead_code))] // only the dev-build debug hooks call it
    pub fn find_text(&mut self, term: String, window: &mut Window, cx: &mut Context<Self>) {
        self.open_find(window, cx);
        if let Some(f) = &self.find {
            f.input.update(cx, |s, cx| s.set_value(term, window, cx));
        }
        self.run_find(true, cx);
    }

    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn toggle_find_option(&mut self, word: bool, cx: &mut Context<Self>) {
        if let Some(f) = self.find.as_mut() {
            if word {
                f.whole_word = !f.whole_word;
            } else {
                f.case_sensitive = !f.case_sensitive;
            }
        }
        self.run_find(true, cx);
    }

    /// Recomputes the matches over all loaded cells; `jump` moves to the first match at or
    /// after the cursor.
    fn run_find(&mut self, jump: bool, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_ref() else { return };
        let term = f.input.read(cx).value().to_string();
        let (case, word) = (f.case_sensitive, f.whole_word);
        let needle = if case { term.clone() } else { term.to_lowercase() };
        let mut matches = Vec::new();
        let mut capped = false;
        if !needle.is_empty() {
            'outer: for r in 0..self.row_count() {
                for c in 0..self.columns.len() {
                    let v = self.value(r, c);
                    if matches!(v, Value::Null | Value::Default) {
                        continue;
                    }
                    let text = display_text(v, "");
                    let hay = if case { text } else { text.to_lowercase() };
                    if find_in(&hay, &needle, word) {
                        matches.push((r, c));
                        if matches.len() >= MAX_MATCHES {
                            capped = true;
                            break 'outer;
                        }
                    }
                }
            }
        }
        let cursor = self.cursor().unwrap_or((0, 0));
        let current = if matches.is_empty() {
            None
        } else if jump {
            Some(matches.iter().position(|m| *m >= cursor).unwrap_or(0))
        } else {
            f.current.map(|i| i.min(matches.len() - 1))
        };
        let f = self.find.as_mut().unwrap();
        f.set = matches.iter().copied().collect();
        f.matches = matches;
        f.current = current;
        f.capped = capped;
        if jump {
            if let Some(i) = current {
                let (r, c) = self.find.as_ref().unwrap().matches[i];
                self.select_cell(r, c, false, cx);
            }
        }
        cx.notify();
    }

    fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        let n = f.matches.len();
        if n == 0 {
            return;
        }
        let i = match f.current {
            None => 0,
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
        };
        f.current = Some(i);
        let (r, c) = f.matches[i];
        self.select_cell(r, c, false, cx);
    }

    fn search_whole_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_ref() else { return };
        let term = f.input.read(cx).value().trim().to_string();
        if term.is_empty() {
            return;
        }
        let case_sensitive = f.case_sensitive;
        self.close_find(window, cx);
        cx.emit(GridEvent::SearchTable { term, case_sensitive });
    }

    fn render_find(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let f = self.find.as_ref()?;
        let theme = cx.theme();
        let term_empty = f.input.read(cx).value().is_empty();
        let counter = if term_empty {
            String::new()
        } else if f.matches.is_empty() {
            "No results".to_string()
        } else {
            format!("{} of {}{}", f.current.map(|i| i + 1).unwrap_or(0), data_ui::fmt_count(f.matches.len() as i64), if f.capped { "+" } else { "" })
        };
        let can_table = self.more_rows && self.source.is_some() && !term_empty;
        if self.compact_find {
            // Tiny box over the right end of the header row: input, "3 of 41", close.
            let h = (self.header_h() - px(6. * self.scale)).max(px(22.));
            return Some(
                div()
                    .absolute()
                    .top(px(3. * self.scale))
                    .right(px(8. * self.scale))
                    .occlude()
                    .child(
                        h_flex()
                            .h(h)
                            .pl(crate::theme::u(8.))
                            .pr(crate::theme::u(2.))
                            .gap(crate::theme::u(4.))
                            .items_center()
                            .rounded(crate::theme::u(5.))
                            .border_1()
                            .border_color(theme.primary.opacity(0.6))
                            .bg(theme.popover)
                            .shadow_md()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_scroll(|_, _, cx| cx.stop_propagation())
                            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                                let k = &ev.keystroke;
                                match (k.key.as_str(), k.modifiers.platform || k.modifiers.control) {
                                    ("escape", _) => {
                                        this.close_find(window, cx);
                                        cx.stop_propagation();
                                    }
                                    ("g", true) => {
                                        this.find_step(!k.modifiers.shift, cx);
                                        cx.stop_propagation();
                                    }
                                    ("f", true) => cx.stop_propagation(),
                                    _ => {}
                                }
                            }))
                            .child(gpui_component::Icon::new(DIcon::Search).xsmall().text_color(theme.muted_foreground))
                            .child(
                                div()
                                    .w(crate::theme::u(130.))
                                    .flex()
                                    .items_center()
                                    .text_size(crate::theme::u(13.))
                                    .child(Input::new(&f.input).appearance(false).bordered(false).xsmall()),
                            )
                            .when(!counter.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(crate::theme::u(12.))
                                        .whitespace_nowrap()
                                        .text_color(if f.matches.is_empty() { theme.red_light } else { theme.muted_foreground })
                                        .child(counter.clone()),
                                )
                            })
                            .child(
                                Button::new("find-close")
                                    .xsmall()
                                    .ghost()
                                    .icon(gpui_component::Icon::new(DIcon::X))
                                    .tooltip("Close (Esc)")
                                    .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
                            ),
                    )
                    .into_any_element(),
            );
        }
        // Zed-style buffer search bar: a row above the grid.
        let toggle = |id: &'static str, icon: DIcon, on: bool, tip: &'static str| {
            let b = Button::new(id).xsmall().icon(gpui_component::Icon::new(icon)).tooltip(tip).toggled(on);
            if on { b } else { b.ghost() }
        };
        Some(
            h_flex()
                .flex_none()
                .w_full()
                .h(crate::theme::u(40.))
                .px(crate::theme::u(8.))
                .gap(crate::theme::u(6.))
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.background)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    let k = &ev.keystroke;
                    match (k.key.as_str(), k.modifiers.platform) {
                        ("escape", _) => {
                            this.close_find(window, cx);
                            cx.stop_propagation();
                        }
                        ("g", true) => {
                            this.find_step(!k.modifiers.shift, cx);
                            cx.stop_propagation();
                        }
                        ("f", true) if !k.modifiers.shift => cx.stop_propagation(),
                        _ => {}
                    }
                }))
                .child(
                    h_flex()
                        .w(crate::theme::u(360.))
                        .flex_shrink(1.)
                        .min_w(crate::theme::u(140.))
                        .h(crate::theme::u(30.))
                        .pl(crate::theme::u(8.))
                        .pr(crate::theme::u(3.))
                        .gap(crate::theme::u(4.))
                        .items_center()
                        .rounded(crate::theme::u(5.))
                        .border_1()
                        .border_color(if !term_empty && f.matches.is_empty() { theme.red.opacity(0.6) } else { theme.primary.opacity(0.55) })
                        .bg(data_ui::recessed(cx))
                        .child(gpui_component::Icon::new(DIcon::Search).xsmall().text_color(theme.muted_foreground))
                        .child(div().flex_1().min_w_0().flex().items_center().text_size(crate::theme::u(13.5)).child(Input::new(&f.input).appearance(false).bordered(false).xsmall()))
                        .child(toggle("find-case", DIcon::CaseSensitive, f.case_sensitive, "Match case").on_click(cx.listener(|this, _, _, cx| this.toggle_find_option(false, cx))))
                        .child(toggle("find-word", DIcon::WholeWord, f.whole_word, "Match whole word").on_click(cx.listener(|this, _, _, cx| this.toggle_find_option(true, cx)))),
                )
                .child(
                    div()
                        .flex_none()
                        .min_w(crate::theme::u(64.))
                        .text_size(crate::theme::u(12.5))
                        .whitespace_nowrap()
                        .text_color(if !term_empty && f.matches.is_empty() { theme.red_light } else { theme.muted_foreground })
                        .child(counter),
                )
                .child(data_ui::icon_button("find-prev", DIcon::ChevronUp, "Previous match (⇧↵ / ⇧⌘G)").on_click(cx.listener(|this, _, _, cx| this.find_step(false, cx))))
                .child(data_ui::icon_button("find-next", DIcon::ChevronDown, "Next match (↵ / ⌘G)").on_click(cx.listener(|this, _, _, cx| this.find_step(true, cx))))
                .when(can_table, |el| {
                    el.child(
                        Button::new("find-table")
                            .small()
                            .ghost()
                            .icon(gpui_component::Icon::new(DIcon::Funnel))
                            .label("Search whole table")
                            .tooltip("Only the loaded rows are searched: filter the whole table with LIKE instead")
                            .on_click(cx.listener(|this, _, window, cx| this.search_whole_table(window, cx))),
                    )
                })
                .child(div().flex_1())
                .child(data_ui::icon_button("find-close", DIcon::X, "Close (Esc)").on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))))
                .into_any_element(),
        )
    }

    // ---- editing -------------------------------------------------------------------------

    /// Starts editing the cursor cell (`initial` replaces the value, e.g. a typed character).
    /// Multi-line / long values open the value editor dialog instead.
    /// Table tabs that can't be edited (read-only connection, no primary key) say why when
    /// the user tries; console results are read-only by nature and stay quiet.
    fn explain_read_only(&mut self, cx: &mut Context<Self>) {
        if !self.editable && self.source.is_some() && !self.client_sort {
            cx.emit(GridEvent::EditBlocked);
        }
    }

    pub fn start_edit(&mut self, initial: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        // An open editor (e.g. ⇧⌘N while typing) keeps its text instead of being dropped.
        self.commit_edit(window, cx);
        let Some((r, c)) = self.cursor() else { return };
        if !self.guard_edit(cx) {
            return;
        }
        let current = self.value(r, c).clone();
        let text = match &current {
            Value::Null | Value::Default => String::new(),
            v => v.as_display().unwrap_or_default(),
        };
        let long = matches!(current, Value::LongText { .. })
            || text.contains('\n')
            || text.len() > 300
            || matches!(self.columns[c].kind, ValueKind::Json | ValueKind::Text) && text.len() > 60;
        if long && initial.is_none() {
            self.open_value_editor(r, c, window, cx);
            return;
        }
        if matches!(current, Value::Binary { .. }) {
            self.open_viewer(r, c, window, cx);
            return;
        }
        let initial_typed = initial.is_some();
        let value = initial.unwrap_or(text);
        let placeholder: SharedString = match current {
            Value::Null => self.null_text.clone(),
            Value::Default => "DEFAULT".into(),
            _ => "".into(),
        };
        let input = cx.new(|cx| InputState::new(window, cx).default_value(value).placeholder(placeholder));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::PressEnter { shift, .. } => {
                let shift = *shift;
                this.commit_edit(window, cx);
                if let Some((r, c)) = this.cursor() {
                    let nr = this.row_count();
                    let r2 = if shift { r.saturating_sub(1) } else { (r + 1).min(nr.saturating_sub(1)) };
                    this.select_cell(r2, c, false, cx);
                }
                window.focus(&this.focus, cx);
            }
            InputEvent::Blur => {
                if this.editor.is_some() {
                    this.commit_edit(window, cx);
                }
            }
            _ => {}
        });
        let typed = initial_typed;
        let numeric = self.columns[c].kind.is_numeric();
        input.update(cx, |s, cx| {
            if numeric {
                s.set_text_align(TextAlign::Right, cx);
            }
            let len = s.value().len();
            // A typed character replaces the value (caret after it); otherwise select all.
            s.set_selected_range(if typed { len..len } else { 0..len }, cx);
        });
        // Focus after this mouse/key event has been handled (the grid takes focus on mouse down).
        let focus_input = input.clone();
        cx.defer_in(window, move |_, window, cx| {
            focus_input.update(cx, |s, cx| s.focus(window, cx));
        });
        self.drag = None;
        self.scroll_to(r, Some(c));
        self.editor = Some(CellEditor { row: r, col: c, input, _sub: sub });
        cx.notify();
    }

    /// Applies the inline editor's text to the edited cell (or all selected cells).
    pub fn commit_edit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(ed) = self.editor.take() else { return };
        let text = ed.input.read(cx).value().to_string();
        let original = self.value(ed.row, ed.col).clone();
        let unchanged = match &original {
            Value::Null | Value::Default => text.is_empty(),
            v => v.as_display().as_deref() == Some(text.as_str()),
        };
        if !unchanged {
            let targets: Vec<(usize, usize)> = if self.is_selected(ed.row, ed.col) && self.selected_cells().len() > 1 {
                self.selected_cells()
            } else {
                vec![(ed.row, ed.col)]
            };
            let cells = targets
                .into_iter()
                .map(|(r, c)| ((r, c), parse_input(&self.columns[c], &text)))
                .collect();
            self.set_cells(cells, cx);
        }
        cx.notify();
    }

    pub fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    // ---- copy / paste --------------------------------------------------------------------

    fn copy_data(&self) -> Option<(Vec<String>, Vec<Vec<Value>>)> {
        let rows = self.selected_rows();
        let cols = self.selected_cols();
        if rows.is_empty() || cols.is_empty() {
            return None;
        }
        let names = cols.iter().map(|&c| self.columns[c].name.clone()).collect();
        let data = rows.iter().map(|&r| cols.iter().map(|&c| self.value(r, c).clone()).collect()).collect();
        Some((names, data))
    }

    pub fn copy(&mut self, format: CopyFormat, header: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((names, data)) = self.copy_data() else { return };
        let text = copy::render(format, &names, &data, header || matches!(format, CopyFormat::Markdown), &self.null_text);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        if let Some(note) = copied_note(data.iter().flatten()) {
            window.push_notification(note, cx);
        }
    }

    pub fn copy_sql(&mut self, kind: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(src) = self.source.clone() else { return };
        let rows = self.selected_rows();
        if rows.is_empty() {
            return;
        }
        let columns: Vec<String> = self.columns.iter().map(|c| c.name.clone()).collect();
        let req = CopySqlRequest {
            conn_id: src.conn_id,
            schema: src.schema,
            table: src.table,
            kind: kind.into(),
            columns,
            rows: rows.iter().map(|&r| self.row_values(r)).collect(),
            pk_cols: self.columns.iter().filter(|c| c.pk).map(|c| c.name.clone()).collect(),
        };
        let task = state::run(cx, move |core| core.copy_as_sql(&req));
        cx.spawn_in(window, async move |_, cx| {
            let res = task.await;
            cx.update(|window, cx| match res {
                Ok(sql) => cx.write_to_clipboard(ClipboardItem::new_string(sql)),
                Err(e) => window.push_notification(format!("Copy as SQL failed: {e}"), cx),
            })
            .ok();
        })
        .detach();
    }

    pub fn paste(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_edit(cx) {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else { return };
        let grid = copy::parse_delimited(&text);
        if grid.is_empty() {
            return;
        }
        let Some((r0, c0)) = self.ranges().first().map(|g| (g.r0, g.c0)).or(self.cursor()) else { return };
        let nc = self.columns.len();
        let mut cells = Vec::new();
        // one undo step for the whole paste, and none when it changed nothing
        let before = self.snap();
        self.undo_hold = true;
        if grid.len() == 1 && grid[0].len() == 1 && self.selected_cells().len() > 1 {
            for (r, c) in self.selected_cells() {
                cells.push(((r, c), parse_input(&self.columns[c], &grid[0][0])));
            }
        } else {
            let needed = r0 + grid.len();
            while self.row_count() < needed {
                self.inserted.push(vec![Value::Default; nc]);
            }
            for (i, line) in grid.iter().enumerate() {
                for (j, s) in line.iter().enumerate() {
                    let c = c0 + j;
                    if c >= nc {
                        break;
                    }
                    let v = if s == self.null_text.as_ref() && !s.is_empty() { Value::Null } else { parse_input(&self.columns[c], s) };
                    cells.push(((r0 + i, c), v));
                }
            }
            let r1 = r0 + grid.len() - 1;
            let c1 = (c0 + grid.iter().map(|l| l.len()).max().unwrap_or(1) - 1).min(nc - 1);
            self.sel = Selection { anchor: Some((r0, c0)), cursor: (r1, c1), kind: SelKind::Cells, extra: Vec::new() };
        }
        self.set_cells(cells, cx);
        self.undo_hold = false;
        if before != self.snap() {
            self.record_undo(before);
        }
    }

    // ---- navigation ----------------------------------------------------------------------

    /// FK targets for a cell: (label, table, where).
    fn fk_targets(&self, r: usize, c: usize) -> Vec<(String, TableRef, String)> {
        let Some(src) = &self.source else {
            // Console results: single-column FKs only (from the result metadata).
            let Some(fk) = &self.columns[c].fk else { return vec![] };
            let Some(conn) = self.console_conn() else { return vec![] };
            let v = self.value(r, c);
            return where_of(self.driver, &[(&fk.column, v)])
                .map(|w| vec![(format!("{}.{}", fk.table, fk.column), TableRef { conn_id: conn, schema: fk.schema.clone(), table: fk.table.clone() }, w)])
                .unwrap_or_default();
        };
        let col = &self.columns[c];
        let idx = |name: &str| self.columns.iter().position(|c| c.name == name);
        let mut out = Vec::new();
        let outs: Vec<&ForeignKey> = self.links.0.iter().filter(|f| f.columns.contains(&col.name)).collect();
        if !outs.is_empty() {
            for fk in outs {
                let vals: Option<Vec<(&str, &Value)>> = fk
                    .columns
                    .iter()
                    .zip(&fk.ref_columns)
                    .map(|(lc, rc)| idx(lc).map(|i| (rc.as_str(), self.value(r, i))))
                    .collect();
                if let Some(w) = vals.and_then(|v| where_of(self.driver, &v)) {
                    let schema = if fk.ref_schema.is_empty() { src.schema.clone() } else { fk.ref_schema.clone() };
                    out.push((
                        format!("{}.{}", fk.ref_table, fk.ref_columns.join(", ")),
                        TableRef { conn_id: src.conn_id.clone(), schema, table: fk.ref_table.clone() },
                        w,
                    ));
                }
            }
        } else if let Some(fk) = &col.fk {
            if let Some(w) = where_of(self.driver, &[(&fk.column, self.value(r, c))]) {
                let schema = if fk.schema.is_empty() { src.schema.clone() } else { fk.schema.clone() };
                out.push((format!("{}.{}", fk.table, fk.column), TableRef { conn_id: src.conn_id.clone(), schema, table: fk.table.clone() }, w));
            }
        }
        for fk in self.links.1.iter().filter(|f| f.ref_columns.contains(&col.name)) {
            let vals: Option<Vec<(&str, &Value)>> = fk
                .ref_columns
                .iter()
                .zip(&fk.columns)
                .map(|(rc, lc)| idx(rc).map(|i| (lc.as_str(), self.value(r, i))))
                .collect();
            if let Some(w) = vals.and_then(|v| where_of(self.driver, &v)) {
                let schema = if fk.schema.is_empty() { src.schema.clone() } else { fk.schema.clone() };
                out.push((
                    format!("← {}.{}", fk.table, fk.columns.join(", ")),
                    TableRef { conn_id: src.conn_id.clone(), schema, table: fk.table.clone() },
                    w,
                ));
            }
        }
        out
    }

    fn console_conn(&self) -> Option<String> {
        self.console_conn.clone()
    }

    fn navigate_fk(&mut self, r: usize, c: usize, cx: &mut Context<Self>) -> bool {
        let Some((_, table, where_clause)) = self.fk_targets(r, c).into_iter().next() else { return false };
        cx.emit(GridEvent::Navigate { table, where_clause });
        true
    }

    // ---- value viewer / editor -----------------------------------------------------------

    /// Opens a dialog showing the full value (JSON pretty-printed). Loads truncated values.
    pub fn open_viewer(&mut self, r: usize, c: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.open_value_dialog(r, c, false, window, cx);
    }

    pub fn open_value_editor(&mut self, r: usize, c: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.open_value_dialog(r, c, true, window, cx);
    }

    fn open_value_dialog(&mut self, r: usize, c: usize, editable: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(col) = self.columns.get(c).cloned() else { return };
        let value = self.value(r, c).clone();
        let is_json = col.kind == ValueKind::Json || looks_like_json(&value);
        let text = value_full_text(&value, is_json);
        let truncated = matches!(value, Value::LongText { .. } | Value::Binary { truncated: true, .. });
        // Short values get a short editor; long or truncated ones the full height.
        let est_lines: usize = text.lines().map(|l| l.chars().count() / 80 + 1).sum::<usize>().max(1);
        let editor_h = if truncated { px(380.) } else { px((est_lines as f32 * 20. + 28.).clamp(110., 380.)) };
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(if is_json { "json" } else { "text" })
                .line_number(false)
                .soft_wrap(true)
                .folding(false)
                .default_value(text.clone())
        });
        // The text Apply compares against: an unchanged editor stages nothing (JSON is shown
        // pretty-printed, so the raw text would never match). `None` while a truncated value is
        // still loading: applying the preview would overwrite the stored value with a cut copy.
        let baseline: Rc<std::cell::RefCell<Option<String>>> =
            Rc::new(std::cell::RefCell::new((!truncated).then(|| text.clone())));
        // Load the full value of truncated cells.
        if truncated && r < self.rows.len() {
            if let Some(src) = self.source.clone() {
                let pk: BTreeMap<String, Value> = self
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.pk)
                    .map(|(i, c)| (c.name.clone(), self.rows[r][i].clone()))
                    .collect();
                if !pk.is_empty() {
                    let req = dbviewer_core::CellRequest { conn_id: src.conn_id, schema: src.schema, table: src.table, pk, column: col.name.clone() };
                    let task = state::run(cx, move |core| core.cell_value(&req));
                    let editor = editor.clone();
                    let baseline = baseline.clone();
                    let preview = text.clone();
                    cx.spawn_in(window, async move |_, cx| {
                        if let Ok(v) = task.await {
                            let full = value_full_text(&v, is_json);
                            cx.update(|window, cx| {
                                editor.update(cx, |e, cx| {
                                    // don't clobber what the user typed while the value loaded
                                    if e.value().as_ref() == preview.as_str() {
                                        e.set_value(full.clone(), window, cx);
                                        *baseline.borrow_mut() = Some(full);
                                    }
                                })
                            })
                            .ok();
                        }
                    })
                    .detach();
                }
            }
        }
        let weak = cx.entity().downgrade();
        let editable = editable && self.editable && !matches!(value, Value::Binary { .. });
        let title: SharedString = format!("{} · {}", col.name, col.type_name).into();
        let size_note: SharedString = match &value {
            Value::LongText { size, .. } | Value::Binary { size, .. } => format!("{} bytes", data_ui::fmt_count(*size as i64)).into(),
            Value::Null => "NULL".into(),
            v => format!("{} chars", v.as_display().map(|s| s.chars().count()).unwrap_or(0)).into(),
        };
        let nullable = col.nullable;
        window.open_dialog(cx, move |dialog, _window, cx| {
            let editor = editor.clone();
            let weak = weak.clone();
            let baseline = baseline.clone();
            let theme = cx.theme();
            let mut d = dialog
                .title(
                    h_flex()
                        .gap_2()
                        .child(title.clone())
                        .child(div().text_size(px(12.)).text_color(theme.muted_foreground).child(size_note.clone())),
                )
                .w(px(720.))
                .child(
                    div()
                        .h(editor_h)
                        .rounded(px(5.))
                        .border_1()
                        .border_color(theme.border)
                        .bg(data_ui::recessed(cx))
                        .overflow_hidden()
                        .child(Editor::new(&editor).readonly(!editable).bordered(false).appearance(false).h(relative(1.))),
                );
            let copy_ed = editor.clone();
            let mut footer = h_flex().w_full().gap_2().justify_end().child(
                gpui_component::button::Button::new("copy-value")
                    .label("Copy")
                    .on_click(move |_, _, cx| {
                        let t = copy_ed.read(cx).value().to_string();
                        cx.write_to_clipboard(ClipboardItem::new_string(t));
                    }),
            );
            if editable {
                if nullable {
                    let weak = weak.clone();
                    footer = footer.child(gpui_component::button::Button::new("set-null").label("Set NULL").on_click(move |_, window, cx| {
                        weak.update(cx, |g, cx| g.set_cells(vec![((r, c), Value::Null)], cx)).ok();
                        window.close_dialog(cx);
                    }));
                }
                let ed = editor.clone();
                footer = footer.child(
                    gpui_component::button::Button::new("apply-value")
                        .label("Apply")
                        .primary()
                        .on_click(move |_, window, cx| {
                            let text = ed.read(cx).value().to_string();
                            let base = baseline.borrow().clone();
                            match base {
                                None => {
                                    window.push_notification("The full value is not loaded; applying would cut it off.", cx);
                                    return;
                                }
                                Some(b) if b == text => {
                                    window.close_dialog(cx);
                                    return;
                                }
                                Some(_) => {}
                            }
                            weak.update(cx, |g, cx| {
                                let v = parse_input(&g.columns[c], &text);
                                g.set_cells(vec![((r, c), v)], cx)
                            })
                            .ok();
                            window.close_dialog(cx);
                        }),
                );
            } else {
                footer = footer.child(
                    gpui_component::button::Button::new("close-value")
                        .label("Close")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                );
            }
            d = d.footer(footer);
            d
        });
    }

    // ---- context menu --------------------------------------------------------------------

    /// Updates the selection for a right-click at `pos` and describes the menu to show.
    fn menu_info(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) -> MenuInfo {
        let l = self.layout.get();
        let mut info = MenuInfo { editable: self.editable, source: self.source.is_some(), ..Default::default() };
        if pos.y < l.bounds.origin.y + self.header_h() {
            if pos.x >= l.bounds.origin.x + l.gutter_w {
                let body = self.body();
                info.header_col = self.col_at(pos.x - body.origin.x + self.scroll.x);
                info.col_name = info.header_col.map(|c| self.columns[c].name.clone()).unwrap_or_default();
            }
            return info;
        }
        let (row, col) = self.cell_at(pos);
        if let Some(r) = row {
            // the gutter maps to no (or an arbitrary scrolled) column: it is a row click
            if pos.x < l.bounds.origin.x + l.gutter_w {
                if !self.selected_rows().contains(&r) {
                    let nc = self.columns.len();
                    self.sel = Selection { anchor: Some((r, 0)), cursor: (r, nc.saturating_sub(1)), kind: SelKind::Rows, extra: Vec::new() };
                    self.selection_changed(cx);
                }
            } else if let Some(c) = col.filter(|c| !self.is_selected(r, *c)) {
                self.select_cell(r, c, false, cx);
            }
        }
        info.has = self.has_selection();
        info.cur = self.cursor();
        if let Some((r, c)) = info.cur {
            info.nullable = self.columns.get(c).is_some_and(|c| c.nullable);
            info.value = Some(self.value(r, c).clone());
            info.targets = self.fk_targets(r, c);
            let rows = self.selected_rows();
            info.all_deleted = !rows.is_empty() && rows.iter().all(|r| self.deleted.contains(r));
            info.nrows = rows.len();
        }
        info
    }

    // ---- painting ------------------------------------------------------------------------

    fn prepaint_frame(&self, bounds: Bounds<Pixels>, window: &mut Window, cx: &App) -> Frame {
        let sc = self.scale;
        let sp = |v: f32| px(v * sc);
        let theme = cx.theme();
        let mono = font(theme.mono_font_family.clone());
        let ui = font(theme.font_family.clone());
        let mut italic = mono.clone();
        italic.style = FontStyle::Italic;
        let mut header_font = ui.clone();
        header_font.weight = FontWeight::MEDIUM;
        let ts = window.text_system().clone();
        let char_w = ts.shape_line("0000000000".into(), sp(13.5), &[run(10, mono.clone(), theme.foreground)], None).width / 10.;
        let gutter_w = self.gutter_w();
        self.layout.set(Layout { bounds, gutter_w, char_w });

        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let border = theme.border;
        let accent = theme.primary;
        let recessed: Hsla = data_ui::recessed(cx);
        let mut f = Frame::default();
        let body = Bounds::new(
            point(bounds.origin.x + gutter_w, bounds.origin.y + self.header_h()),
            size((bounds.size.width - gutter_w).max(sp(0.)), (bounds.size.height - self.header_h()).max(sp(0.))),
        );
        f.body = body;
        f.bounds = bounds;
        f.header_h = self.header_h();
        f.line_h = sp(18.);
        f.gline_h = sp(16.);
        let nr = self.row_count();
        let row_h = self.row_h;
        let first = (self.scroll.y / row_h).floor().max(0.) as usize;
        let last = (((self.scroll.y + body.size.height) / row_h).ceil() as usize).min(nr);
        let cols = self.visible_cols(body.size.width);
        let ranges = self.ranges();
        let editing = self.editor.as_ref().map(|e| (e.row, e.col));
        let text_y = (row_h - sp(18.)) / 2.;

        // Body rows.
        let sel_bg = accent.opacity(0.16);
        let mut col_xs: Vec<(usize, Pixels, Pixels)> = Vec::new();
        {
            let mut x = self.col_x(cols.start);
            for c in cols.clone() {
                col_xs.push((c, body.origin.x + x - self.scroll.x, self.widths[c]));
                x += self.widths[c];
            }
        }
        for r in first..last {
            let y = body.origin.y + row_h * r as f32 - self.scroll.y;
            let inserted = self.is_inserted(r);
            let deleted = self.is_deleted(r);
            let row_rect = Bounds::new(point(body.origin.x, y), size(body.size.width, row_h));
            if inserted {
                f.quads.push(fill(row_rect, theme.green.opacity(0.06)));
            } else if deleted {
                f.quads.push(fill(row_rect, theme.red.opacity(0.07)));
            }
            if matches!(self.hover, Some(Hover::Cell(hr, _)) if hr == r) && self.drag.is_none() {
                f.quads.push(fill(row_rect, theme.foreground.opacity(0.025)));
            }
            for &(c, x, w) in &col_xs {
                let cell = Bounds::new(point(x, y), size(w, row_h));
                if self.edits.contains_key(&(r, c)) {
                    f.quads.push(fill(cell, theme.yellow.opacity(0.13)));
                }
                if let Some(fb) = &self.find {
                    if fb.set.contains(&(r, c)) {
                        let current = fb.current.map(|i| fb.matches[i]) == Some((r, c));
                        f.quads.push(fill(cell, theme.yellow.opacity(if current { 0.42 } else { 0.16 })));
                    }
                }
                if ranges.iter().any(|g| g.contains(r, c)) {
                    f.quads.push(fill(cell, sel_bg));
                }
                if editing == Some((r, c)) {
                    continue;
                }
                let col = &self.columns[c];
                let v = self.value(r, c);
                let max_chars = (((w - self.pad() * 2.) / char_w).floor().max(1.)) as usize;
                let (text, font_, color) = match v {
                    Value::Null => (self.null_text.to_string(), italic.clone(), muted.opacity(0.75)),
                    Value::Default => ("DEFAULT".to_string(), italic.clone(), muted),
                    other => (display_text(other, &self.null_text), mono.clone(), if deleted { muted } else { fg }),
                };
                if text.is_empty() {
                    continue;
                }
                let text = truncate_chars(&text, max_chars);
                let len = text.len();
                let mut tr = run(len, font_, color);
                if deleted {
                    tr.strikethrough = Some(StrikethroughStyle { thickness: sp(1.), color: Some(muted) });
                }
                let fk_hot = col.fk.is_some() && self.cmd_down && self.hover == Some(Hover::Cell(r, c)) && !v.is_null();
                if fk_hot {
                    tr.color = theme.link;
                    tr.underline = Some(UnderlineStyle { thickness: sp(1.), color: Some(theme.link), wavy: false });
                }
                let line = ts.shape_line(text.into(), sp(13.5), &[tr], None);
                let right = col.kind.is_numeric() || matches!(v, Value::Int { .. } | Value::Float { .. });
                let tx = if right { x + w - self.pad() - line.width } else { x + self.pad() };
                f.texts.push((line, point(tx, y + text_y), Some(cell)));
            }
            // Row hairline.
            f.quads.push(fill(Bounds::new(point(body.origin.x, y + row_h - sp(1.)), size(body.size.width, sp(1.))), border.opacity(0.45)));
        }
        // Column hairlines in the body.
        for &(_, x, w) in &col_xs {
            let lx = x + w - sp(1.);
            let rows_h = (row_h * nr as f32 - self.scroll.y).min(body.size.height).max(sp(0.));
            f.quads.push(fill(Bounds::new(point(lx, body.origin.y), size(sp(1.), rows_h)), border.opacity(0.45)));
        }
        // Cursor outline.
        if let Some((cr, cc)) = self.cursor() {
            if cr >= first && cr < last && cols.contains(&cc) {
                let b = self.cell_bounds_in(body, cr, cc);
                f.overlay.push(outline(b, accent, BorderStyle::Solid));
            }
        }
        if nr == 0 && self.loading {
            // Skeleton: muted bars per column (placeholder columns when none are known yet).
            let skel: Vec<(Pixels, Pixels)> = if col_xs.is_empty() {
                (0..8).map(|i| (body.origin.x + sp(150.) * i as f32, sp(150.))).collect()
            } else {
                col_xs.iter().map(|&(_, x, w)| (x, w)).collect()
            };
            let bar = muted.opacity(0.13);
            for r in 0..12usize {
                let y = body.origin.y + row_h * r as f32;
                if y > body.bottom() {
                    break;
                }
                for (i, &(x, w)) in skel.iter().enumerate() {
                    let h = ((r * 7 + i * 13) % 10) as f32 / 10.;
                    let bw = ((w - sp(20.)) * (0.35 + 0.5 * h)).max(sp(12.));
                    f.quads.push(quad(
                        Bounds::new(point(x + sp(10.), y + (row_h - sp(8.)) / 2.), size(bw, sp(8.))),
                        sp(3.),
                        bar,
                        px(0.),
                        transparent_black(),
                        BorderStyle::Solid,
                    ));
                }
            }
            if col_xs.is_empty() {
                for &(x, w) in &skel {
                    f.header.push(quad(
                        Bounds::new(point(x + sp(10.), bounds.origin.y + (self.header_h() - sp(9.)) / 2.), size(w * 0.45, sp(9.))),
                        sp(3.),
                        bar,
                        px(0.),
                        transparent_black(),
                        BorderStyle::Solid,
                    ));
                }
            }
        } else if nr == 0 {
            let line = ts.shape_line(self.empty_text.clone(), sp(13.5), &[run(self.empty_text.len(), ui.clone(), muted)], None);
            f.texts.push((line, point(body.origin.x + sp(12.), body.origin.y + sp(10.)), None));
        } else if self.loading {
            // Refresh / paging: keep the old rows, dimmed.
            f.overlay.push(fill(body, theme.background.opacity(0.45)));
        }

        // Header.
        f.header.push(fill(Bounds::new(bounds.origin, size(bounds.size.width, self.header_h())), recessed));
        for &(c, x, w) in &col_xs {
            let col = &self.columns[c];
            let cell = Bounds::new(point(x, bounds.origin.y), size(w, self.header_h()));
            let hovered = self.hover == Some(Hover::Header(c));
            let col_selected = ranges.iter().any(|g| g.c0 <= c && c <= g.c1 && g.r0 == 0 && g.r1 + 1 >= nr && nr > 0);
            if col_selected {
                f.header.push(fill(cell, accent.opacity(0.12)));
            } else if hovered {
                f.header.push(fill(cell, theme.foreground.opacity(0.035)));
            }
            let mut tx = x + self.pad();
            if col.pk || col.fk.is_some() {
                let icon = if col.pk { DIcon::Key } else { DIcon::Link };
                let color = if col.pk { theme.yellow.opacity(0.85) } else { theme.blue.opacity(0.8) };
                f.svgs.push((Bounds::new(point(tx, bounds.origin.y + sp(9.)), size(sp(12.), sp(12.))), icon.path(), color, cell));
                tx += sp(16.);
            }
            let name_line = ts.shape_line(col.name.clone().into(), sp(13.), &[run(col.name.len(), header_font.clone(), fg)], None);
            let name_w = name_line.width;
            f.htexts.push((name_line, point(tx, bounds.origin.y + sp(7.)), cell));
            tx += name_w + sp(6.);
            let ty = short_type(&col.type_name);
            if !ty.is_empty() {
                let tl = ts.shape_line(ty.clone().into(), sp(11.5), &[run(ty.len(), ui.clone(), muted.opacity(0.8))], None);
                f.htexts.push((tl, point(tx, bounds.origin.y + sp(8.)), cell));
            }
            // Sort indicator / filter icon at the right.
            let mut rx = x + w - self.pad();
            let filtered = self.filtered.contains(&col.name);
            if self.source.is_some() && !self.client_sort && (filtered || hovered) {
                let color = if filtered { accent } else { muted.opacity(0.7) };
                rx -= sp(12.);
                f.svgs.push((Bounds::new(point(rx, bounds.origin.y + sp(9.)), size(sp(12.), sp(12.))), DIcon::Funnel.path(), color, cell));
                rx -= sp(4.);
            }
            if let Some(i) = self.sort.iter().position(|(n, _)| *n == col.name) {
                let desc = self.sort[i].1;
                let mut s = if desc { "↓".to_string() } else { "↑".to_string() };
                if self.sort.len() > 1 {
                    s.push_str(&(i + 1).to_string());
                }
                let l = ts.shape_line(s.clone().into(), sp(11.5), &[run(s.len(), ui.clone(), accent)], None);
                rx -= l.width;
                f.htexts.push((l, point(rx, bounds.origin.y + sp(8.)), cell));
            }
            f.header.push(fill(Bounds::new(point(x + w - sp(1.), bounds.origin.y + sp(6.)), size(sp(1.), self.header_h() - sp(12.))), border));
            // Resize grab hitbox.
            f.resize_zones.push(Bounds::new(point(x + w - self.grab(), bounds.origin.y), size(self.grab() * 2., self.header_h())));
        }
        f.header.push(fill(Bounds::new(point(bounds.origin.x, bounds.origin.y + self.header_h() - sp(1.)), size(bounds.size.width, sp(1.))), border));

        // Gutter.
        let gutter = Bounds::new(point(bounds.origin.x, bounds.origin.y + self.header_h()), size(gutter_w, body.size.height));
        f.gutter.push(fill(gutter, recessed));
        // only the visible rows: a whole-column selection would otherwise build a set of every row per frame
        let sel_rows: BTreeSet<usize> = (first..last).filter(|r| ranges.iter().any(|g| g.r0 <= *r && *r <= g.r1)).collect();
        for r in first..last {
            let y = body.origin.y + row_h * r as f32 - self.scroll.y;
            let rect = Bounds::new(point(bounds.origin.x, y), size(gutter_w, row_h));
            let (label, color) = if self.is_inserted(r) {
                ("+".to_string(), theme.green)
            } else if self.is_deleted(r) {
                ("−".to_string(), theme.red)
            } else {
                ((self.row_offset + r as i64 + 1).to_string(), if sel_rows.contains(&r) { fg } else { muted.opacity(0.7) })
            };
            if sel_rows.contains(&r) {
                f.gutter.push(fill(rect, accent.opacity(0.12)));
            }
            if r < self.rows.len() && (0..self.columns.len()).any(|c| self.edits.contains_key(&(r, c))) {
                f.gutter.push(fill(Bounds::new(rect.origin, size(sp(2.), row_h)), theme.yellow));
            }
            let l = ts.shape_line(label.clone().into(), sp(12.), &[run(label.len(), mono.clone(), color)], None);
            let lx = bounds.origin.x + gutter_w - sp(8.) - l.width;
            f.gtexts.push((l, point(lx, y + (row_h - sp(16.)) / 2.)));
        }
        f.gutter.push(fill(Bounds::new(point(bounds.origin.x + gutter_w - sp(1.), bounds.origin.y), size(sp(1.), bounds.size.height)), border));
        // Corner.
        f.gutter.push(fill(Bounds::new(bounds.origin, size(gutter_w - sp(1.), self.header_h() - sp(1.))), recessed));

        // Scrollbars.
        let m = point(
            (self.content_w() - body.size.width + self.bar()).max(sp(0.)),
            (self.content_h() - body.size.height + self.bar()).max(sp(0.)),
        );
        let thumb = theme.scrollbar_thumb;
        let active = self.drag.is_some_and(|d| matches!(d, Drag::VBar { .. } | Drag::HBar { .. }));
        let thumb_c = if active { theme.scrollbar_thumb_hover } else { thumb };
        if m.y > sp(0.) {
            let (y, h) = self.vthumb(body);
            f.overlay.push(quad(
                Bounds::new(point(bounds.right() - self.bar() + sp(2.), y + sp(2.)), size(self.bar() - sp(4.), h - sp(4.))),
                sp(3.),
                thumb_c,
                sp(0.),
                transparent_black(),
                BorderStyle::Solid,
            ));
        }
        if m.x > sp(0.) {
            let (x, w) = self.hthumb(body);
            f.overlay.push(quad(
                Bounds::new(point(x + sp(2.), bounds.bottom() - self.bar() + sp(2.)), size(w - sp(4.), self.bar() - sp(4.))),
                sp(3.),
                thumb_c,
                sp(0.),
                transparent_black(),
                BorderStyle::Solid,
            ));
        }
        f
    }

    fn cell_bounds_in(&self, body: Bounds<Pixels>, r: usize, c: usize) -> Bounds<Pixels> {
        Bounds::new(
            point(body.origin.x + self.col_x(c) - self.scroll.x, body.origin.y + self.row_h * r as f32 - self.scroll.y),
            size(self.widths[c], self.row_h),
        )
    }
}

fn run(len: usize, font: Font, color: Hsla) -> TextRun {
    TextRun { len, font, color, background_color: None, underline: None, strikethrough: None }
}

#[derive(Default)]
struct Frame {
    bounds: Bounds<Pixels>,
    body: Bounds<Pixels>,
    quads: Vec<PaintQuad>,
    texts: Vec<(ShapedLine, Point<Pixels>, Option<Bounds<Pixels>>)>,
    overlay: Vec<PaintQuad>,
    header: Vec<PaintQuad>,
    htexts: Vec<(ShapedLine, Point<Pixels>, Bounds<Pixels>)>,
    svgs: Vec<(Bounds<Pixels>, SharedString, Hsla, Bounds<Pixels>)>,
    gutter: Vec<PaintQuad>,
    gtexts: Vec<(ShapedLine, Point<Pixels>)>,
    resize_zones: Vec<Bounds<Pixels>>,
    hitboxes: Vec<Hitbox>,
    header_h: Pixels,
    line_h: Pixels,
    gline_h: Pixels,
}

fn paint_frame(f: Frame, window: &mut Window, cx: &mut App) {
    window.with_content_mask(Some(ContentMask { bounds: f.body }), |window| {
        for q in f.quads {
            window.paint_quad(q);
        }
        for (line, origin, clip) in f.texts {
            let mask = clip.map(|b| ContentMask { bounds: b.intersect(&f.body) });
            window.with_content_mask(mask, |window| {
                line.paint(origin, f.line_h, TextAlign::Left, None, window, cx).ok();
            });
        }
    });
    let header_area = Bounds::new(f.bounds.origin, size(f.bounds.size.width, f.header_h));
    window.with_content_mask(Some(ContentMask { bounds: header_area }), |window| {
        for q in f.header {
            window.paint_quad(q);
        }
        for (line, origin, clip) in f.htexts {
            let clip = Bounds::new(clip.origin, size((clip.size.width - px(4.)).max(px(0.)), clip.size.height));
            window.with_content_mask(Some(ContentMask { bounds: clip.intersect(&header_area) }), |window| {
                line.paint(origin, f.line_h, TextAlign::Left, None, window, cx).ok();
            });
        }
        for (b, path, color, clip) in f.svgs {
            window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                window.paint_svg(b, path, None, TransformationMatrix::unit(), color, cx).ok();
            });
        }
    });
    window.with_content_mask(Some(ContentMask { bounds: f.bounds }), |window| {
        for q in f.gutter {
            window.paint_quad(q);
        }
        for (line, origin) in f.gtexts {
            line.paint(origin, f.line_h, TextAlign::Left, None, window, cx).ok();
        }
    });
    window.with_content_mask(Some(ContentMask { bounds: f.body }), |window| {
        for q in f.overlay {
            window.paint_quad(q);
        }
    });
    for hb in &f.hitboxes {
        window.set_cursor_style(CursorStyle::ResizeLeftRight, hb);
    }
}

impl Render for DataGrid {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_find {
            self.pending_find = false;
            self.run_find(false, cx);
        }
        self.scale = (f32::from(window.rem_size()) / crate::theme::BASE_FONT).clamp(0.5, 2.5);
        self.row_h = row_height(cx) * self.scale;
        self.null_text = null_text(cx).into();
        let entity = cx.entity();
        let e_pre = entity.clone();
        let e_paint = entity.clone();
        let dragging = self.drag.is_some();
        let canvas_el = canvas(
            move |bounds, window, cx| {
                let mut f = e_pre.read(cx).prepaint_frame(bounds, window, cx);
                f.hitboxes = f.resize_zones.iter().map(|b| window.insert_hitbox(*b, HitboxBehavior::Normal)).collect();
                f
            },
            move |_bounds, f, window, cx| {
                paint_frame(f, window, cx);
                if dragging {
                    let e = e_paint.clone();
                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _window, cx| {
                        if phase == DispatchPhase::Bubble {
                            e.update(cx, |g, cx| g.on_drag_move(ev.position, cx));
                        }
                    });
                    let e = e_paint.clone();
                    window.on_mouse_event(move |_: &MouseUpEvent, phase, _window, cx| {
                        if phase == DispatchPhase::Bubble {
                            e.update(cx, |g, cx| g.on_drag_end(cx));
                        }
                    });
                }
            },
        )
        .size_full();

        let editor_el = self.editor.as_ref().map(|ed| {
            let l = self.layout.get();
            let cb = self.cell_bounds(ed.row, ed.col);
            let x = cb.origin.x - l.bounds.origin.x;
            let y = cb.origin.y - l.bounds.origin.y;
            let theme = cx.theme();
            div()
                .absolute()
                .left(x - px(1.))
                .top(y - px(1.))
                .w(cb.size.width.max(px(140.)) + px(2.))
                .h(self.row_h + px(2.))
                .bg(theme.background)
                .border_1()
                .border_color(theme.primary)
                .px(self.pad() - px(1.))
                .flex()
                .items_center()
                .font_family(theme.mono_font_family.clone())
                .text_size(px(13.5 * self.scale))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    let k = &ev.keystroke;
                    match k.key.as_str() {
                        "escape" => {
                            this.cancel_edit(window, cx);
                            cx.stop_propagation();
                        }
                        "tab" => {
                            this.commit_edit(window, cx);
                            if let Some(cur) = this.cursor() {
                                let (r, c) = step_horiz(cur, this.row_count(), this.columns.len(), if k.modifiers.shift { -1 } else { 1 });
                                this.select_cell(r, c, false, cx);
                            }
                            window.focus(&this.focus, cx);
                            cx.stop_propagation();
                        }
                        _ => {}
                    }
                }))
                .child(
                    Input::new(&ed.input)
                        .xsmall()
                        .appearance(false)
                        .bordered(false)
                        .px_0()
                        .h(self.row_h)
                        .w_full()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(13.5 * self.scale)),
                )
        });

        let find_el = self.render_find(cx);
        let (find_box, find_bar) = if self.compact_find { (find_el, None) } else { (None, find_el) };
        let weak = cx.entity().downgrade();
        div()
            .id("data-grid")
            .key_context("DataGrid")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| this.on_hover(ev, cx)))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered && this.hover.is_some() {
                    this.hover = None;
                    cx.notify();
                }
            }))
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _, cx| {
                if ev.modifiers.platform != this.cmd_down {
                    this.cmd_down = ev.modifiers.platform;
                    if matches!(this.hover, Some(Hover::Cell(_, c)) if this.columns.get(c).is_some_and(|c| c.fk.is_some())) {
                        cx.notify();
                    }
                }
            }))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_action(cx.listener(|this, _: &gpui_component::input::Copy, window, cx| {
                if this.focus.is_focused(window) {
                    this.copy(CopyFormat::Tsv, false, window, cx)
                } else {
                    cx.propagate()
                }
            }))
            .on_action(cx.listener(|this, _: &gpui_component::input::Undo, window, cx| {
                if !(this.focus.is_focused(window) && this.undo(cx)) {
                    cx.propagate()
                }
            }))
            .on_action(cx.listener(|this, _: &gpui_component::input::Redo, window, cx| {
                if !(this.focus.is_focused(window) && this.redo(cx)) {
                    cx.propagate()
                }
            }))
            .on_action(cx.listener(|this, _: &gpui_component::input::Paste, window, cx| {
                if this.focus.is_focused(window) {
                    this.paste(window, cx)
                } else {
                    cx.propagate()
                }
            }))
            .on_action(cx.listener(|this, _: &gpui_component::input::SelectAll, window, cx| {
                if this.focus.is_focused(window) {
                    this.select_all(cx)
                } else {
                    cx.propagate()
                }
            }))
            .when_some(find_bar, |el, bar| el.child(bar))
            .child(div().relative().flex_1().min_h_0().w_full().child(canvas_el).children(editor_el).children(find_box))
            .context_menu(move |menu, window, cx| {
                let pos = window.mouse_position();
                let Some(grid) = weak.upgrade() else { return menu };
                let info = grid.update(cx, |g, cx| g.menu_info(pos, cx));
                build_grid_menu(info, weak.clone(), menu, window, cx)
            })
    }
}

#[derive(Default)]
struct MenuInfo {
    header_col: Option<usize>,
    col_name: String,
    has: bool,
    editable: bool,
    source: bool,
    cur: Option<(usize, usize)>,
    nullable: bool,
    value: Option<Value>,
    targets: Vec<(String, TableRef, String)>,
    nrows: usize,
    all_deleted: bool,
}

type GridFn = fn(&mut DataGrid, &mut Window, &mut Context<DataGrid>);

fn grid_click(weak: &WeakEntity<DataGrid>, f: GridFn) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let weak = weak.clone();
    move |_, window, cx| {
        weak.update(cx, |g, cx| f(g, window, cx)).ok();
    }
}

fn build_grid_menu(info: MenuInfo, weak: WeakEntity<DataGrid>, menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
    if let Some(col) = info.header_col {
        let sort = |desc: Option<bool>| {
            let weak = weak.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                weak.update(cx, |_, cx| cx.emit(GridEvent::SortSet { col, desc })).ok();
            }
        };
        let w1 = weak.clone();
        let w2 = weak.clone();
        let name = info.col_name.clone();
        let mut m = menu;
        if info.source {
            m = m
                .item(PopupMenuItem::new("Sort ascending").on_click(sort(Some(false))))
                .item(PopupMenuItem::new("Sort descending").on_click(sort(Some(true))))
                .item(PopupMenuItem::new("Clear sort").on_click(sort(None)))
                .separator();
        }
        return m
            .item(PopupMenuItem::new("Select column").on_click(move |_, _, cx| {
                w1.update(cx, |g, cx| {
                    let nr = g.row_count();
                    if nr > 0 {
                        g.sel = Selection { anchor: Some((0, col)), cursor: (nr - 1, col), kind: SelKind::Cols, extra: Vec::new() };
                        g.selection_changed(cx);
                    }
                })
                .ok();
            }))
            .item(PopupMenuItem::new("Copy column name").on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))))
            .item(PopupMenuItem::new("Fit width").on_click(move |_, _, cx| {
                w2.update(cx, |g, cx| g.autofit(col, cx)).ok();
            }));
    }
    let mut menu = menu
        .item(PopupMenuItem::new("Copy").disabled(!info.has).on_click(grid_click(&weak, |g, w, cx| g.copy(CopyFormat::Tsv, false, w, cx))))
        .item(PopupMenuItem::new("Copy with headers").disabled(!info.has).on_click(grid_click(&weak, |g, w, cx| g.copy(CopyFormat::Tsv, true, w, cx))));
    let source = info.source;
    let w = weak.clone();
    menu = menu.submenu("Copy as", window, cx, move |m, _, _| {
        let mut m = m
            .item(PopupMenuItem::new("CSV").on_click(grid_click(&w, |g, w, cx| g.copy(CopyFormat::Csv, true, w, cx))))
            .item(PopupMenuItem::new("JSON").on_click(grid_click(&w, |g, w, cx| g.copy(CopyFormat::Json, true, w, cx))))
            .item(PopupMenuItem::new("Markdown").on_click(grid_click(&w, |g, w, cx| g.copy(CopyFormat::Markdown, true, w, cx))))
            .item(PopupMenuItem::new("TSV with headers").on_click(grid_click(&w, |g, w, cx| g.copy(CopyFormat::Tsv, true, w, cx))));
        if source {
            m = m
                .separator()
                .item(PopupMenuItem::new("SQL INSERT").on_click(grid_click(&w, |g, w, cx| g.copy_sql("insert", w, cx))))
                .item(PopupMenuItem::new("SQL UPDATE").on_click(grid_click(&w, |g, w, cx| g.copy_sql("update", w, cx))));
        }
        m
    });
    if info.editable {
        menu = menu.item(PopupMenuItem::new("Paste").on_click(grid_click(&weak, |g, w, cx| g.paste(w, cx))));
    }
    let Some((_, c)) = info.cur else { return menu };
    menu = menu.separator().item(PopupMenuItem::new("View value…").on_click(grid_click(&weak, |g, w, cx| {
        if let Some((r, c)) = g.cursor() {
            g.open_viewer(r, c, w, cx)
        }
    })));
    if info.editable {
        menu = menu
            .item(PopupMenuItem::new("Edit cell").on_click(grid_click(&weak, |g, w, cx| g.start_edit(None, w, cx))))
            .item(PopupMenuItem::new("Set NULL").disabled(!info.nullable).on_click(grid_click(&weak, |g, _, cx| g.set_selected(Value::Null, cx))))
            .item(PopupMenuItem::new("Set DEFAULT").on_click(grid_click(&weak, |g, _, cx| g.set_selected(Value::Default, cx))));
    }
    if source {
        if let Some(value) = info.value.clone() {
            let v2 = value.clone();
            let (w1, w2) = (weak.clone(), weak.clone());
            menu = menu
                .separator()
                .item(PopupMenuItem::new("Filter by this value").on_click(move |_, _, cx| {
                    let v = value.clone();
                    w1.update(cx, |_, cx| cx.emit(GridEvent::FilterByValue { col: c, value: v, exclude: false })).ok();
                }))
                .item(PopupMenuItem::new("Exclude this value").on_click(move |_, _, cx| {
                    let v = v2.clone();
                    w2.update(cx, |_, cx| cx.emit(GridEvent::FilterByValue { col: c, value: v, exclude: true })).ok();
                }));
        }
    }
    if !info.targets.is_empty() {
        menu = menu.separator();
        for (label, table, where_clause) in info.targets {
            let weak = weak.clone();
            menu = menu.item(PopupMenuItem::new(format!("Go to {label}")).on_click(move |_, _, cx| {
                let (table, where_clause) = (table.clone(), where_clause.clone());
                weak.update(cx, |_, cx| cx.emit(GridEvent::Navigate { table, where_clause })).ok();
            }));
        }
    }
    if info.editable {
        let n = info.nrows;
        menu = menu
            .separator()
            .item(
                PopupMenuItem::new(if n > 1 { format!("Duplicate {n} rows") } else { "Duplicate row".into() })
                    .on_click(grid_click(&weak, |g, _, cx| g.duplicate_selected_rows(cx))),
            )
            .item(
                PopupMenuItem::new(if info.all_deleted {
                    "Restore row".to_string()
                } else if n > 1 {
                    format!("Delete {n} rows")
                } else {
                    "Delete row".into()
                })
                .on_click(grid_click(&weak, |g, _, cx| g.delete_selected_rows(cx))),
            );
    }
    menu
}

// ---- helpers ---------------------------------------------------------------------------

fn step_horiz(cur: (usize, usize), nr: usize, nc: usize, dir: isize) -> (usize, usize) {
    let (r, c) = cur;
    if dir > 0 {
        if c + 1 < nc { (r, c + 1) } else if r + 1 < nr { (r + 1, 0) } else { (r, c) }
    } else if c > 0 {
        (r, c - 1)
    } else if r > 0 {
        (r - 1, nc.saturating_sub(1))
    } else {
        (r, c)
    }
}

/// Short display type for the header ("character varying(255)" -> "varchar(255)").
fn short_type(t: &str) -> String {
    let t = t.trim();
    let t = t
        .replace("character varying", "varchar")
        .replace("timestamp without time zone", "timestamp")
        .replace("timestamp with time zone", "timestamptz")
        .replace("double precision", "double");
    if t.chars().count() > 22 { format!("{}…", t.chars().take(21).collect::<String>()) } else { t }
}

/// One-line display text of a value (newlines shown as ⏎, cut at MAX_CELL_CHARS).
/// After a copy: a note when some values were only a preview (long text / truncated binary
/// cells hold the first MAX_CELL_BYTES), so a cut-off copy isn't passed off as complete.
pub fn copied_note<'a>(values: impl IntoIterator<Item = &'a Value>) -> Option<String> {
    let cut = values.into_iter().filter(|v| matches!(v, Value::LongText { .. } | Value::Binary { truncated: true, .. })).count();
    (cut > 0).then(|| format!("Copied; {cut} long value{} cut off (open a cell to copy its full value)", if cut == 1 { " was" } else { "s were" }))
}

pub fn display_text(v: &Value, null_text: &str) -> String {
    let s = match v {
        Value::Null => return null_text.to_string(),
        Value::Default => return "DEFAULT".into(),
        Value::Binary { bytes, size, .. } => {
            if *size as usize <= 32 {
                format!("0x{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
            } else {
                format!("0x{}… ({} bytes)", bytes.iter().take(16).map(|b| format!("{b:02x}")).collect::<String>(), size)
            }
        }
        Value::LongText { text, .. } => {
            let mut t: String = text.chars().take(MAX_CELL_CHARS).collect();
            t.push('…');
            t
        }
        Value::Text { v } => {
            if v.len() > MAX_CELL_CHARS * 4 {
                let mut t: String = v.chars().take(MAX_CELL_CHARS).collect();
                if t.len() < v.len() {
                    t.push('…');
                }
                t
            } else {
                v.clone()
            }
        }
        other => other.as_display().unwrap_or_default(),
    };
    if s.contains(['\n', '\r', '\t']) {
        s.replace("\r\n", "⏎").replace(['\n', '\r'], "⏎").replace('\t', " ")
    } else {
        s
    }
}

/// Substring match; `word` requires non-identifier characters (or the ends) around it.
fn find_in(hay: &str, needle: &str, word: bool) -> bool {
    if !word {
        return hay.contains(needle);
    }
    let is_w = |c: char| c.is_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle).map(|i| i + from) {
        let before = hay[..i].chars().next_back().is_none_or(|c| !is_w(c));
        let after = hay[i + needle.len()..].chars().next().is_none_or(|c| !is_w(c));
        if before && after {
            return true;
        }
        from = i + needle.len().max(1);
        while from < hay.len() && !hay.is_char_boundary(from) {
            from += 1;
        }
        if from >= hay.len() {
            break;
        }
    }
    false
}

/// Orders two non-NULL values: numerically for numeric columns / numbers, else as text.
fn compare_values(a: &Value, b: &Value, numeric: bool) -> std::cmp::Ordering {
    let num = |v: &Value| match v {
        Value::Int { v } => Some(*v as f64),
        Value::Float { v } => Some(*v),
        Value::Bool { v } => Some(*v as i64 as f64),
        Value::Text { v } if numeric => v.trim().parse::<f64>().ok(),
        _ => None,
    };
    if let (Some(x), Some(y)) = (num(a), num(b)) {
        return x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
    }
    let s = |v: &Value| v.as_display().unwrap_or_default();
    s(a).cmp(&s(b))
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut it = s.char_indices();
    match it.nth(max) {
        None => s.to_string(),
        Some(_) => {
            let cut: String = s.chars().take(max.saturating_sub(1)).collect();
            format!("{cut}…")
        }
    }
}

fn looks_like_json(v: &Value) -> bool {
    let s = match v {
        Value::Text { v } => v.as_str(),
        Value::LongText { text, .. } => text.as_str(),
        _ => return false,
    };
    let t = s.trim_start();
    (t.starts_with('{') || t.starts_with('[')) && serde_json::from_str::<serde_json::Value>(s).is_ok()
}

fn value_full_text(v: &Value, json: bool) -> String {
    let s = match v {
        Value::Null => return String::new(),
        Value::Default => return "DEFAULT".into(),
        Value::LongText { text, .. } => text.clone(),
        other => other.as_display().unwrap_or_default(),
    };
    if json {
        if let Ok(j) = serde_json::from_str::<serde_json::Value>(&s) {
            return serde_json::to_string_pretty(&j).unwrap_or(s);
        }
    }
    s
}

/// Converts typed text to a value for the column kind.
pub fn parse_input(col: &GridColumn, text: &str) -> Value {
    let t = text.trim();
    match col.kind {
        ValueKind::Int => t.parse::<i64>().map(|v| Value::Int { v }).unwrap_or_else(|_| empty_or_text(col, text)),
        ValueKind::Float => t.parse::<f64>().map(|v| Value::Float { v }).unwrap_or_else(|_| empty_or_text(col, text)),
        ValueKind::Bool => match t.to_ascii_lowercase().as_str() {
            "true" | "t" | "1" | "yes" | "y" => Value::Bool { v: true },
            "false" | "f" | "0" | "no" | "n" => Value::Bool { v: false },
            _ => empty_or_text(col, text),
        },
        ValueKind::String | ValueKind::Text => Value::text(text),
        _ => empty_or_text(col, text),
    }
}

fn empty_or_text(col: &GridColumn, text: &str) -> Value {
    if text.trim().is_empty() && col.nullable { Value::Null } else { Value::text(text) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn truncation() {
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("hello world", 5), "hell…");
    }

    #[test]
    fn horizontal_steps_wrap() {
        assert_eq!(step_horiz((0, 2), 2, 3, 1), (1, 0));
        assert_eq!(step_horiz((1, 0), 2, 3, -1), (0, 2));
    }

    #[test]
    fn find_matching() {
        assert!(find_in("hello world", "wor", false));
        assert!(!find_in("hello world", "wor", true));
        assert!(find_in("hello world", "world", true));
        assert!(find_in("a_b c", "c", true));
    }

    #[test]
    fn literals() {
        assert_eq!(sql_literal(Driver::Postgres, &Value::text("O'Neil")).unwrap(), "'O''Neil'");
        assert_eq!(sql_literal(Driver::Mysql, &Value::text("a\\' OR 1=1 -- ")).unwrap(), "'a\\\\'' OR 1=1 -- '");
        assert_eq!(where_of(Driver::Mysql, &[("id", &Value::Int { v: 4 })]).unwrap(), "`id` = 4");
    }
}
