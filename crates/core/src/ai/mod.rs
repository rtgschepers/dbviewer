//! AI tasks for console threads and table filters: schema context (keyword table picking, FK
//! expansion, EAV metadata lookup, NEED_TABLES fallback), bounded read-only exploration, and
//! the Claude CLI.
pub(crate) mod prompt;
pub(crate) mod providers;

use crate::Core;
use crate::conn::{Pool, with_read};
use crate::driver::{Collect, Param, encode, placeholder, qualified, quote_ident};
use crate::error::{ErrorCode, Result};
use crate::model::*;
use crate::util::{elapsed_ms, err, invalid};
use prompt::{Message, PickOptions, TableInfo};
use providers::Delta;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const MAX_EXPLORE_ROUNDS: usize = 3;
const EXPLORE_ROWS: usize = 20;

/// Custom CLI path and config folder ("" = auto).
type ClaudePaths = (String, String);

#[derive(Default)]
pub(crate) struct AiState {
    running: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Last detection, keyed by the Claude paths from Settings it ran with.
    providers: Mutex<Option<(ClaudePaths, Vec<AiProviderInfo>)>>,
}

struct RunGuard<'a> {
    state: &'a AiState,
    id: String,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.state.running.lock().unwrap().remove(&self.id);
    }
}

/// Streams answer text, holding back EXPLORE / NEED_TABLES directives (not shown as answer).
struct Streamer {
    buf: String,
    mode: u8, // 0 undecided, 1 stream, 2 suppress
}

impl Streamer {
    fn new() -> Self {
        Streamer { buf: String::new(), mode: 0 }
    }
    fn push(&mut self, delta: &str, on_event: &mut dyn FnMut(AiEvent)) {
        self.buf.push_str(delta);
        match self.mode {
            1 => on_event(AiEvent::Text { delta: delta.to_string() }),
            2 => {}
            _ => {
                let t = self.buf.trim_start().to_uppercase();
                // "EXPLORE:" with its colon (as parse_explore wants): "Explored …" is an answer
                if t.starts_with("EXPLORE:") || t.starts_with("NEED_TABLES") {
                    self.mode = 2;
                } else if t.is_empty() || "EXPLORE:".starts_with(&t) || "NEED_TABLES:".starts_with(&t) {
                } else {
                    self.mode = 1;
                    on_event(AiEvent::Text { delta: self.buf.clone() });
                }
            }
        }
    }
}

fn effective_model(req: &AiRequest, s: &Settings) -> String {
    let m = req.model.trim();
    if !m.is_empty() {
        return m.to_string();
    }
    s.ai_model.trim().to_string()
}

fn pick_opts(force: Vec<String>) -> PickOptions {
    let mut o = PickOptions::large();
    o.force_tables = force;
    o
}

fn rows_tsv(cols: &[String], rows: &[Vec<Value>], max_bytes: usize) -> String {
    let mut s = cols.join("\t");
    for r in rows {
        let line: Vec<String> = r
            .iter()
            .map(|v| v.as_display().map(|x| prompt::truncate_text(&x.replace(['\t', '\n'], " "), 200)).unwrap_or_else(|| "NULL".into()))
            .collect();
        s.push('\n');
        s.push_str(&line.join("\t"));
        if s.len() > max_bytes {
            s = format!("{}\n…", crate::util::cut_str(&s, max_bytes));
            break;
        }
    }
    s
}

fn has_column(t: &TableInfo, name: &str) -> bool {
    t.columns.iter().any(|c| c.name.eq_ignore_ascii_case(name))
}

const GENERIC_META_WORDS: &[&str] = &[
    "product", "products", "customer", "customers", "category", "categories", "order", "orders", "invoice", "invoices",
    "shipment", "shipments", "attribute", "attributes", "entity", "entities", "magento", "wordpress", "filled", "empty",
    "blank", "missing", "present", "exists", "existing", "active", "enabled", "disabled", "store", "stores", "website",
    "websites", "create", "write", "return", "select", "having", "where", "join", "group", "limit", "count", "total",
    "null", "string", "varchar", "text", "decimal", "datetime", "boolean", "option", "options",
];

fn specific_keywords(prompt_text: &str, extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for w in prompt::prompt_keywords(prompt_text).into_iter().chain(extra.iter().cloned()) {
        let w = w.trim().to_lowercase();
        // stems of generic words too ("enabled" -> "enabl" would match every *_enabled flag)
        let generic = GENERIC_META_WORDS.iter().any(|g| *g == w || prompt::stem(g) == w || g.starts_with(w.as_str()) && w.len() + 2 >= g.len());
        if w.len() < 3 || generic || out.contains(&w) {
            continue;
        }
        out.push(w);
    }
    out.truncate(8);
    out
}

/// Attribute codes that everyday words mean (Magento), e.g. "enabled products" -> status.
fn eav_synonyms(prompt_text: &str, entity: Option<&str>) -> Vec<&'static str> {
    let words: Vec<String> = prompt::prompt_keywords(prompt_text);
    let has = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    let mut out = vec![];
    match entity {
        Some("catalog_product") | None => {
            if has(&["enabled", "disabled", "enable", "disable", "active", "inactive", "status", "online", "offline"]) {
                out.push("status");
            }
            if has(&["visible", "invisible", "visibility", "hidden", "searchable"]) {
                out.push("visibility");
            }
            if has(&["price", "prices", "priced", "cost", "costs", "expensive", "cheap", "cheapest"]) {
                out.push("price");
            }
            if has(&["name", "names", "title", "titles", "named", "called"]) {
                out.push("name");
            }
            if has(&["url", "urls", "slug"]) {
                out.push("url_key");
            }
        }
        Some("catalog_category") => {
            if has(&["enabled", "disabled", "active", "inactive"]) {
                out.push("is_active");
            }
            if has(&["name", "names", "title", "called"]) {
                out.push("name");
            }
        }
        Some("customer") => {
            if has(&["name", "names", "called"]) {
                out.extend(["firstname", "lastname"]);
            }
        }
        _ => {}
    }
    out
}

fn escape_like_bang(s: &str) -> String {
    s.replace('!', "!!").replace('%', "!%").replace('_', "!_")
}

#[derive(Default)]
struct DynMeta {
    text: String,
    force: Vec<String>,
    /// Prompt words the metadata answers (EAV attribute codes): not used for table picking.
    covered: Vec<String>,
}

