//! Metadata: per-driver dispatch and a per (connection, schema) cache of tables + columns,
//! plus the search index and fuzzy object search.
use crate::conn::Pool;
use crate::driver::{Conn, mysql, postgres, sqlite};
use crate::error::Result;
use crate::model::*;
use crate::util::{not_found, now_rfc3339};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Dispatch

pub(crate) fn databases(c: &mut Conn) -> Result<Vec<String>> {
    match c.driver() {
        Driver::Postgres => postgres::databases(c),
        Driver::Mysql => mysql::databases(c),
        Driver::Sqlite => Ok(sqlite::schemas(c)?.into_iter().map(|s| s.name).collect()),
    }
}

pub(crate) fn schemas(c: &mut Conn) -> Result<Vec<SchemaInfo>> {
    match c.driver() {
        Driver::Postgres => postgres::schemas(c),
        Driver::Mysql => mysql::schemas(c),
        Driver::Sqlite => sqlite::schemas(c),
    }
}

pub(crate) fn tables(c: &mut Conn, schema: &str) -> Result<Vec<Table>> {
    match c.driver() {
        Driver::Postgres => postgres::tables(c, schema),
        Driver::Mysql => mysql::tables(c, schema),
        Driver::Sqlite => sqlite::tables(c, schema),
    }
}

pub(crate) fn columns(c: &mut Conn, schema: &str) -> Result<HashMap<String, Vec<Column>>> {
    match c.driver() {
        Driver::Postgres => postgres::columns(c, schema),
        Driver::Mysql => mysql::columns(c, schema),
        Driver::Sqlite => sqlite::columns(c, schema),
    }
}

