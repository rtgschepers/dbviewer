//! Clipboard formats for grid selections ("Copy as …") and parsing pasted TSV/CSV.
//! SHARED CONTRACT (signatures). For "Copy as SQL INSERT/UPDATE" use `Core::copy_as_sql`.
use crate::model::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyFormat {
    Tsv,
    Csv,
    Json,
    Markdown,
}

fn quote_delimited(s: &str, delim: char) -> String {
    if s.contains(delim) || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

pub(crate) fn json_value(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool { v } => (*v).into(),
        Value::Int { v } => (*v).into(),
        Value::Float { v } => serde_json::Number::from_f64(*v).map(serde_json::Value::Number).unwrap_or_else(|| v.to_string().into()),
        Value::Text { v } => v.clone().into(),
        Value::LongText { text, .. } => text.clone().into(),
        Value::Binary { bytes, .. } => format!("0x{}", hex::encode(bytes)).into(),
        Value::Default => "DEFAULT".into(),
    }
}

pub(crate) fn md_escape(s: &str) -> String {
    s.replace('|', "\\|").replace("\r\n", "<br>").replace(['\n', '\r'], "<br>")
}

/// Renders `rows` (cells in the order of `columns`). `null_text` is used for NULL in TSV/CSV/MD.
pub fn render(format: CopyFormat, columns: &[String], rows: &[Vec<Value>], include_header: bool, null_text: &str) -> String {
    let cell = |v: &Value| v.as_display().unwrap_or_else(|| null_text.to_string());
    let mut out = String::new();
    match format {
        CopyFormat::Tsv | CopyFormat::Csv => {
            let d = if format == CopyFormat::Tsv { '\t' } else { ',' };
            let line = |cells: Vec<String>| cells.iter().map(|c| quote_delimited(c, d)).collect::<Vec<_>>().join(&d.to_string());
            let mut lines = vec![];
            if include_header {
                lines.push(line(columns.to_vec()));
            }
            for r in rows {
                lines.push(line(r.iter().map(cell).collect()));
            }
            out = lines.join("\n");
        }
        CopyFormat::Json => {
            // object keys must be unique: a repeated column name (a join's two `id`s) becomes
            // `id_2`, `id_3`, … instead of overwriting the first one
            let mut keys: Vec<String> = Vec::with_capacity(columns.len());
            for c in columns {
                let mut k = c.clone();
                let mut n = 1;
                while keys.contains(&k) {
                    n += 1;
                    k = format!("{c}_{n}");
                }
                keys.push(k);
            }
            let arr: Vec<serde_json::Value> = rows
                .iter()
                .map(|r| {
                    let mut m = serde_json::Map::new();
                    for (i, c) in keys.iter().enumerate() {
                        m.insert(c.clone(), r.get(i).map(json_value).unwrap_or(serde_json::Value::Null));
                    }
                    serde_json::Value::Object(m)
                })
                .collect();
            out = serde_json::to_string_pretty(&arr).unwrap_or_default();
        }
        CopyFormat::Markdown => {
            let numeric = |i: usize| {
                !rows.is_empty() && rows.iter().all(|r| matches!(r.get(i), Some(Value::Int { .. } | Value::Float { .. } | Value::Null)))
                    && rows.iter().any(|r| !matches!(r.get(i), Some(Value::Null)))
            };
            out.push_str("| ");
            out.push_str(&columns.iter().map(|c| md_escape(c)).collect::<Vec<_>>().join(" | "));
            out.push_str(" |\n| ");
            out.push_str(&(0..columns.len()).map(|i| if numeric(i) { "---:" } else { "---" }).collect::<Vec<_>>().join(" | "));
            out.push_str(" |");
            for r in rows {
                out.push_str("\n| ");
                out.push_str(&r.iter().map(|v| md_escape(&cell(v))).collect::<Vec<_>>().join(" | "));
                out.push_str(" |");
            }
        }
    }
    out
}

/// Parses delimited text with `"` quoting (doubled quotes escape).
fn parse_with(text: &str, delim: char) -> Vec<Vec<String>> {
    let mut rows = vec![];
    let mut row = vec![];
    let mut field = String::new();
    let mut in_quotes = false;
    let mut at_field_start = true;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if at_field_start => {
                in_quotes = true;
                at_field_start = false;
            }
            c if c == delim => {
                row.push(std::mem::take(&mut field));
                at_field_start = true;
            }
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                at_field_start = true;
            }
            c => {
                field.push(c);
                at_field_start = false;
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

/// Parses pasted text (TSV, or CSV when it looks like CSV) into rows of cells.
pub fn parse_delimited(text: &str) -> Vec<Vec<String>> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let text = text.strip_suffix('\r').unwrap_or(text);
    if text.is_empty() {
        return vec![];
    }
    let delim = if text.contains('\t') {
        '\t'
    } else if text.contains(',') && text.lines().all(|l| l.contains(',')) {
        ','
    } else {
        '\t'
    };
    parse_with(text, delim)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_keeps_duplicate_columns() {
        let cols = vec!["id".to_string(), "id".to_string()];
        let out = render(CopyFormat::Json, &cols, &[vec![Value::Int { v: 1 }, Value::Int { v: 2 }]], true, "NULL");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v[0]["id"], 1);
        assert_eq!(v[0]["id_2"], 2);
    }

    #[test]
    fn roundtrip() {
        let cols = vec!["a".to_string(), "b".to_string()];
        let rows = vec![vec![Value::Int { v: 1 }, Value::text("x\ty")], vec![Value::Null, Value::text("q\"")]];
        let tsv = render(CopyFormat::Tsv, &cols, &rows, true, "NULL");
        assert_eq!(tsv, "a\tb\n1\t\"x\ty\"\nNULL\t\"q\"\"\"");
        let back = parse_delimited(&tsv);
        assert_eq!(back[1], vec!["1", "x\ty"]);
        assert_eq!(back[2], vec!["NULL", "q\""]);
        let csv = parse_delimited("a,b\n1,\"x,y\"\n");
        assert_eq!(csv, vec![vec!["a", "b"], vec!["1", "x,y"]]);
        let md = render(CopyFormat::Markdown, &cols, &rows, true, "NULL");
        assert!(md.starts_with("| a | b |\n| ---: | --- |"));
        let js = render(CopyFormat::Json, &cols, &rows, true, "");
        assert!(js.contains("\"a\": 1"));
    }
}