/// Runs a small read-only metadata query with a short statement timeout.
fn quick_read(pool: &Arc<Pool>, sql: &str, params: &[Param], timeout_ms: u32) -> Result<Vec<Vec<crate::driver::Cell>>> {
    let mut c = pool.get()?;
    // SQLite has no statement timeout: interrupt the connection when the query runs too long
    // (an interrupt after it finished is harmless: SQLite clears it at the next statement)
    let done = Arc::new(AtomicBool::new(false));
    if let Some(crate::driver::CancelHandle::Lite(h)) = c.cancel_handle() {
        let done = done.clone();
        std::thread::spawn(move || {
            let until = Instant::now() + std::time::Duration::from_millis(timeout_ms as u64);
            while !done.load(Ordering::SeqCst) {
                if Instant::now() > until {
                    h.interrupt();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        });
    }
    let r = with_read(&mut c, true, |c| {
        if c.driver() == Driver::Postgres {
            let _ = c.batch(&format!("SET LOCAL statement_timeout = {timeout_ms}"));
        }
        c.rows(sql, params)
    });
    done.store(true, Ordering::SeqCst);
    r
}

fn mysql_hint(d: Driver, ms: u32) -> String {
    if d == Driver::Mysql { format!("/*+ MAX_EXECUTION_TIME({ms}) */ ") } else { String::new() }
}

/// Magento-style EAV attribute lookup and small *_meta key tables (see the Go `ai_meta.go`).
fn lookup_dynamic_meta(pool: &Arc<Pool>, schema: &str, prompt_text: &str, extra: &[String], infos: &[TableInfo]) -> DynMeta {
    let by_name: HashMap<String, &TableInfo> = infos.iter().map(|t| (t.name.to_lowercase(), t)).collect();
    let mut eav: Option<&TableInfo> = None;
    for t in infos {
        let lt = t.name.to_lowercase();
        if (lt == "eav_attribute" || lt.ends_with("_eav_attribute"))
            && has_column(t, "attribute_id")
            && has_column(t, "attribute_code")
            && has_column(t, "backend_type")
            && (eav.is_none() || lt == "eav_attribute")
        {
            eav = Some(t);
        }
    }
    let keywords = specific_keywords(prompt_text, extra);
    let mut out = DynMeta::default();
    if let Some(attr) = eav {
        let entity = eav_entity_of(prompt_text);
        let mut kw = keywords.clone();
        // "basic / main / common attributes": the attributes people mean by that
        if wants_default_attributes(prompt_text) {
            for code in default_eav_codes(entity) {
                if !kw.iter().any(|k| k == code) {
                    kw.push(code.to_string());
                }
            }
        }
        for code in eav_synonyms(prompt_text, entity) {
            if !kw.iter().any(|k| k == code) {
                kw.insert(0, code.to_string());
            }
        }
        kw.truncate(20);
        out = lookup_eav(pool, schema, prompt_text, &kw, entity, attr, &by_name);
    }
    if out.text.is_empty() && !keywords.is_empty() {
        out = lookup_meta_keys(pool, schema, &keywords, infos);
    }
    out
}

/// The EAV entity type a prompt is about (Magento entity_type_code), if any.
fn eav_entity_of(prompt_text: &str) -> Option<&'static str> {
    let l = prompt_text.to_lowercase();
    if l.contains("product") || l.contains("sku") || l.contains("artikel") {
        Some("catalog_product")
    } else if l.contains("categor") {
        Some("catalog_category")
    } else if l.contains("customer") || l.contains("klant") {
        Some("customer")
    } else if l.contains("address") {
        Some("customer_address")
    } else {
        None
    }
}

fn wants_default_attributes(prompt_text: &str) -> bool {
    let l = prompt_text.to_lowercase();
    ["basic", "main", "common", "default", "standard", "important", "key attributes", "with attributes", "with its attributes", "details", "info", "overview"]
        .iter()
        .any(|w| l.contains(w))
        || (l.contains("attribute") && eav_entity_of(&l).is_some())
}

fn default_eav_codes(entity: Option<&str>) -> &'static [&'static str] {
    match entity {
        Some("catalog_category") => &["name", "is_active", "url_key", "url_path", "description", "include_in_menu"],
        Some("customer") => &["firstname", "lastname", "email", "dob", "gender", "group_id"],
        Some("customer_address") => &["street", "city", "postcode", "country_id", "telephone", "firstname", "lastname"],
        _ => &["name", "price", "status", "visibility", "url_key", "special_price", "description", "short_description", "weight", "tax_class_id"],
    }
}

/// One EAV attribute found for the prompt.
struct EavAttr {
    id: i64,
    code: String,
    backend: String,
    input: String,
    label: String,
    entity_code: String,
    entity_type_id: i64,
    /// The entity table (`catalog_product_entity`), "" when unknown.
    entity_table: String,
    /// The value table (`catalog_product_entity_varchar`), "" for static attributes.
    value_table: String,
    exact: bool,
}

/// Fixed value meanings of well-known Magento attributes (source models, no option rows).
fn eav_value_meaning(entity: &str, code: &str) -> Option<&'static str> {
    match (entity, code) {
        ("catalog_product", "status") => Some("1 = Enabled, 2 = Disabled"),
        ("catalog_product", "visibility") => Some("1 = Not Visible Individually, 2 = Catalog, 3 = Search, 4 = Catalog, Search"),
        ("catalog_category", "is_active") | ("catalog_category", "include_in_menu") => Some("1 = Yes, 0 = No"),
        ("customer", "gender") => Some("1 = Male, 2 = Female, 3 = Not Specified"),
        _ => None,
    }
}

