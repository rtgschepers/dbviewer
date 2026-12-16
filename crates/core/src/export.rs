//! Streams a table (page source) or a single read query to CSV, TSV, JSON, SQL or Markdown.
//! Rows go straight from the database to `<path>.part`, renamed on success.
use crate::conn::{Pool, with_read};
use crate::copy::md_escape;
use crate::driver::{Cell, RawCol, Sink, encode, quote_ident};
use crate::error::{ErrorCode, Result};
use crate::model::*;
use crate::query::{build_select, check_fragments, decode_value, literal};
use crate::sqltok;
use crate::util::{elapsed_ms, err, invalid};
use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

struct Writer {
    out: std::io::BufWriter<std::fs::File>,
    format: ExportFormat,
    driver: Driver,
    table: String,
    header: bool,
    /// Column subset / order (indexes into the result columns).
    wanted: Vec<String>,
    sel: Vec<usize>,
    cols: Vec<RawCol>,
    /// Kinds of table metadata columns (page sources), else from the result.
    meta_kinds: Option<Vec<(ValueKind, bool)>>,
    rows: i64,
    err: Option<std::io::Error>,
    begun: bool,
}

/// Like copy's quoting, plus a leading space (spreadsheets would trim it otherwise).
fn csv_field(s: &str, d: char) -> String {
    if s.contains(d) || s.contains('"') || s.contains('\n') || s.contains('\r') || s.starts_with(' ') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}


impl Writer {
    fn begin(&mut self) -> std::io::Result<()> {
        let names: Vec<&str> = self.sel.iter().map(|&i| self.cols[i].name.as_str()).collect();
        match self.format {
            ExportFormat::Csv | ExportFormat::Tsv => {
                if self.header {
                    let d = if self.format == ExportFormat::Tsv { '\t' } else { ',' };
                    let line: Vec<String> = names.iter().map(|n| csv_field(n, d)).collect();
                    writeln!(self.out, "{}", line.join(&d.to_string()))?;
                }
            }
            ExportFormat::Json => write!(self.out, "[")?,
            ExportFormat::Markdown => {
                let seps: Vec<&str> = self.sel.iter().map(|&i| if self.cols[i].kind.is_numeric() { "---:" } else { "---" }).collect();
                let h: Vec<String> = names.iter().map(|n| md_escape(n)).collect();
                writeln!(self.out, "| {} |\n| {} |", h.join(" | "), seps.join(" | "))?;
            }
            ExportFormat::Sql => {}
        }
        Ok(())
    }

    fn write_row(&mut self, vals: Vec<Value>) -> std::io::Result<()> {
        match self.format {
            ExportFormat::Csv | ExportFormat::Tsv => {
                let d = if self.format == ExportFormat::Tsv { '\t' } else { ',' };
                let line: Vec<String> = self.sel.iter().map(|&i| csv_field(&vals[i].as_display().unwrap_or_default(), d)).collect();
                writeln!(self.out, "{}", line.join(&d.to_string()))?;
            }
            ExportFormat::Json => {
                if self.rows > 0 {
                    write!(self.out, ",")?;
                }
                write!(self.out, "\n  {{")?;
                for (n, &i) in self.sel.iter().enumerate() {
                    if n > 0 {
                        write!(self.out, ", ")?;
                    }
                    let key = serde_json::to_string(&self.cols[i].name).unwrap_or_default();
                    let kind = self.cols[i].kind;
                    let v = match &vals[i] {
                        Value::Text { v } if kind == ValueKind::Json && serde_json::from_str::<serde_json::Value>(v).is_ok() => v.clone(),
                        Value::Text { v }
                            if matches!(kind, ValueKind::Decimal | ValueKind::Int)
                                && v.parse::<f64>().is_ok()
                                && !v.contains(['x', 'X', 'n', 'N']) =>
                        {
                            v.clone()
                        }
                        other => crate::copy::json_value(other).to_string(),
                    };
                    write!(self.out, "{key}: {v}")?;
                }
                write!(self.out, "}}")?;
            }
            ExportFormat::Sql => {
                let names: Vec<String> = self.sel.iter().map(|&i| quote_ident(self.driver, &self.cols[i].name)).collect();
                let lits: Vec<String> = self
                    .sel
                    .iter()
                    .map(|&i| {
                        let c = Column {
                            name: self.cols[i].name.clone(),
                            kind: self.cols[i].kind,
                            type_name: self.cols[i].type_name.clone(),
                            ..Default::default()
                        };
                        // fail the export rather than silently writing NULL for a value
                        decode_value(&vals[i], &c, self.driver).map(|b| literal(self.driver, &b, &c)).map_err(|e| std::io::Error::other(e.message))
                    })
                    .collect::<std::io::Result<_>>()?;
                writeln!(self.out, "INSERT INTO {} ({}) VALUES ({});", self.table, names.join(", "), lits.join(", "))?;
            }
            ExportFormat::Markdown => {
                let cells: Vec<String> = self.sel.iter().map(|&i| md_escape(&vals[i].as_display().unwrap_or_else(|| "NULL".into()))).collect();
                writeln!(self.out, "| {} |", cells.join(" | "))?;
            }
        }
        Ok(())
    }

    fn end(&mut self) -> std::io::Result<()> {
        if self.format == ExportFormat::Json {
            if self.rows == 0 {
                writeln!(self.out, "]")?;
            } else {
                writeln!(self.out, "\n]")?;
            }
        }
        self.out.flush()
    }
}