pub(crate) fn indexes(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<Index>> {
    match c.driver() {
        Driver::Postgres => postgres::indexes(c, schema, table),
        Driver::Mysql => mysql::indexes(c, schema, table),
        Driver::Sqlite => sqlite::indexes(c, schema, table),
    }
}

pub(crate) fn foreign_keys(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<ForeignKey>> {
    match c.driver() {
        Driver::Postgres => postgres::foreign_keys(c, schema, table),
        Driver::Mysql => mysql::foreign_keys(c, schema, table),
        Driver::Sqlite => sqlite::foreign_keys(c, schema, table),
    }
}

pub(crate) fn referenced_by(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<ForeignKey>> {
    match c.driver() {
        Driver::Postgres => postgres::referenced_by(c, schema, table),
        Driver::Mysql => mysql::referenced_by(c, schema, table),
        Driver::Sqlite => sqlite::referenced_by(c, schema, table),
    }
}

pub(crate) fn triggers(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<Trigger>> {
    match c.driver() {
        Driver::Postgres => postgres::triggers(c, schema, table),
        Driver::Mysql => mysql::triggers(c, schema, table),
        Driver::Sqlite => sqlite::triggers(c, schema, table),
    }
}

pub(crate) fn ddl(c: &mut Conn, schema: &str, table: &str) -> Result<String> {
    match c.driver() {
        Driver::Postgres => postgres::ddl(c, schema, table),
        Driver::Mysql => mysql::ddl(c, schema, table),
        Driver::Sqlite => sqlite::ddl(c, schema, table),
    }
}

// ---------------------------------------------------------------------------
// Cache

pub(crate) struct Entry {
    pub tables: Vec<Table>,
    pub columns: HashMap<String, Vec<Column>>,
    pub built_at: String,
}

type Key = (String, String);

#[derive(Default)]
pub(crate) struct Cache {
    entries: Mutex<HashMap<Key, Arc<Entry>>>,
    locks: Mutex<HashMap<Key, Arc<Mutex<()>>>>,
    missing: Mutex<HashMap<String, Instant>>,
    /// Bumped per connection by `invalidate`: a load that read the catalog before an
    /// invalidation (DDL applied meanwhile) returns its result but does not cache it.
    gens: Mutex<HashMap<String, u64>>,
}

const MISS_TTL: Duration = Duration::from_secs(10);

impl Cache {
    pub fn invalidate(&self, conn_id: &str, schema: &str) {
        *self.gens.lock().unwrap().entry(conn_id.to_string()).or_default() += 1;
        self.entries.lock().unwrap().retain(|(c, s), _| !(c == conn_id && (schema.is_empty() || s == schema)));
        let prefix = format!("{conn_id}\x00");
        self.missing.lock().unwrap().retain(|k, _| !k.starts_with(&prefix));
    }

    /// Cached schemas of a connection (no loading).
    pub fn cached(&self, conn_id: &str) -> Vec<(String, Arc<Entry>)> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|((c, _), _)| c == conn_id)
            .map(|((_, s), e)| (s.clone(), e.clone()))
            .collect()
    }

    pub fn load(&self, pool: &Arc<Pool>, schema: &str, refresh: bool) -> Result<Arc<Entry>> {
        let schema = pool.schema(schema);
        let key = (pool.cfg.id.clone(), schema.clone());
        if !refresh {
            if let Some(e) = self.entries.lock().unwrap().get(&key) {
                return Ok(e.clone());
            }
        }
        // single flight per key: concurrent callers share one load
        let lock = self.locks.lock().unwrap().entry(key.clone()).or_default().clone();
        let _g = lock.lock().unwrap();
        if !refresh {
            if let Some(e) = self.entries.lock().unwrap().get(&key) {
                return Ok(e.clone());
            }
        }
        let generation = self.gens.lock().unwrap().get(&key.0).copied().unwrap_or(0);
        let mut c = pool.get()?;
        let tables = tables(&mut c, &schema)?;
        let columns = columns(&mut c, &schema)?;
        let e = Arc::new(Entry { tables, columns, built_at: now_rfc3339() });
        let gens = self.gens.lock().unwrap();
        if gens.get(&key.0).copied().unwrap_or(0) == generation {
            self.entries.lock().unwrap().insert(key, e.clone());
        }
        Ok(e)
    }

    pub fn tables(&self, pool: &Arc<Pool>, schema: &str, refresh: bool) -> Result<Vec<Table>> {
        Ok(self.load(pool, schema, refresh)?.tables.clone())
    }

    pub fn table(&self, pool: &Arc<Pool>, schema: &str, table: &str) -> Option<Table> {
        self.load(pool, schema, false).ok()?.tables.iter().find(|t| t.name == table).cloned()
    }

    /// Columns of one table (NotFound if unknown; reloads once for tables created later).
    pub fn columns(&self, pool: &Arc<Pool>, schema: &str, table: &str, refresh: bool) -> Result<Vec<Column>> {
        let e = self.load(pool, schema, refresh)?;
        if let Some(c) = e.columns.get(table) {
            return Ok(c.clone());
        }
        if !refresh {
            let mk = format!("{}\x00{}\x00{table}", pool.cfg.id, pool.schema(schema));
            let seen = self.missing.lock().unwrap().get(&mk).copied();
            if seen.is_none_or(|at| at.elapsed() > MISS_TTL) {
                let e = self.load(pool, schema, true)?;
                if let Some(c) = e.columns.get(table) {
                    return Ok(c.clone());
                }
                self.missing.lock().unwrap().insert(mk, Instant::now());
            }
        }
        Err(not_found(format!("table {}.{table} not found", pool.schema(schema))))
    }

    pub fn index(&self, pool: &Arc<Pool>, schema: &str, refresh: bool) -> Result<SchemaIndex> {
        let e = self.load(pool, schema, refresh)?;
        Ok(index_of(&pool.cfg.id, &pool.schema(schema), &e))
    }
}

pub(crate) fn index_of(conn_id: &str, schema: &str, e: &Entry) -> SchemaIndex {
    let mut tables: Vec<SchemaIndexTable> = e
        .tables
        .iter()
        .map(|t| {
            let cols = e.columns.get(&t.name);
            SchemaIndexTable {
                name: t.name.clone(),
                kind: t.kind,
                columns: cols.map(|c| c.iter().map(|c| c.name.clone()).collect()).unwrap_or_default(),
                types: cols.map(|c| c.iter().map(|c| c.type_name.clone()).collect()).unwrap_or_default(),
            }
        })
        .collect();
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    SchemaIndex { conn_id: conn_id.into(), schema: schema.into(), tables, built_at: e.built_at.clone() }
}

// ---------------------------------------------------------------------------
// Fuzzy search

/// Splits "sales_order grand" / "sales_order.grand_total" at the last space or dot.
fn split_table_column(q: &str) -> Option<(&str, &str)> {
    let q = q.trim();
    let i = q.rfind([' ', '.'])?;
    if i == 0 || i >= q.len() - 1 {
        return None;
    }
    let (t, c) = (q[..i].trim(), q[i + 1..].trim());
    if t.is_empty() || c.is_empty() { None } else { Some((t, c)) }
}

fn hit_kind(k: TableKind) -> SearchHitKind {
    match k {
        TableKind::Table => SearchHitKind::Table,
        TableKind::View => SearchHitKind::View,
        TableKind::MaterializedView => SearchHitKind::MaterializedView,
    }
}

/// Ranks connections, tables/views, columns and saved queries against `q`.
pub(crate) fn search(
    q: &str,
    conns: &[ConnectionConfig],
    indexes: &[SchemaIndex],
    saved: &[SavedQuery],
    limit: usize,
) -> Vec<SearchHit> {
    use crate::fuzzy::score;
    let limit = if limit == 0 { 50 } else { limit };
    let mut hits = vec![];
    for c in conns {
        if let Some((s, pos)) = score(q, &c.name) {
            hits.push(SearchHit {
                conn_id: c.id.clone(),
                kind: SearchHitKind::Connection,
                label: c.name.clone(),
                score: s + 8.0,
                positions: pos,
                ..Default::default()
            });
        }
    }
    let split = split_table_column(q);
    for idx in indexes {
        for t in &idx.tables {
            if let Some((s, pos)) = score(q, &t.name) {
                hits.push(SearchHit {
                    conn_id: idx.conn_id.clone(),
                    schema: idx.schema.clone(),
                    table: t.name.clone(),
                    kind: hit_kind(t.kind),
                    label: t.name.clone(),
                    score: s + 5.0,
                    positions: pos,
                    ..Default::default()
                });
            }
            let off = t.name.len() + " · ".len();
            if let Some((tq, cq)) = split {
                if let Some((ts, tpos)) = score(tq, &t.name) {
                    for c in &t.columns {
                        if let Some((cs, cpos)) = score(cq, c) {
                            let mut pos = tpos.clone();
                            pos.extend(cpos.iter().map(|p| p + off));
                            hits.push(SearchHit {
                                conn_id: idx.conn_id.clone(),
                                schema: idx.schema.clone(),
                                table: t.name.clone(),
                                column: c.clone(),
                                kind: SearchHitKind::Column,
                                label: format!("{} · {c}", t.name),
                                score: ts + cs,
                                positions: pos,
                                ..Default::default()
                            });
                        }
                    }
                    continue;
                }
            }
            if q.trim().is_empty() {
                continue;
            }
            for c in &t.columns {
                if let Some((s, pos)) = score(q, c) {
                    hits.push(SearchHit {
                        conn_id: idx.conn_id.clone(),
                        schema: idx.schema.clone(),
                        table: t.name.clone(),
                        column: c.clone(),
                        kind: SearchHitKind::Column,
                        label: format!("{} · {c}", t.name),
                        score: s - 10.0 - t.name.len() as f64 * 0.05,
                        positions: pos.iter().map(|p| p + off).collect(),
                        ..Default::default()
                    });
                }
            }
        }
    }
    for sq in saved {
        if let Some((s, pos)) = score(q, &sq.name) {
            hits.push(SearchHit {
                conn_id: sq.conn_id.clone(),
                kind: SearchHitKind::SavedQuery,
                saved_id: sq.id.clone(),
                label: sq.name.clone(),
                score: s + 5.0,
                positions: pos,
                ..Default::default()
            });
        }
    }
    hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.label.cmp(&b.label)));
    hits.truncate(limit);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_ranking() {
        let idx = SchemaIndex {
            conn_id: "c".into(),
            schema: "s".into(),
            tables: ["sales_order_grid", "sales_order", "sales_order_item", "customer_entity"]
                .iter()
                .map(|n| SchemaIndexTable {
                    name: n.to_string(),
                    kind: TableKind::Table,
                    columns: vec!["entity_id".into(), "sales_order_id".into(), "grand_total".into()],
                    types: vec![],
                })
                .collect(),
            built_at: String::new(),
        };
        let conns = vec![ConnectionConfig { id: "c".into(), name: "Shop prod".into(), ..Default::default() }];
        let hits = search("sales_order", &conns, std::slice::from_ref(&idx), &[], 10);
        assert_eq!(hits[0].table, "sales_order", "{hits:?}");
        assert_eq!(hits[0].kind, SearchHitKind::Table);
        let hits = search("sales_order grand", &conns, std::slice::from_ref(&idx), &[], 10);
        assert_eq!(hits[0].kind, SearchHitKind::Column);
        assert_eq!(hits[0].table, "sales_order");
        assert_eq!(hits[0].column, "grand_total");
        let hits = search("shop", &conns, std::slice::from_ref(&idx), &[], 10);
        assert_eq!(hits[0].kind, SearchHitKind::Connection);
        // positions point into the label
        let hits = search("cust", &conns, std::slice::from_ref(&idx), &[], 10);
        let h = &hits[0];
        assert_eq!(&h.label[h.positions[0]..h.positions[0] + 1], "c");
    }
}