fn lookup_eav(
    pool: &Arc<Pool>,
    schema: &str,
    prompt_text: &str,
    keywords: &[String],
    entity: Option<&str>,
    attr: &TableInfo,
    by_name: &HashMap<String, &TableInfo>,
) -> DynMeta {
    let mut res = DynMeta::default();
    if keywords.is_empty() {
        return res;
    }
    let d = pool.driver;
    let low_attr = attr.name.to_lowercase();
    let prefix = low_attr.trim_end_matches("eav_attribute").to_string();
    let typ = by_name.get(&format!("{prefix}eav_entity_type")).copied();
    let has_type = typ.is_some_and(|t| has_column(t, "entity_type_id") && has_column(t, "entity_type_code") && has_column(t, "entity_table"));
    let has_input = has_column(attr, "frontend_input");
    let has_label = has_column(attr, "frontend_label");
    let has_etid = has_column(attr, "entity_type_id");
    let sch = pool.schema(schema);
    let mut sel = vec!["a.attribute_id".to_string(), "a.attribute_code".into(), "a.backend_type".into()];
    sel.push(if has_input { "COALESCE(a.frontend_input, '')".into() } else { "''".into() });
    sel.push(if has_label { "COALESCE(a.frontend_label, '')".into() } else { "''".into() });
    let mut from = format!("{} a", qualified(d, &sch, &attr.name));
    if has_type {
        sel.push("COALESCE(t.entity_type_code, '')".into());
        sel.push("COALESCE(t.entity_table, '')".into());
        from.push_str(&format!(" LEFT JOIN {} t ON t.entity_type_id = a.entity_type_id", qualified(d, &sch, &typ.unwrap().name)));
    } else {
        sel.push("''".into());
        sel.push("''".into());
    }
    sel.push(if has_etid { "a.entity_type_id".into() } else { "0".into() });
    // parameters in the order they appear in the SQL ('?' placeholders are positional)
    let mut params: Vec<Param> = vec![];
    let mut conds = vec![];
    for kw in keywords {
        let like = format!("%{}%", escape_like_bang(kw));
        params.push(like.clone().into());
        conds.push(format!("LOWER(a.attribute_code) LIKE {} ESCAPE '!'", placeholder(d, params.len())));
        if has_label {
            params.push(like.into());
            conds.push(format!("LOWER(a.frontend_label) LIKE {} ESCAPE '!'", placeholder(d, params.len())));
        }
    }
    let mut entity_cond = String::new();
    if let (Some(code), true) = (entity, has_type) {
        params.push(code.into());
        entity_cond = format!(" AND t.entity_type_code = {}", placeholder(d, params.len()));
    }
    let mut exact = vec![];
    for kw in keywords {
        params.push(kw.clone().into());
        exact.push(format!("LOWER(a.attribute_code) = {}", placeholder(d, params.len())));
    }
    let q = format!(
        "SELECT {}{} FROM {from} WHERE ({}){entity_cond} ORDER BY CASE WHEN {} THEN 0 ELSE 1 END, a.attribute_id LIMIT 40",
        mysql_hint(d, 1500),
        sel.join(", "),
        conds.join(" OR "),
        exact.join(" OR ")
    );
    let rows = quick_read(pool, &q, &params, 1500).unwrap_or_default();
    if rows.is_empty() {
        let lp = prompt_text.to_lowercase();
        if lp.contains("attribute") || lp.contains("eav") || lp.contains("magento") {
            res.force.push(attr.name.clone());
            if has_type {
                res.force.push(typ.unwrap().name.clone());
            }
        }
        return res;
    }
    let mut found: Vec<EavAttr> = rows
        .into_iter()
        .map(|r| {
            let code = r[1].s();
            let etbl = r[6].s();
            let entity_table = if etbl.is_empty() {
                String::new()
            } else if etbl.to_lowercase().starts_with(&prefix) {
                etbl
            } else {
                format!("{prefix}{etbl}")
            };
            let backend = r[2].s();
            let value_table = match backend.to_lowercase().as_str() {
                _ if entity_table.is_empty() => String::new(),
                "" | "static" => String::new(),
                bt => {
                    let cand = format!("{entity_table}_{bt}");
                    by_name.get(&cand.to_lowercase()).map(|t| t.name.clone()).unwrap_or(cand)
                }
            };
            EavAttr {
                id: r[0].i(),
                exact: keywords.iter().any(|k| k.eq_ignore_ascii_case(&code)),
                code,
                backend,
                input: r[3].s(),
                label: r[4].s(),
                entity_code: r[5].s(),
                entity_table,
                value_table,
                entity_type_id: r[7].i(),
            }
        })
        .collect();
    // tighter: a keyword with an exact attribute_code match drops its fuzzy matches ("price"
    // would otherwise also bring special_from_date via its label, "name" meta_name, …)
    let exact_codes: Vec<String> = found.iter().filter(|a| a.exact).map(|a| a.code.to_lowercase()).collect();
    found.retain(|a| {
        if a.exact {
            return true;
        }
        let (code, label) = (a.code.to_lowercase(), a.label.to_lowercase());
        let matched: Vec<&String> = keywords.iter().filter(|k| code.contains(k.as_str()) || label.contains(k.as_str())).collect();
        !matched.is_empty() && matched.iter().any(|k| !exact_codes.contains(k))
    });
    found.truncate(16);
    res.covered = found.iter().filter(|a| a.exact && !a.value_table.is_empty()).map(|a| a.code.to_lowercase()).collect();

    let add_force = |name: &str, res: &mut DynMeta| {
        if let Some(t) = by_name.get(&name.to_lowercase()) {
            if !res.force.contains(&t.name) {
                res.force.push(t.name.clone());
            }
        }
    };
    let entities: std::collections::HashSet<&str> = found.iter().map(|a| a.entity_code.as_str()).filter(|e| !e.is_empty()).collect();
    for a in &found {
        add_force(&a.entity_table, &mut res);
    }
    add_force(&attr.name, &mut res);
    // the entity_type_id is given inline; the type table only helps when it is unclear
    if has_type && (entities.len() != 1 || !has_etid) {
        add_force(&typ.unwrap().name, &mut res);
    }
    let mut needs_options = false;
    for a in &found {
        if !a.value_table.is_empty() {
            add_force(&a.value_table, &mut res);
        }
        if (a.input == "select" || a.input == "multiselect") && eav_value_meaning(&a.entity_code, &a.code).is_none() {
            needs_options = true;
        }
    }
    if needs_options {
        add_force(&format!("{prefix}eav_attribute_option"), &mut res);
        add_force(&format!("{prefix}eav_attribute_option_value"), &mut res);
    }

    // how the values are keyed: Magento Commerce uses row_id, open source entity_id
    let mut key_col = "entity_id";
    for t in res.force.iter().filter_map(|n| by_name.get(&n.to_lowercase())) {
        let lt = t.name.to_lowercase();
        if ["_varchar", "_int", "_decimal", "_text", "_datetime"].iter().any(|s| lt.ends_with(s)) && has_column(t, "row_id") {
            key_col = "row_id";
        }
    }
    let mut b = format!("EAV attributes (stored as rows, not columns) found in {}:\n", attr.name);
    for a in &found {
        b.push_str(&format!("- {} (attribute_id={}", a.code, a.id));
        if !a.entity_code.is_empty() {
            b.push_str(&format!(", entity={}", a.entity_code));
        }
        if a.entity_type_id > 0 {
            b.push_str(&format!(", entity_type_id={}", a.entity_type_id));
        }
        if !a.backend.is_empty() {
            b.push_str(&format!(", backend_type={}", a.backend));
        }
        if !a.value_table.is_empty() {
            b.push_str(&format!(", value_table={}", a.value_table));
        } else if !a.entity_table.is_empty() {
            b.push_str(&format!(", value_table={} (static column)", a.entity_table));
        }
        if !a.input.is_empty() {
            b.push_str(&format!(", input={}", a.input));
        }
        if !a.label.is_empty() && !a.label.eq_ignore_ascii_case(&a.code) {
            b.push_str(&format!(", label={:?}", a.label));
        }
        if let Some(m) = eav_value_meaning(&a.entity_code, &a.code) {
            b.push_str(&format!(", values: {m}"));
        }
        b.push_str(")\n");
    }
    // a worked example for the main entity: the model copies the join pattern
    let main_entity = entity.map(str::to_string).or_else(|| (entities.len() == 1).then(|| entities.iter().next().unwrap().to_string()));
    let rank = |code: &str| ["name", "price", "status", "visibility", "special_price", "url_key"].iter().position(|c| *c == code).unwrap_or(99);
    let mut joinable: Vec<&EavAttr> = found
        .iter()
        .filter(|a| !a.value_table.is_empty() && main_entity.as_deref().is_none_or(|e| a.entity_code == e))
        .filter(|a| a.exact)
        .collect();
    joinable.sort_by_key(|a| rank(&a.code));
    joinable.truncate(5);
    let attr_t = quote_ident(d, &attr.name);
    let join_line = |a: &EavAttr| {
        let alias = format!("a_{}", a.code.to_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
        let type_cond = if a.entity_type_id > 0 && has_etid { format!(" AND ea_{0}.entity_type_id = {1}", &alias[2..], a.entity_type_id) } else { String::new() };
        format!(
            "JOIN {attr_t} ea_{0} ON ea_{0}.attribute_code = '{1}'{type_cond}\nLEFT JOIN {2} {alias} ON {alias}.{key_col} = e.{key_col} AND {alias}.attribute_id = ea_{0}.attribute_id AND {alias}.store_id = 0",
            &alias[2..],
            a.code.replace('\'', "''"),
            quote_ident(d, &a.value_table),
        )
    };
    b.push_str(&format!(
        "EAV attributes are NOT columns of the entity table. Read each one from its value_table, joined through {} by attribute_code (attribute ids differ between installs): JOIN {} ea_<code> ON ea_<code>.attribute_code = '<code>' AND ea_<code>.entity_type_id = <entity_type_id>, then LEFT JOIN <value_table> a_<code> ON a_<code>.{key_col} = e.{key_col} AND a_<code>.attribute_id = ea_<code>.attribute_id AND a_<code>.store_id = 0, and select a_<code>.value AS <code>. store_id 0 holds the default (admin) value. Attributes marked static are plain columns of the entity table.",
        attr.name, attr.name
    ));
    if needs_options {
        b.push_str(&format!(
            " For other select / multiselect attributes the value is an option id: its label is {prefix}eav_attribute_option_value.value WHERE option_id = <value> AND store_id = 0."
        ));
    }
    b.push('\n');
    if let (Some(first), true) = (joinable.first(), joinable.len() >= 2) {
        let ent = quote_ident(d, &first.entity_table);
        let mut cols = vec![format!("e.{key_col}")];
        if let Some(t) = by_name.get(&first.entity_table.to_lowercase()) {
            if has_column(t, "sku") {
                cols.push("e.sku".into());
            }
        }
        let mut joins = vec![];
        for a in &joinable {
            let alias = format!("a_{}", a.code.to_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
            cols.push(format!("{alias}.value AS {}", quote_ident(d, &a.code)));
            joins.push(join_line(a));
        }
        b.push_str(&format!("Example of this pattern:\nSELECT {}\nFROM {ent} e\n{}\nLIMIT 10\n", cols.join(", "), joins.join("\n")));
    }
    res.text = b;
    res
}

fn lookup_meta_keys(pool: &Arc<Pool>, schema: &str, keywords: &[String], infos: &[TableInfo]) -> DynMeta {
    let mut res = DynMeta::default();
    let d = pool.driver;
    let sch = pool.schema(schema);
    let candidates: Vec<&TableInfo> = infos.iter().filter(|t| has_column(t, "meta_key") && t.rows <= 50_000).take(2).collect();
    let mut b = String::new();
    for t in candidates {
        let mut params = vec![];
        let mut conds = vec![];
        for kw in keywords {
            params.push(Param::Text(format!("%{}%", escape_like_bang(kw))));
            conds.push(format!("LOWER(meta_key) LIKE {} ESCAPE '!'", placeholder(d, params.len())));
        }
        let q = format!("SELECT {}DISTINCT meta_key FROM {} WHERE {} LIMIT 12", mysql_hint(d, 600), qualified(d, &sch, &t.name), conds.join(" OR "));
        let keys: Vec<String> = quick_read(pool, &q, &params, 600).unwrap_or_default().into_iter().map(|r| r[0].s()).filter(|k| !k.is_empty()).collect();
        if keys.is_empty() {
            continue;
        }
        res.force.push(t.name.clone());
        b.push_str(&format!("Matching {}.meta_key values: {}\n", t.name, keys.join(", ")));
    }
    res.text = b;
    res
}

impl Core {
    fn table_infos(&self, pool: &Arc<Pool>, schema: &str) -> Result<Vec<TableInfo>> {
        let e = self.meta.load(pool, schema, false)?;
        Ok(e.tables
            .iter()
            .map(|t| TableInfo {
                name: t.name.clone(),
                kind: t.kind,
                comment: t.comment.clone(),
                rows: t.est_rows,
                columns: e.columns.get(&t.name).cloned().unwrap_or_default(),
            })
            .collect())
    }

    pub(crate) fn ai_providers_impl(&self, settings: &Settings, refresh: bool) -> Vec<AiProviderInfo> {
        let key = (settings.claude_path.trim().to_string(), settings.claude_config_dir.trim().to_string());
        if !refresh
            && let Some((k, p)) = self.ai.providers.lock().unwrap().clone()
            && k == key
        {
            return p;
        }
        let (bin, custom_path, available) = providers::claude_location(&key.0, refresh);
        let (dir, source) = providers::claude_config_dir(&key.1, refresh);
        let out = vec![AiProviderInfo {
            provider: AiProvider::Claude,
            available,
            location: bin.map(|b| b.to_string_lossy().into_owned()).unwrap_or_default(),
            models: vec!["".into(), "haiku".into(), "sonnet".into(), "opus".into()],
            custom_path,
            config_dir_exists: dir.is_dir(),
            config_dir: dir.to_string_lossy().into_owned(),
            config_source: source.as_str().into(),
        }];
        *self.ai.providers.lock().unwrap() = Some((key, out.clone()));
        out
    }

    pub(crate) fn cancel_ai_impl(&self, id: &str) -> bool {
        let f = self.ai.running.lock().unwrap().get(id).cloned();
        match f {
            Some(f) => {
                f.store(true, Ordering::SeqCst);
                self.runner.cancel(&format!("{id}:explore"));
                true
            }
            None => false,
        }
    }

    fn ai_chat(&self, req: &AiRequest, model: &str, msgs: &[Message], cancel: &Arc<AtomicBool>, on_event: &mut dyn FnMut(AiEvent), stream: Option<&mut Streamer>) -> Result<String> {
        self.ai_chat_with(model, &req.effort, msgs, cancel, providers::CLI_TIMEOUT, on_event, stream)
    }

    #[allow(clippy::too_many_arguments)]
    fn ai_chat_with(
        &self,
        model: &str,
        effort: &str,
        msgs: &[Message],
        cancel: &Arc<AtomicBool>,
        timeout: std::time::Duration,
        on_event: &mut dyn FnMut(AiEvent),
        stream: Option<&mut Streamer>,
    ) -> Result<String> {
        if cancel.load(Ordering::SeqCst) {
            return Err(err(ErrorCode::Canceled, "canceled"));
        }
        let s = self.settings();
        let cli = providers::claude_cli(&s.claude_path, &s.claude_config_dir)?;
        let mut stream = stream;
        let r = providers::chat(&cli, model, effort, msgs, cancel, timeout, &mut |d| match d {
            Delta::Text(t) => {
                if let Some(st) = stream.as_deref_mut() {
                    st.push(t, on_event)
                }
            }
            Delta::Thinking(t) => on_event(AiEvent::Thinking { delta: t.to_string() }),
        });
        if cancel.load(Ordering::SeqCst) {
            return Err(err(ErrorCode::Canceled, "canceled"));
        }
        r
    }

    pub(crate) fn ai_run_impl(&self, req: &AiRequest, on_event: &mut dyn FnMut(AiEvent)) -> Result<AiAnswer> {
        if req.provider != AiProvider::Claude || !(req.model.trim().is_empty() || is_claude_model(&req.model)) {
            // only Claude remains: old settings / requests for other providers (and their model
            // names) run on Claude with its default model
            let mut r = req.clone();
            r.provider = AiProvider::Claude;
            if !is_claude_model(&r.model) {
                r.model.clear();
            }
            return self.ai_run_impl(&r, on_event);
        }
        let start = Instant::now();
        let cancel = Arc::new(AtomicBool::new(false));
        let id = if req.request_id.is_empty() { crate::util::new_id() } else { req.request_id.clone() };
        self.ai.running.lock().unwrap().insert(id.clone(), cancel.clone());
        let _guard = RunGuard { state: &self.ai, id: id.clone() };
        let settings = self.settings();
        let model = effective_model(req, &settings);
        let mut ans = AiAnswer { provider: req.provider, model: model.clone(), ..Default::default() };
        let label = req.provider.label();
        match req.task {
            AiTask::Name => {
                let text = if req.prompt.trim().is_empty() { &req.sql } else { &req.prompt };
                if text.trim().is_empty() {
                    return Err(invalid("nothing to name"));
                }
                // titles: Claude with the fast name model (unless the request names a model), 15 s
                let prov = AiProvider::Claude;
                let mdl = if req.model.trim().is_empty() {
                    if settings.ai_name_model == Settings::NAME_OFF {
                        return Err(invalid("AI tab names are turned off"));
                    }
                    settings.ai_name_model.trim().to_string()
                } else {
                    model.clone()
                };
                ans.provider = prov;
                ans.model = mdl.clone();
                let reply = self.ai_chat_with(&mdl, "", &prompt::name_messages(text), &cancel, std::time::Duration::from_secs(15), on_event, None)?;
                ans.text = prompt::extract_title(&reply);
                if ans.text.is_empty() {
                    return Err(err(ErrorCode::Internal, "the model returned no name"));
                }
            }
            AiTask::Convert => {
                if req.sql.trim().is_empty() {
                    return Err(invalid("no SQL to convert"));
                }
                let to = self.driver_of(&req.conn_id)?;
                on_event(AiEvent::Status { text: format!("Asking {label}") });
                let mut st = Streamer::new();
                let reply = self.ai_chat(req, &model, &prompt::convert_messages(&req.context, to, &req.sql), &cancel, on_event, Some(&mut st))?;
                ans.sql = prompt::extract_sql(&reply);
                if ans.sql.is_empty() {
                    return Err(err(ErrorCode::Internal, format!("the model did not return a query: {}", prompt::truncate_text(reply.trim(), 300))));
                }
            }
            AiTask::Summarize => {
                on_event(AiEvent::Status { text: format!("Asking {label}") });
                let mut st = Streamer::new();
                let reply = self.ai_chat(req, &model, &prompt::summarize_messages(&req.prompt, &req.sql, &req.context), &cancel, on_event, Some(&mut st))?;
                ans.text = prompt::strip_thinking(&reply);
            }
            AiTask::Explain => {
                if req.sql.trim().is_empty() {
                    return Err(invalid("no statement to explain"));
                }
                let pool = self.pool(&req.conn_id)?;
                let infos = self.table_infos(&pool, &req.schema)?;
                let refs = prompt::referenced_tables(&req.sql);
                let used: Vec<&TableInfo> = infos.iter().filter(|t| refs.contains(&t.name.to_lowercase())).collect();
                ans.tables_read = used.iter().map(|t| t.name.clone()).collect();
                if !ans.tables_read.is_empty() {
                    on_event(AiEvent::ReadTables { tables: ans.tables_read.clone() });
                }
                let msgs = if req.context.trim().is_empty() {
                    let (text, _) = prompt::schema_text(&used, &req.sql, &pick_opts(vec![]));
                    prompt::explain_messages(pool.driver, &req.sql, &text)
                } else {
                    let words: std::collections::HashSet<String> =
                        req.sql.to_lowercase().split(|c: char| !(c.is_alphanumeric() || c == '_')).map(String::from).collect();
                    let mut tables = vec![];
                    let mut c = pool.get()?;
                    for t in used.iter().take(8) {
                        let idx = crate::meta::indexes(&mut c, &pool.schema(&req.schema), &t.name).unwrap_or_default();
                        let cols = t.columns.iter().filter(|c| words.contains(&c.name.to_lowercase())).map(|c| c.name.clone()).collect();
                        tables.push((t.name.clone(), t.rows, idx, cols));
                    }
                    prompt::plan_messages(pool.driver, &req.sql, &req.context, &prompt::plan_tables_text(&tables))
                };
                on_event(AiEvent::Status { text: format!("Asking {label}") });
                let mut st = Streamer::new();
                let reply = self.ai_chat(req, &model, &msgs, &cancel, on_event, Some(&mut st))?;
                ans.text = prompt::strip_thinking(&reply);
            }
            AiTask::Fix => {
                if req.sql.trim().is_empty() {
                    return Err(invalid("no statement to fix"));
                }
                let pool = self.pool(&req.conn_id)?;
                let infos = self.table_infos(&pool, &req.schema)?;
                let opts = pick_opts(req.tables.clone());
                let picked = prompt::pick_tables(&req.error, &req.sql, "", &infos, &opts);
                let (text, names) = prompt::schema_text(&picked, &format!("{} {}", req.sql, req.error), &opts);
                on_event(AiEvent::ReadTables { tables: names.clone() });
                ans.tables_read = names;
                on_event(AiEvent::Status { text: format!("Asking {label}") });
                let mut st = Streamer::new();
                let reply = self.ai_chat(req, &model, &prompt::fix_messages(pool.driver, &req.sql, &req.error, &text, &req.history), &cancel, on_event, Some(&mut st))?;
                ans.sql = prompt::extract_sql(&reply);
                ans.text = prompt::prose_of(&reply);
                if ans.sql.is_empty() {
                    return Err(err(ErrorCode::Internal, format!("the model did not return a query: {}", prompt::truncate_text(reply.trim(), 300))));
                }
            }
            AiTask::Filter => self.ai_filter(req, &model, &cancel, on_event, &mut ans)?,
            AiTask::Ask => self.ai_ask(req, &id, &model, &cancel, on_event, &mut ans)?,
        }
        if !ans.sql.is_empty() && req.task != AiTask::Filter {
            // unknown driver (connection gone meanwhile): assume it writes, so it gets confirmed
            ans.writes = match self.driver_of(&req.conn_id) {
                Ok(d) => crate::sqltext::split_statements(d, &ans.sql).iter().any(|s| s.writes),
                Err(_) => true,
            };
        }
        ans.duration_ms = elapsed_ms(start);
        Ok(ans)
    }

    fn ai_filter(&self, req: &AiRequest, model: &str, cancel: &Arc<AtomicBool>, on_event: &mut dyn FnMut(AiEvent), ans: &mut AiAnswer) -> Result<()> {
        if req.prompt.trim().is_empty() {
            return Err(invalid("describe the rows you want"));
        }
        if req.table.is_empty() {
            return Err(invalid("table is required"));
        }
        let pool = self.pool(&req.conn_id)?;
        let cols = self.meta.columns(&pool, &req.schema, &req.table, false)?;
        let info = TableInfo { name: req.table.clone(), kind: TableKind::Table, comment: String::new(), rows: -1, columns: cols.clone() };
        on_event(AiEvent::ReadTables { tables: vec![req.table.clone()] });
        ans.tables_read = vec![req.table.clone()];
        let d = pool.driver;
        let qt = qualified(d, &pool.schema(&req.schema), &req.table);
        let mut values = vec![];
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        for c in prompt::filter_candidates(&cols, &req.prompt, 4) {
            if Instant::now() > deadline {
                break;
            }
            let qc = quote_ident(d, &c.name);
            let q = format!("SELECT {}DISTINCT {qc} FROM {qt} WHERE {qc} IS NOT NULL LIMIT {}", mysql_hint(d, 1500), prompt::MAX_DISTINCT + 1);
            let Ok(rows) = quick_read(&pool, &q, &[], 1500) else { continue };
            let mut vals: Vec<String> = rows.into_iter().map(|r| r[0].s()).collect();
            if vals.len() < 2 || vals.len() > prompt::MAX_DISTINCT || vals.iter().any(|v| v.len() > 60) {
                continue;
            }
            vals.sort();
            values.push((c.name.clone(), vals));
        }
        if !values.is_empty() {
            ans.explored = values.iter().map(|(c, _)| format!("SELECT DISTINCT {c} FROM {}", req.table)).collect();
        }
        on_event(AiEvent::Status { text: format!("Asking {}", req.provider.label()) });
        let msgs = prompt::filter_messages(d, &req.table, &prompt::table_text(&info, &req.prompt), &prompt::values_text(&values), &req.prompt);
        let reply = self.ai_chat(req, model, &msgs, cancel, on_event, None)?;
        let (w, o) = prompt::extract_filter(d, &reply).map_err(|e| err(ErrorCode::Internal, e))?;
        // the table view applies the filter right away: it must be a plain read
        for part in [&w, &o] {
            let why = crate::sqltok::check_fragment(d, part);
            if !why.is_empty() {
                return Err(err(ErrorCode::Internal, format!("the model's filter was refused ({why}): {}", prompt::truncate_text(part, 200))));
            }
        }
        ans.sql = w;
        ans.text = o;
        Ok(())
    }

    /// Runs one read-only exploration query (LIMIT enforced) and renders its rows for the model.
    fn ai_explore(&self, pool: &Arc<Pool>, req: &AiRequest, id: &str, sql: &str, on_event: &mut dyn FnMut(AiEvent)) -> String {
        let d = pool.driver;
        let why = crate::sqltok::read_only_check(d, sql);
        let first = crate::sqltok::split(d, sql).first().map(|r| crate::sqltok::classify(d, &r.tokens).first).unwrap_or_default();
        if !why.is_empty() || !matches!(first.as_str(), "select" | "with" | "values" | "table" | "show" | "describe" | "desc") {
            let e = if why.is_empty() { "only SELECT statements may be used to explore".to_string() } else { why };
            on_event(AiEvent::Explored { sql: sql.into(), rows: -1, error: e.clone() });
            return format!("{sql}\n-> refused: {e}\n");
        }
        let track = self.runner.track(&format!("{id}:explore"), &pool.cfg.id);
        let run = || -> Result<(Vec<String>, Vec<Vec<Value>>)> {
            let mut c = pool.get()?;
            if !req.schema.is_empty() && d == Driver::Mysql {
                c.discard();
                c.batch(&crate::driver::use_schema(d, &req.schema))?;
            }
            track.run.set_handle(&c);
            with_read(&mut c, true, |c| {
                if d == Driver::Postgres {
                    let _ = c.batch("SET LOCAL statement_timeout = 10000");
                    if !req.schema.is_empty() {
                        let _ = c.batch(&format!("SET LOCAL search_path TO {}", quote_ident(d, &req.schema)));
                    }
                }
                let mut sink = Collect::new(EXPLORE_ROWS);
                let wrapped = if matches!(first.as_str(), "select" | "with" | "values") {
                    format!("SELECT * FROM ({sql}\n) dbv_explore LIMIT {EXPLORE_ROWS}")
                } else {
                    sql.to_string()
                };
                if let Err(e) = c.query(&wrapped, &[], &mut sink) {
                    // canceled or timed out (the watchdog took the cancel handle): the unwrapped
                    // retry would run without a LIMIT and could no longer be stopped
                    if track.run.canceled() || wrapped == sql {
                        return Err(e);
                    }
                    sink = Collect::new(EXPLORE_ROWS);
                    c.query(sql, &[], &mut sink)?;
                }
                let names = sink.cols.iter().map(|c| c.name.clone()).collect();
                let rows = sink
                    .rows
                    .into_iter()
                    .map(|r| r.into_iter().zip(&sink.cols).map(|(cell, col)| encode(cell, col.kind, col.float4, false)).collect())
                    .collect();
                Ok((names, rows))
            })
        };
        // watchdog: exploration never runs long
        let done = Arc::new(AtomicBool::new(false));
        {
            let done = done.clone();
            let run = track.run.clone();
            std::thread::spawn(move || {
                let start = Instant::now();
                while !done.load(Ordering::SeqCst) {
                    if start.elapsed() > std::time::Duration::from_secs(10) {
                        run.fire();
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            });
        }
        let r = run();
        done.store(true, Ordering::SeqCst);
        drop(track);
        match r {
            Ok((cols, rows)) => {
                on_event(AiEvent::Explored { sql: sql.into(), rows: rows.len() as i64, error: String::new() });
                format!("{sql}\n-> {} row(s):\n{}\n", rows.len(), rows_tsv(&cols, &rows, 3000))
            }
            Err(e) => {
                on_event(AiEvent::Explored { sql: sql.into(), rows: -1, error: e.message.clone() });
                format!("{sql}\n-> error: {}\n", prompt::truncate_text(&e.message, 400))
            }
        }
    }

    fn ai_ask(&self, req: &AiRequest, id: &str, model: &str, cancel: &Arc<AtomicBool>, on_event: &mut dyn FnMut(AiEvent), ans: &mut AiAnswer) -> Result<()> {
        if req.prompt.trim().is_empty() {
            return Err(invalid("ask a question"));
        }
        let pool = self.pool(&req.conn_id)?;
        on_event(AiEvent::Status { text: "Reading the schema".into() });
        let infos = self.table_infos(&pool, &req.schema)?;
        // follow-ups: the previous SQL steers the table choice
        let prev_sql: String = req.history.iter().rev().map(|t| t.sql.as_str()).find(|s| !s.trim().is_empty()).unwrap_or("").to_string();
        let ctx: String = req.history.iter().map(|t| format!("{} {}\n", t.text, t.sql)).collect();
        let ctx = crate::util::cut_str(&ctx, 6000).to_string();
        let meta = lookup_dynamic_meta(&pool, &req.schema, &req.prompt, &[], &infos);
        let mut force: Vec<String> = req.tables.clone();
        force.extend(meta.force.iter().cloned());
        // with EAV metadata the attribute tables are forced in; the word "attribute" itself
        // would otherwise pull in every *_attribute_* helper table
        // (and the attribute codes it found, "price" would pull in every price index table)
        let pick_prompt = if meta.text.is_empty() {
            req.prompt.clone()
        } else {
            req.prompt
                .split_whitespace()
                .filter(|w| {
                    let w = w.to_lowercase();
                    let w = w.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_'));
                    !matches!(w, "attribute" | "attributes" | "eav") && !meta.covered.iter().any(|c| c == w || prompt::stem(w) == *c)
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut opts = pick_opts(force.clone());
        if !meta.force.is_empty() {
            // the metadata lookup found the tables: only a few others besides them
            opts.max_tables = opts.max_tables.min(force.len() + 4);
        }
        let mut picked = prompt::pick_tables(&pick_prompt, &prev_sql, &ctx, &infos, &opts);
        let (mut schema_text, mut names) = prompt::schema_text(&picked, &req.prompt, &opts);
        let mut metadata = meta.text.clone();
        on_event(AiEvent::ReadTables { tables: names.clone() });
        let mut need_tables_allowed = true;
        let mut explored = String::new();
        let mut rounds_left = if req.allow_explore { MAX_EXPLORE_ROUNDS } else { 0 };
        let current_schema = pool.schema(&req.schema);
        loop {
            let msgs = prompt::ask_messages(&prompt::AskPrompt {
                driver: pool.driver,
                schema_text: &schema_text,
                total_tables: infos.len(),
                shown_tables: names.len(),
                metadata: &metadata,
                allow_need_tables: need_tables_allowed,
                explore_rounds_left: rounds_left,
                history: &req.history,
                prompt: &req.prompt,
                explored: &explored,
                current_schema: &current_schema,
            });
            on_event(AiEvent::Status { text: format!("Asking {}", req.provider.label()) });
            let mut st = Streamer::new();
            let reply = self.ai_chat(req, model, &msgs, cancel, on_event, Some(&mut st))?;
            if need_tables_allowed {
                let wanted = prompt::parse_need_tables(&reply);
                if !wanted.is_empty() {
                    need_tables_allowed = false;
                    let resolved = prompt::resolve_requested_tables(&wanted, &infos, opts.max_tables);
                    let meta2 = lookup_dynamic_meta(&pool, &req.schema, &req.prompt, &wanted, &infos);
                    let mut f = resolved;
                    f.extend(meta2.force);
                    f.extend(force.iter().cloned());
                    if !meta2.text.is_empty() {
                        metadata = meta2.text;
                    }
                    opts = pick_opts(f);
                    picked = prompt::pick_tables(&pick_prompt, &prev_sql, &ctx, &infos, &opts);
                    let (t, n) = prompt::schema_text(&picked, &req.prompt, &opts);
                    schema_text = t;
                    names = n;
                    on_event(AiEvent::ReadTables { tables: names.clone() });
                    continue;
                }
            }
            let explore = if rounds_left > 0 { prompt::parse_explore(&reply) } else { vec![] };
            if !explore.is_empty() {
                rounds_left -= 1;
                on_event(AiEvent::Status { text: "Exploring the data".into() });
                for q in explore {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(err(ErrorCode::Canceled, "canceled"));
                    }
                    explored.push_str(&self.ai_explore(&pool, req, id, &q, on_event));
                    explored.push('\n');
                    ans.explored.push(q);
                }
                continue;
            }
            ans.sql = prompt::extract_sql(&reply);
            ans.text = prompt::prose_of(&reply);
            if ans.text.trim().to_uppercase().starts_with("EXPLORE:") {
                // out of exploration rounds: no answer text
                ans.text.clear();
            }
            if ans.sql.is_empty() && ans.text.is_empty() {
                return Err(err(ErrorCode::Internal, "the model returned an empty answer"));
            }
            break;
        }
        ans.tables_read = names;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamer_holds_back_directives_only() {
        let run = |chunks: &[&str]| {
            let mut st = Streamer::new();
            let mut out = String::new();
            for c in chunks {
                st.push(c, &mut |ev| {
                    if let AiEvent::Text { delta } = ev {
                        out.push_str(&delta);
                    }
                });
            }
            out
        };
        assert_eq!(run(&["EXPL", "ORE: SELECT 1"]), "");
        assert_eq!(run(&["NEED_TABLES: a"]), "");
        assert_eq!(run(&["Explo", "red the orders table"]), "Explored the orders table");
    }

    /// A small Magento-like EAV schema in a temp SQLite file.
    pub(crate) const EAV_FIXTURE: &str = "
CREATE TABLE IF NOT EXISTS eav_entity_type (entity_type_id INTEGER PRIMARY KEY, entity_type_code varchar(50) NOT NULL, entity_table varchar(255));
INSERT INTO eav_entity_type VALUES (1,'customer','customer_entity'),(3,'catalog_category','catalog_category_entity'),(4,'catalog_product','catalog_product_entity');
CREATE TABLE IF NOT EXISTS eav_attribute (attribute_id INTEGER PRIMARY KEY, entity_type_id INTEGER NOT NULL REFERENCES eav_entity_type(entity_type_id),
  attribute_code varchar(255) NOT NULL, backend_type varchar(8) NOT NULL DEFAULT 'static', frontend_input varchar(50), frontend_label varchar(255));
INSERT INTO eav_attribute VALUES (73,4,'name','varchar','text','Product Name'),(74,4,'sku','static','text','SKU'),
  (75,4,'description','text','textarea','Description'),(77,4,'price','decimal','price','Price'),(82,4,'weight','decimal','weight','Weight'),
  (97,4,'status','int','select','Enable Product'),(99,4,'visibility','int','select','Visibility'),(121,4,'url_key','varchar','text','URL Key'),
  (5,1,'firstname','varchar','text','First Name'),(7,1,'lastname','varchar','text','Last Name'),(45,3,'name','varchar','text','Name');
CREATE TABLE IF NOT EXISTS catalog_product_entity_decimal (value_id INTEGER PRIMARY KEY, attribute_id INTEGER NOT NULL REFERENCES eav_attribute(attribute_id),
  store_id INTEGER NOT NULL, entity_id INTEGER NOT NULL REFERENCES catalog_product_entity(entity_id), value decimal(20,6));
CREATE TABLE IF NOT EXISTS catalog_product_entity_int (value_id INTEGER PRIMARY KEY, attribute_id INTEGER NOT NULL REFERENCES eav_attribute(attribute_id),
  store_id INTEGER NOT NULL, entity_id INTEGER NOT NULL REFERENCES catalog_product_entity(entity_id), value int);
CREATE TABLE IF NOT EXISTS catalog_product_entity_text (value_id INTEGER PRIMARY KEY, attribute_id INTEGER NOT NULL REFERENCES eav_attribute(attribute_id),
  store_id INTEGER NOT NULL, entity_id INTEGER NOT NULL REFERENCES catalog_product_entity(entity_id), value text);
";

    fn fixture() -> (Arc<Core>, String) {
        let dir = std::env::temp_dir().join(format!("dbv-eav-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shop.sqlite");
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE store (store_id INTEGER PRIMARY KEY, code varchar(32), name varchar(255));
CREATE TABLE catalog_product_entity (entity_id INTEGER PRIMARY KEY, attribute_set_id int, type_id varchar(32), sku varchar(64), created_at datetime, updated_at datetime);
CREATE TABLE catalog_product_entity_varchar (value_id INTEGER PRIMARY KEY, attribute_id int NOT NULL, store_id int NOT NULL REFERENCES store(store_id),
  entity_id int NOT NULL REFERENCES catalog_product_entity(entity_id), value varchar(255));
CREATE TABLE customer_entity (entity_id INTEGER PRIMARY KEY, email varchar(255), store_id int REFERENCES store(store_id));
CREATE TABLE sales_order (entity_id INTEGER PRIMARY KEY, customer_id int REFERENCES customer_entity(entity_id), store_id int REFERENCES store(store_id), grand_total decimal(20,4), status varchar(32));",
            )
            .unwrap();
            for i in 0..40 {
                db.execute_batch(&format!("CREATE TABLE filler_{i}_log (id INTEGER PRIMARY KEY, note text, product_note text);")).unwrap();
            }
            db.execute_batch(EAV_FIXTURE).unwrap();
        }
        let core = Core::open_in(dir.join("state")).unwrap();
        let pid = core.projects().unwrap()[0].id.clone();
        let cfg = core
            .save_connection(ConnectionConfig { project_id: pid, driver: Driver::Sqlite, file_path: path.to_string_lossy().into_owned(), read_only: true, ..Default::default() })
            .unwrap();
        (core, cfg.id)
    }

    #[test]
    fn eav_basic_attributes_context() {
        let (core, id) = fixture();
        let pool = core.pool(&id).unwrap();
        let infos = core.table_infos(&pool, "").unwrap();
        let prompt_text = "can you select 10 products with basic attributes";
        let meta = lookup_dynamic_meta(&pool, "", prompt_text, &[], &infos);
        assert!(meta.text.contains("- name (attribute_id=73"), "{}", meta.text);
        assert!(meta.text.contains("price (attribute_id=77") && meta.text.contains("value_table=catalog_product_entity_decimal"), "{}", meta.text);
        assert!(meta.text.contains("status (attribute_id=97") && meta.text.contains("visibility"), "{}", meta.text);
        assert!(!meta.text.contains("attribute_id=45"), "category name must not show up for products: {}", meta.text);
        assert!(meta.text.contains("store_id = 0"), "{}", meta.text);
        // joins go through eav_attribute by code, with a worked example
        assert!(meta.text.contains("ea_name.attribute_code = 'name' AND ea_name.entity_type_id = 4"), "{}", meta.text);
        assert!(meta.text.contains("1 = Enabled, 2 = Disabled"), "{}", meta.text);
        assert!(meta.text.contains("Example of this pattern:"), "{}", meta.text);
        // everyday words map to attribute codes; generic words do not match noise attributes
        let m2 = lookup_dynamic_meta(&pool, "", "show enabled products that are visible", &[], &infos);
        assert!(m2.text.contains("- status (attribute_id=97") && m2.text.contains("- visibility (attribute_id=99"), "{}", m2.text);
        assert!(!m2.text.contains("- name ("), "{}", m2.text);
        for t in ["catalog_product_entity", "catalog_product_entity_varchar", "catalog_product_entity_decimal", "catalog_product_entity_int"] {
            assert!(meta.force.iter().any(|f| f == t), "{t} not forced: {:?}", meta.force);
        }
        let opts = pick_opts(meta.force.clone());
        let picked = prompt::pick_tables(prompt_text, "", "", &infos, &opts);
        let names: Vec<&str> = picked.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"catalog_product_entity_decimal"), "{names:?}");
        assert!(names.len() <= 12, "too many tables: {names:?}");
        assert!(!names.iter().any(|n| n.starts_with("filler_")), "junk tables picked: {names:?}");
    }
}