impl Sink for Writer {
    fn columns(&mut self, cols: &[RawCol]) {
        self.cols = cols.to_vec();
        if let Some(mk) = &self.meta_kinds {
            for (c, (k, _)) in self.cols.iter_mut().zip(mk) {
                c.kind = *k;
            }
        }
        self.sel = if self.wanted.is_empty() {
            (0..cols.len()).collect()
        } else {
            self.wanted.iter().filter_map(|w| cols.iter().position(|c| &c.name == w)).collect()
        };
        if let Err(e) = self.begin() {
            self.err = Some(e);
        }
        self.begun = true;
    }

    fn row(&mut self, cells: Vec<Cell>) -> Result<bool> {
        if self.err.is_some() {
            return Ok(false);
        }
        let vals: Vec<Value> = cells
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let (k, f4) = match &self.meta_kinds {
                    Some(mk) => mk.get(i).copied().unwrap_or((ValueKind::Other, false)),
                    None => self.cols.get(i).map(|c| (c.kind, c.float4)).unwrap_or((ValueKind::Other, false)),
                };
                encode(c, k, f4, true)
            })
            .collect();
        if let Err(e) = self.row_vals(vals) {
            self.err = Some(e);
            return Ok(false);
        }
        Ok(true)
    }
}

impl Writer {
    fn row_vals(&mut self, vals: Vec<Value>) -> std::io::Result<()> {
        self.write_row(vals)?;
        self.rows += 1;
        Ok(())
    }
}

pub(crate) fn export(pool: &Arc<Pool>, req: &ExportRequest, cols: &[Column], table: Option<&Table>) -> Result<ExportResult> {
    let start = Instant::now();
    if !std::path::Path::new(&req.path).is_absolute() {
        return Err(invalid("export path must be absolute"));
    }
    let d = pool.driver;
    let (q, params, table_name, meta_kinds) = if let Some(page) = &req.page {
        check_fragments(pool, &[&page.where_clause, &page.order_by])?;
        let (q, params, _) = build_select(pool, page, cols, 0, 0, table.map(|t| t.kind))?;
        let tn = if req.sql_table.is_empty() { page.table.clone() } else { req.sql_table.clone() };
        (q, params, tn, Some(cols.iter().map(|c| (c.kind, c.data_type == "float4")).collect::<Vec<_>>()))
    } else if !req.sql.trim().is_empty() {
        // export is a read: the statement must classify as one and runs in a read-only transaction
        let stmts = sqltok::split(d, &req.sql);
        if stmts.len() != 1 {
            return Err(invalid("export needs exactly one SELECT statement"));
        }
        let cl = sqltok::classify(d, &stmts[0].tokens);
        if !cl.read_only.is_empty() || !cl.returns_rows || sqltok::tokenize(d, &req.sql).unterminated || !sqltok::script_reads_only(d, &req.sql) {
            let why = if !cl.read_only.is_empty() {
                cl.read_only
            } else if cl.returns_rows {
                "the statement is not a plain read".to_string()
            } else {
                "the statement does not return rows".to_string()
            };
            return Err(invalid(format!("export runs read statements only: {why}")));
        }
        let tn = if req.sql_table.is_empty() { "query_result".to_string() } else { req.sql_table.clone() };
        (req.sql[stmts[0].start..stmts[0].end].to_string(), vec![], tn, None)
    } else {
        return Err(invalid("export needs a page or sql source"));
    };
    let part = format!("{}.part", req.path);
    let file = std::fs::File::create(&part).map_err(|e| invalid(format!("cannot write {}: {e}", req.path)))?;
    let mut w = Writer {
        out: std::io::BufWriter::with_capacity(256 * 1024, file),
        format: req.format,
        driver: d,
        table: quote_ident(d, &table_name),
        header: req.include_header,
        wanted: req.columns.clone(),
        sel: vec![],
        cols: vec![],
        meta_kinds,
        rows: 0,
        err: None,
        begun: false,
    };
    let mut c = pool.get()?;
    let sql_schema = if req.page.is_none() { req.schema.clone() } else { String::new() };
    if !sql_schema.is_empty() && d == Driver::Mysql {
        c.discard(); // USE changes the session: never back to the pool
        c.batch(&crate::driver::use_schema(d, &sql_schema))?;
    }
    let r = with_read(&mut c, true, |c| {
        if !sql_schema.is_empty() && d == Driver::Postgres {
            c.batch(&format!("SET LOCAL search_path TO {}", quote_ident(d, &sql_schema)))?;
        }
        c.query(&q, &params, &mut w)
    });
    let finish = (|| -> Result<()> {
        r?;
        if let Some(e) = w.err.take() {
            return Err(err(ErrorCode::Internal, e.to_string()));
        }
        if !w.begun {
            w.begin().map_err(|e| err(ErrorCode::Internal, e.to_string()))?;
        }
        w.end().map_err(|e| err(ErrorCode::Internal, e.to_string()))?;
        Ok(())
    })();
    if let Err(e) = finish {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    drop(w.out);
    std::fs::rename(&part, &req.path)?;
    let bytes = std::fs::metadata(&req.path).map(|m| m.len() as i64).unwrap_or(0);
    Ok(ExportResult { path: req.path.clone(), rows: w.rows, bytes, duration_ms: elapsed_ms(start) })
}
