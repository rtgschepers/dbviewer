//! Schema context and prompt builders (port of the Go `internal/ai/prompt.go` + `tasks.go`):
//! keyword table picking with FK expansion both ways, compact pseudo-DDL, task prompts and reply
//! extractors.
use crate::model::*;
use crate::sqltok::{self, Kind};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

#[derive(Clone, Debug)]
pub(crate) struct Message {
    pub role: &'static str,
    pub content: String,
}

pub(crate) fn sys(s: impl Into<String>) -> Message {
    Message { role: "system", content: s.into() }
}
pub(crate) fn user(s: impl Into<String>) -> Message {
    Message { role: "user", content: s.into() }
}

/// How many tables / columns go into a prompt.
#[derive(Clone, Debug)]
pub(crate) struct PickOptions {
    pub max_tables: usize,
    pub max_columns: usize,
    pub schema_budget: usize,
    pub all_tables_below: usize,
    pub force_tables: Vec<String>,
}

impl PickOptions {
    /// Compact limits (small schemas in tests).
    #[cfg(test)]
    pub fn small() -> Self {
        PickOptions { max_tables: 8, max_columns: 40, schema_budget: 14_000, all_tables_below: 20, force_tables: vec![] }
    }
    /// Larger, still token-efficient limits for the CLI models.
    pub fn large() -> Self {
        PickOptions { max_tables: 20, max_columns: 50, schema_budget: 28_000, all_tables_below: 40, force_tables: vec![] }
    }
}

/// One table with its columns.
#[derive(Clone, Debug)]
pub(crate) struct TableInfo {
    pub name: String,
    pub kind: TableKind,
    pub comment: String,
    pub rows: i64,
    pub columns: Vec<Column>,
}

fn set(s: &'static str) -> HashSet<&'static str> {
    s.split_whitespace().collect()
}

static STOP_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set("a an the of for with without by in on at to from and or not no me my our we i you
get give show list find fetch return select query make write all any every each per their its it them
some this that these those which where who what when how many much is are was were be been do does
than more less most least between top first last latest newest oldest recent new old only also just
please can could would should want need table tables row rows record records data value values
count number sum average avg min max sort ascending descending asc desc
there here into have has had one two three ten hundred day days week weeks month months year years today yesterday
same other basic main common standard important detail details info overview simple general")
});

static AUX_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| set("tmp temp replica idx cl backup bak old index grid cache"));

/// Name parts of bookkeeping tables (EAV metadata, id sequences): ranked down unless the prompt
/// asks for them ("which customers ordered most" is not about amasty_order_attribute_eav_…).
static META_PARTS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| set("eav attribute increment sequence"));

static COMMON_COLUMNS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set("id name title email status state type code sku created_at updated_at date amount total price qty quantity")
});

fn words_of(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Reduces simple English inflections ("orders" -> "order", "categories" -> "category").
pub(crate) fn stem(w: &str) -> String {
    let n = w.len();
    if n > 4 && w.ends_with("ies") {
        return format!("{}y", &w[..n - 3]);
    }
    if n > 4 && (w.ends_with("ses") || w.ends_with("xes") || w.ends_with("ches") || w.ends_with("shes")) {
        return w[..n - 2].to_string();
    }
    if n > 5 && w.ends_with("ing") {
        return w[..n - 3].to_string();
    }
    if n > 4 && w.ends_with("ed") && !w.ends_with("eed") {
        return w[..n - 2].to_string();
    }
    if n > 3 && w.ends_with('s') && !w.ends_with("ss") && !w.ends_with("us") {
        return w[..n - 1].to_string();
    }
    w.to_string()
}

fn part_match(w: &str, p: &str) -> bool {
    if p == w {
        return true;
    }
    let syn: &[&str] = match w {
        "quantity" => &["qty"],
        "qty" => &["quantity"],
        "address" => &["addr"],
        "number" => &["num", "no"],
        "description" => &["desc", "descr"],
        "product" => &["sku"],
        _ => &[],
    };
    syn.contains(&p)
}

/// Meaningful stemmed words of a prompt and its raw tokens.
pub(crate) fn prompt_words(prompt: &str) -> (Vec<String>, HashSet<String>) {
    let mut raw = HashSet::new();
    let mut seen = HashSet::new();
    let mut words = vec![];
    for tok in words_of(prompt) {
        for part in tok.split('_') {
            if part.len() < 3 || STOP_WORDS.contains(part) || part.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let s = stem(part);
            if seen.insert(s.clone()) {
                words.push(s);
            }
        }
        raw.insert(tok);
    }
    (words, raw)
}

/// Deduplicated keywords (raw tokens first, then stems) for metadata lookups.
pub(crate) fn prompt_keywords(prompt: &str) -> Vec<String> {
    let (words, _) = prompt_words(prompt);
    let mut out = vec![];
    let mut seen = HashSet::new();
    let mut add = |s: &str| {
        if s.len() < 3 || STOP_WORDS.contains(s) || s.chars().all(|c| c.is_ascii_digit()) || !seen.insert(s.to_string()) {
            return;
        }
        out.push(s.to_string());
    };
    for tok in words_of(prompt) {
        add(&tok);
    }
    for w in &words {
        add(w);
    }
    out
}

pub(crate) fn name_parts(name: &str) -> Vec<String> {
    name.to_lowercase().split(['_', '-', ' ', '.']).filter(|p| !p.is_empty()).map(stem).collect()
}

fn is_aux(name: &str) -> bool {
    name_parts(name).iter().any(|p| AUX_WORDS.contains(p.as_str()))
}

/// Lowercase unquoted table names a SQL text refers to (FROM / JOIN / UPDATE / INTO / TABLE).
pub(crate) fn referenced_tables(sql: &str) -> HashSet<String> {
    let toks = sqltok::tokenize(Driver::Postgres, sql).tokens;
    let mut out = HashSet::new();
    for (i, t) in toks.iter().enumerate() {
        if !matches!(t.lower.as_str(), "from" | "join" | "update" | "into" | "table") || t.kind != Kind::Word {
            continue;
        }
        let mut j = i + 1;
        let mut last = None;
        while j < toks.len() && matches!(toks[j].kind, Kind::Word | Kind::Ident) {
            last = Some(&toks[j]);
            if toks.get(j + 1).is_some_and(|n| n.text == ".") {
                j += 2;
            } else {
                break;
            }
        }
        if let Some(l) = last {
            out.insert(sqltok::ident_text(l).to_lowercase());
        }
    }
    // backtick names (mysql) tokenize as strings/punct in the pg dialect: catch them too
    let mysql = sqltok::tokenize(Driver::Mysql, sql).tokens;
    for (i, t) in mysql.iter().enumerate() {
        if t.kind == Kind::Word && matches!(t.lower.as_str(), "from" | "join" | "update" | "into" | "table") {
            let mut j = i + 1;
            let mut last = None;
            while j < mysql.len() && matches!(mysql[j].kind, Kind::Word | Kind::Ident) {
                last = Some(&mysql[j]);
                if mysql.get(j + 1).is_some_and(|n| n.text == ".") {
                    j += 2;
                } else {
                    break;
                }
            }
            if let Some(l) = last {
                out.insert(sqltok::ident_text(l).to_lowercase());
            }
        }
    }
    out
}

/// Selects the tables most relevant to the prompt (see the Go `PickTablesWith`).
pub(crate) fn pick_tables<'a>(prompt: &str, sql: &str, context: &str, tables: &'a [TableInfo], opts: &PickOptions) -> Vec<&'a TableInfo> {
    if tables.is_empty() {
        return vec![];
    }
    let by_name: HashMap<String, &TableInfo> = tables.iter().map(|t| (t.name.to_lowercase(), t)).collect();
    if tables.len() <= opts.all_tables_below {
        // forced tables first, then the rest in schema order
        let mut out: Vec<&TableInfo> = opts.force_tables.iter().filter_map(|f| by_name.get(&f.trim().to_lowercase()).copied()).collect();
        for t in tables {
            if !out.iter().any(|o| o.name == t.name) {
                out.push(t);
            }
        }
        return out;
    }
    let (words, raw) = prompt_words(prompt);
    let in_query = referenced_tables(sql);
    let in_context = referenced_tables(context);
    let mut inbound: HashMap<String, usize> = HashMap::new();
    let mut children: HashMap<String, Vec<&TableInfo>> = HashMap::new();
    let mut child_seen = HashSet::new();
    for t in tables {
        let lname = t.name.to_lowercase();
        for c in &t.columns {
            if let Some(fk) = &c.fk {
                if !fk.table.eq_ignore_ascii_case(&t.name) {
                    let target = fk.table.to_lowercase();
                    *inbound.entry(target.clone()).or_default() += 1;
                    if child_seen.insert(format!("{target}\x00{lname}")) {
                        children.entry(target).or_default().push(t);
                    }
                }
            }
        }
    }
    let word_hits = |t: &TableInfo| {
        let parts = name_parts(&t.name);
        words.iter().filter(|w| parts.iter().any(|p| part_match(w, p))).count()
    };
    let mut list: Vec<(&TableInfo, f64)> = vec![];
    for t in tables {
        let lname = t.name.to_lowercase();
        let mut s = 0.0;
        if raw.contains(&lname) {
            s += 100.0;
        }
        if in_query.contains(&lname) {
            s += 80.0;
        }
        if in_context.contains(&lname) {
            s += 15.0;
        }
        let parts = name_parts(&t.name);
        let mut matched = 0;
        for w in &words {
            if parts.iter().any(|p| part_match(w, p)) {
                s += 10.0;
                matched += 1;
            } else if w.len() >= 4 && lname.contains(w.as_str()) {
                s += 3.0;
                matched += 1;
            } else if t.columns.iter().any(|c| name_parts(&c.name).iter().any(|p| part_match(w, p))) {
                s += 2.0;
            }
        }
        if s == 0.0 {
            continue;
        }
        let extra = parts.len().saturating_sub(matched);
        s -= 0.75 * extra as f64;
        for p in &parts {
            if AUX_WORDS.contains(p.as_str()) {
                s -= 4.0;
            } else if META_PARTS.contains(p.as_str()) && !words.iter().any(|w| part_match(w, p)) {
                s -= 4.0;
            }
        }
        if s > 0.0 {
            s += 1.5 * inbound.get(&lname).copied().unwrap_or(0).min(4) as f64;
            if t.rows > 0 {
                s += ((t.rows as f64).log10() / 2.0).min(2.0);
            }
        }
        if s > 0.0 {
            list.push((t, s));
        }
    }
    list.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.name.len().cmp(&b.0.name.len())));

    let mut out: Vec<&TableInfo> = vec![];
    let mut picked: HashSet<String> = HashSet::new();
    let max = opts.max_tables;
    let add = |t: Option<&&'a TableInfo>, out: &mut Vec<&'a TableInfo>, picked: &mut HashSet<String>| -> bool {
        if let Some(t) = t {
            if out.len() < max && picked.insert(t.name.to_lowercase()) {
                out.push(t);
                return true;
            }
        }
        false
    };
    for f in &opts.force_tables {
        add(by_name.get(&f.trim().to_lowercase()), &mut out, &mut picked);
    }
    let reserve = (max * 2 / 5).clamp(2, 8);
    let primary_limit = max.saturating_sub(reserve).max(1);
    // weak matches (a column name, a substring) only make it when nothing better exists
    let min_score = list.first().map(|(_, s)| (s * 0.55).max(5.0)).unwrap_or(0.0);
    let mut primaries = vec![];
    for (t, score) in &list {
        if out.len() >= primary_limit || *score < min_score {
            break;
        }
        if add(Some(t), &mut out, &mut picked) {
            primaries.push(*t);
        }
    }
    for t in out.clone() {
        if out.len() >= max {
            break;
        }
        for c in &t.columns {
            if let Some(fk) = &c.fk {
                add(by_name.get(&fk.table.to_lowercase()), &mut out, &mut picked);
            }
        }
    }
    let roots: Vec<&TableInfo> = primaries.iter().take(4).copied().collect();
    let per_parent = if max >= 16 { 6 } else { 3 };
    let mut added_children = vec![];
    for root in &roots {
        if out.len() >= max {
            break;
        }
        let rname = root.name.to_lowercase();
        let prefix = format!("{rname}_");
        let mut kids = children.get(&rname).cloned().unwrap_or_default();
        kids.sort_by(|a, b| {
            let (la, lb) = (a.name.to_lowercase(), b.name.to_lowercase());
            is_aux(&la)
                .cmp(&is_aux(&lb))
                .then(lb.starts_with(&prefix).cmp(&la.starts_with(&prefix)))
                .then(word_hits(b).cmp(&word_hits(a)))
                .then(b.rows.cmp(&a.rows))
                .then(la.len().cmp(&lb.len()))
        });
        let mut n = 0;
        for k in kids {
            if n >= per_parent || out.len() >= max {
                break;
            }
            if is_aux(&k.name) && word_hits(k) == 0 {
                continue;
            }
            if inbound.get(&rname).copied().unwrap_or(0) > 20 && !k.name.to_lowercase().starts_with(&prefix) && word_hits(k) == 0 {
                continue;
            }
            if add(Some(&k), &mut out, &mut picked) {
                added_children.push(k);
                n += 1;
            }
        }
    }
    for ch in added_children {
        if out.len() >= max {
            break;
        }
        for c in &ch.columns {
            if let Some(fk) = &c.fk {
                let parent = by_name.get(&fk.table.to_lowercase()).copied();
                if add(parent.as_ref(), &mut out, &mut picked) {
                    if let Some(p) = parent {
                        for pc in &p.columns {
                            if let Some(pfk) = &pc.fk {
                                add(by_name.get(&pfk.table.to_lowercase()), &mut out, &mut picked);
                            }
                        }
                    }
                }
            }
        }
    }
    if max >= 12 {
        for root in &roots {
            if out.len() >= max {
                break;
            }
            let rname = root.name.to_lowercase();
            if children.get(&rname).is_some_and(|k| !k.is_empty()) {
                continue;
            }
            let prefix = format!("{rname}_");
            let mut sibs: Vec<&TableInfo> = tables
                .iter()
                .filter(|t| {
                    let lt = t.name.to_lowercase();
                    lt.starts_with(&prefix) && !picked.contains(&lt) && !is_aux(&lt)
                })
                .collect();
            sibs.sort_by(|a, b| word_hits(b).cmp(&word_hits(a)).then(b.rows.cmp(&a.rows)).then(a.name.len().cmp(&b.name.len())));
            for s in sibs.into_iter().take(5) {
                add(Some(&s), &mut out, &mut picked);
            }
        }
    }
    for (t, score) in &list {
        if *score < min_score {
            break;
        }
        add(Some(t), &mut out, &mut picked);
    }
    out
}

fn trim_columns<'a>(cols: &'a [Column], words: &[String], max: usize) -> (Vec<&'a Column>, usize) {
    if cols.len() <= max {
        return (cols.iter().collect(), 0);
    }
    let mut keep = vec![false; cols.len()];
    let mut n = 0;
    let mut mark = |i: usize, keep: &mut Vec<bool>| {
        if !keep[i] && n < max {
            keep[i] = true;
            n += 1;
        }
    };
    for (i, c) in cols.iter().enumerate() {
        if c.pk || c.fk.is_some() {
            mark(i, &mut keep);
        }
    }
    for (i, c) in cols.iter().enumerate() {
        let parts = name_parts(&c.name);
        if words.iter().any(|w| parts.iter().any(|p| part_match(w, p))) {
            mark(i, &mut keep);
        }
    }
    for (i, c) in cols.iter().enumerate() {
        if COMMON_COLUMNS.contains(c.name.to_lowercase().as_str()) {
            mark(i, &mut keep);
        }
    }
    for i in 0..cols.len() {
        mark(i, &mut keep);
    }
    let out: Vec<&Column> = cols.iter().zip(&keep).filter(|(_, k)| **k).map(|(c, _)| c).collect();
    let hidden = cols.len() - out.len();
    (out, hidden)
}

fn table_line(t: &TableInfo, cols: &[&Column], hidden: usize) -> String {
    let mut l = t.name.clone();
    if matches!(t.kind, TableKind::View | TableKind::MaterializedView) {
        l.push_str(" (view)");
    }
    l.push('(');
    for (i, c) in cols.iter().enumerate() {
        if i > 0 {
            l.push_str(", ");
        }
        l.push_str(&c.name);
        if !c.type_name.is_empty() {
            l.push(' ');
            l.push_str(&c.type_name);
        }
        if c.pk {
            l.push_str(" PK");
        }
        if let Some(fk) = &c.fk {
            l.push_str(&format!(" -> {}.{}", fk.table, fk.column));
        }
    }
    if hidden > 0 {
        l.push_str(&format!(", … {hidden} more columns"));
    }
    l.push(')');
    if !t.comment.is_empty() {
        // capped: a huge COMMENT ON TABLE must not eat the schema budget
        l.push_str(&format!(" -- {}", truncate_text(&t.comment.replace('\n', " "), 200)));
    }
    l.push('\n');
    l
}

/// Compact pseudo-DDL within the budget; returns the text and the table names it shows.
pub(crate) fn schema_text(tables: &[&TableInfo], prompt: &str, opts: &PickOptions) -> (String, Vec<String>) {
    let (words, _) = prompt_words(prompt);
    let mut b = String::new();
    let mut names = vec![];
    for t in tables {
        let (cols, hidden) = trim_columns(&t.columns, &words, opts.max_columns);
        let line = table_line(t, &cols, hidden);
        if b.len() + line.len() > opts.schema_budget {
            if !names.is_empty() {
                break;
            }
            // the first (best) table alone is over budget: keep it, cut to the budget
            b.push_str(&truncate_text(&line, opts.schema_budget));
            b.push('\n');
            names.push(t.name.clone());
            continue;
        }
        b.push_str(&line);
        names.push(t.name.clone());
    }
    (b, names)
}

/// One table for the filter prompt: every column of normal (even wide) tables; only an
/// extreme one is trimmed, keeping the columns the prompt names.
pub(crate) fn table_text(t: &TableInfo, prompt: &str) -> String {
    const FILTER_MAX_COLUMNS: usize = 400;
    let (words, _) = prompt_words(prompt);
    let (cols, hidden) = trim_columns(&t.columns, &words, FILTER_MAX_COLUMNS);
    table_line(t, &cols, hidden)
}

pub(crate) fn dialect_name(d: Driver) -> &'static str {
    d.label()
}

pub(crate) fn dialect_hints(d: Driver) -> &'static str {
    match d {
        Driver::Mysql => "Use MySQL syntax: NOW(), CURDATE(), DATE_SUB(NOW(), INTERVAL 7 DAY), DATE_FORMAT(col, '%Y-%m'), backticks only when a name needs quoting.",
        Driver::Postgres => "Use PostgreSQL syntax: now(), current_date, now() - interval '7 days', date_trunc('month', col), ILIKE for case-insensitive matching, double quotes only when a name needs quoting.",
        Driver::Sqlite => "Use SQLite syntax: date('now'), date('now', '-7 days'), strftime('%Y-%m', col); there is no YEAR() or NOW().",
    }
}

fn convert_hints(to: Driver) -> &'static str {
    match to {
        Driver::Mysql => "MySQL: quote names with backticks only where the original quoted them; NOW(), CURDATE(), DATE_SUB(x, INTERVAL n DAY), DATE_FORMAT, IFNULL, CONCAT(), LIMIT n OFFSET m, AUTO_INCREMENT, no RETURNING, no ILIKE (use LIKE), no ::casts (use CAST).",
        Driver::Postgres => "PostgreSQL: quote names with double quotes only where the original quoted them (never backticks); now(), current_date, x - interval '7 days', to_char, date_trunc, COALESCE, || for concatenation, ILIKE, LIMIT n OFFSET m, GENERATED ALWAYS AS IDENTITY or serial, true/false for booleans.",
        Driver::Sqlite => "SQLite: quote names with double quotes only where the original quoted them (never backticks); date('now'), datetime('now', '-7 days'), strftime('%Y-%m', x), IFNULL, || for concatenation, LIMIT n OFFSET m, INTEGER PRIMARY KEY AUTOINCREMENT, no ILIKE (LIKE is case-insensitive), no YEAR() or NOW().",
    }
}

pub(crate) fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d (%A)").to_string()
}

const SQL_BLOCK_RULE: &str = "Reply with exactly one SQL statement in a single ```sql code block and nothing else: no explanation.";

pub(crate) fn truncate_text(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    format!("{}…", crate::util::cut_str(s, n))
}

/// Ask: a console question answered with a short text and/or one SQL statement.
pub(crate) struct AskPrompt<'a> {
    pub driver: Driver,
    pub schema_text: &'a str,
    pub total_tables: usize,
    pub shown_tables: usize,
    pub metadata: &'a str,
    pub allow_need_tables: bool,
    pub explore_rounds_left: usize,
    pub history: &'a [AiTurn],
    pub prompt: &'a str,
    pub explored: &'a str,
    pub current_schema: &'a str,
}

pub(crate) fn ask_messages(p: &AskPrompt) -> Vec<Message> {
    let d = dialect_name(p.driver);
    let mut rules = format!(
        "You are the assistant of a {d} database tool. You answer questions about the user's database by writing SQL.
Rules:
- Reply in Markdown: at most 3 short sentences, and when a query answers the question, exactly one SQL statement in a single ```sql code block. Do not describe the query line by line.
- Use only the tables and columns listed in the schema. Never invent a table or column.
- Join with explicit JOIN ... ON using the references shown as \"column -> table.column\"; give tables short aliases.
- Prefer queries that return few, meaningful columns; add LIMIT 100 to queries that may return many rows unless the user asks for all of them.
- {}
- Only write UPDATE, DELETE, INSERT or schema changes when the user explicitly asks for them; then say what it changes.
- For a follow-up request (\"now group that by month\"), change the previous query.",
        dialect_hints(p.driver)
    );
    if p.allow_need_tables && p.total_tables > p.shown_tables {
        rules.push_str(
            "\n- If the answer requires table(s) not listed in the schema, do NOT invent tables — reply with ONLY one line: NEED_TABLES: <comma-separated table names or prefixes>",
        );
    }
    if p.explore_rounds_left > 0 {
        rules.push_str(&format!(
            "\n- If you must look at the data first (the distinct values of a status column, a sample row, how a value is spelled), reply with ONLY up to 2 lines of the form EXPLORE: <one read-only SELECT with LIMIT 20 or less> and nothing else. You get the results and then answer. {} exploration round(s) left; do not explore when the schema is enough.",
            p.explore_rounds_left
        ));
    }
    let mut u = String::from("Schema");
    if p.total_tables > p.shown_tables {
        u.push_str(&format!(" (the {} tables most relevant to the request, out of {})", p.shown_tables, p.total_tables));
    }
    if !p.current_schema.is_empty() {
        u.push_str(&format!(", current schema {}", p.current_schema));
    }
    u.push_str(":\n");
    u.push_str(if p.schema_text.is_empty() { "(no matching tables found)\n" } else { p.schema_text });
    if !p.metadata.trim().is_empty() {
        u.push_str(&format!("\nDatabase metadata:\n{}\n", p.metadata.trim()));
    }
    u.push_str(&format!("\nToday is {}.\n", today()));
    let hist = history_text(p.history);
    if !hist.is_empty() {
        u.push_str("\nConversation so far:\n");
        u.push_str(&hist);
    }
    if !p.explored.is_empty() {
        u.push_str("\nResults of your exploration queries:\n");
        u.push_str(p.explored);
    }
    u.push_str(&format!("\nQuestion: {}", p.prompt.trim()));
    vec![sys(rules), user(u)]
}

/// The thread so far, newest last, within ~12 KB.
fn history_text(turns: &[AiTurn]) -> String {
    let mut parts: Vec<String> = vec![];
    let mut total = 0;
    for t in turns.iter().rev() {
        let mut s = String::new();
        let who = if t.role == "assistant" { "Assistant" } else { "User" };
        if !t.text.trim().is_empty() && t.text.trim() != t.sql.trim() {
            s.push_str(&format!("{who}: {}\n", truncate_text(t.text.trim(), 1500)));
        }
        if !t.sql.trim().is_empty() {
            s.push_str(&format!("SQL ({who}):\n```sql\n{}\n```\n", truncate_text(t.sql.trim(), 3000)));
        }
        if !t.result.trim().is_empty() {
            s.push_str(&format!("Result:\n{}\n", truncate_text(t.result.trim(), 2500)));
        }
        if s.is_empty() {
            continue;
        }
        total += s.len();
        if total > 12_000 && !parts.is_empty() {
            break;
        }
        parts.push(s);
    }
    parts.reverse();
    parts.join("\n")
}

pub(crate) fn fix_messages(d: Driver, sql: &str, db_error: &str, schema_text: &str, history: &[AiTurn]) -> Vec<Message> {
    let s = format!(
        "You fix {} queries that failed. Rules:
- {SQL_BLOCK_RULE}
- Fix the cause of the error and change nothing else: keep the rest of the query, its formatting and its intent.
- Use only the tables and columns listed in the schema. If a name is misspelled, use the closest listed name.
- {}",
        dialect_name(d),
        dialect_hints(d)
    );
    let mut u = String::new();
    if !schema_text.trim().is_empty() {
        u.push_str(&format!("Schema:\n{schema_text}\n"));
    }
    let hist = history_text(history);
    if !hist.is_empty() {
        u.push_str(&format!("Conversation so far:\n{hist}\n"));
    }
    u.push_str(&format!(
        "Today is {}.\n\nThis query failed:\n```sql\n{}\n```\n\nError: {}\n\nReturn the corrected query.",
        today(),
        sql.trim(),
        truncate_text(db_error.trim(), 800)
    ));
    vec![sys(s), user(u)]
}

pub(crate) fn convert_messages(from: &str, to: Driver, sql: &str) -> Vec<Message> {
    let to_name = dialect_name(to);
    let from = if from.trim().is_empty() { "another SQL dialect".to_string() } else { from.trim().to_string() };
    let s = format!(
        "You convert SQL from {from} to {to_name}. Rules:
- Reply with the converted SQL in a single ```sql code block and nothing else: no explanation.
- Keep the same statements, tables, columns, aliases, logic and line layout. Change only syntax, functions, types and identifier quoting that differ in {to_name}.
- {}",
        convert_hints(to)
    );
    vec![sys(s), user(format!("Convert this {from} SQL to {to_name}:\n```sql\n{}\n```", sql.trim()))]
}

pub(crate) fn explain_messages(d: Driver, sql: &str, schema_text: &str) -> Vec<Message> {
    let s = "You explain SQL queries to a developer in plain English. Rules:
- Reply with 3 to 5 short sentences in one paragraph.
- Say what the query returns (or changes), from which tables, how they are joined, which rows it filters, and how it groups and sorts.
- Be concrete: name the tables and columns, and give values and limits as written in the query.
- No SQL, no lists, no headings, no introduction like \"This query\".";
    let mut u = String::new();
    if !schema_text.trim().is_empty() {
        u.push_str(&format!("Schema:\n{schema_text}\n"));
    }
    u.push_str(&format!("Explain this {} query:\n```sql\n{}\n```", dialect_name(d), sql.trim()));
    vec![sys(s), user(u)]
}

pub(crate) fn plan_messages(d: Driver, sql: &str, plan: &str, tables_text: &str) -> Vec<Message> {
    let s = format!(
        "You review {} query plans for a developer. Be short and concrete. Reply in exactly this format:

Problems:
- one line per problem: the table and what is slow (full table scan, many rows read, filesort, temporary table, no usable index, a function on an indexed column). At most 4 lines. If the plan is fine, write one line saying so.

Indexes:
```sql
CREATE INDEX idx_<table>_<column> ON <table> (<column>, …);
```
(one statement per line, or the single line \"None needed.\" instead of the code block)

Rules:
- Only suggest an index on columns the query filters (WHERE), joins on or sorts on, and never when an existing index already starts with those columns. Equality columns first, then range / sort columns.
- Do not mention plan ids or node numbers.
- Every CREATE INDEX needs ON <table>. Use the exact table and column names given.
- Small tables (under ~1,000 rows) do not need indexes.
- Nothing else: no introduction, no summary.",
        dialect_name(d)
    );
    let mut u = format!("Query:\n```sql\n{}\n```\n\nEXPLAIN output:\n{}\n", sql.trim(), truncate_text(plan.trim(), 6000));
    if !tables_text.is_empty() {
        u.push_str(&format!("\nTables (estimated rows, existing indexes):\n{tables_text}"));
    }
    vec![sys(s), user(u)]
}

pub(crate) fn plan_tables_text(tables: &[(String, i64, Vec<Index>, Vec<String>)]) -> String {
    let mut b = String::new();
    for (name, rows, idx, cols) in tables {
        b.push_str(&format!("- {name}"));
        if *rows >= 0 {
            b.push_str(&format!(" (~{rows} rows)"));
        }
        b.push_str(": indexes ");
        if idx.is_empty() {
            b.push_str("none");
        }
        for (i, ix) in idx.iter().enumerate() {
            if i > 0 {
                b.push_str(", ");
            }
            let n = if ix.primary {
                "PRIMARY".to_string()
            } else if ix.unique {
                format!("{} UNIQUE", ix.name)
            } else {
                ix.name.clone()
            };
            b.push_str(&format!("{n}({})", ix.columns.join(", ")));
        }
        if !cols.is_empty() {
            b.push_str(&format!("; columns used by the query: {}", cols.iter().take(60).cloned().collect::<Vec<_>>().join(", ")));
        }
        b.push('\n');
    }
    b
}

pub(crate) fn name_messages(text: &str) -> Vec<Message> {
    let s = "Reply with only a 2 to 5 word title in sentence case for this database question or query, like \"Paid orders per month\". No quotes, no period.";
    vec![sys(s), user(truncate_text(text.trim(), 600))]
}

pub(crate) fn summarize_messages(prompt: &str, sql: &str, rows: &str) -> Vec<Message> {
    let s = "You answer a question from the result of a SQL query. Reply with one or two plain sentences that answer the question directly with the numbers / names from the result. No SQL, no lists, no introduction. If the result does not answer the question, say so briefly.";
    let mut u = format!("Question: {}\n", prompt.trim());
    if !sql.trim().is_empty() {
        u.push_str(&format!("\nQuery:\n```sql\n{}\n```\n", truncate_text(sql.trim(), 3000)));
    }
    u.push_str(&format!("\nResult (tab separated):\n{}\n", truncate_text(rows.trim(), 6000)));
    vec![sys(s), user(u)]
}

// ---------------------------------------------------------------------------
// Filters

pub(crate) const MAX_DISTINCT: usize = 30;

static CATEGORICAL: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set("status state type kind category categories method mode level stage role gender
country currency channel source origin priority group tier plan segment carrier provider gateway locale language lang
visibility condition reason action event outcome result payment shipping")
});

static IDENTITY_PARTS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set("email mail name firstname lastname sku title description desc comment note url path ip phone telephone street address token hash uuid guid password")
});

fn varchar_len(t: &str) -> Option<usize> {
    let lt = t.to_lowercase();
    let rest = ["character varying", "varchar", "character", "char"].iter().find_map(|p| lt.strip_prefix(p))?;
    let rest = rest.trim_start().strip_prefix('(')?;
    rest.split(')').next()?.trim().parse().ok()
}

/// Short text columns whose distinct values the model should see for a filter.
pub(crate) fn filter_candidates<'a>(cols: &'a [Column], prompt: &str, max: usize) -> Vec<&'a Column> {
    let (words, _) = prompt_words(prompt);
    let (mut named, mut typical) = (vec![], vec![]);
    for c in cols {
        if c.kind != ValueKind::String || c.pk || c.fk.is_some() {
            continue;
        }
        let lt = c.type_name.to_lowercase();
        if lt.starts_with("enum") || lt.starts_with("set(") || varchar_len(&lt).is_some_and(|n| n > 100) {
            continue;
        }
        let parts = name_parts(&c.name);
        let typ = parts.iter().any(|p| CATEGORICAL.contains(p.as_str()));
        let mut hit = parts.iter().any(|p| words.iter().any(|w| part_match(w, p)));
        if hit && !typ && parts.iter().any(|p| IDENTITY_PARTS.contains(p.as_str())) {
            hit = false;
        }
        if hit {
            named.push(c);
        } else if typ {
            typical.push(c);
        }
    }
    named.extend(typical);
    named.truncate(max);
    named
}

pub(crate) fn values_text(values: &[(String, Vec<String>)]) -> String {
    let mut b = String::new();
    for (c, vs) in values {
        if vs.is_empty() {
            continue;
        }
        let q: Vec<String> = vs.iter().map(|v| format!("'{}'", v.replace('\'', "''"))).collect();
        b.push_str(&format!("{c}: {}\n", q.join(", ")));
    }
    b
}

pub(crate) fn filter_messages(d: Driver, table: &str, table_text: &str, values_text: &str, prompt: &str) -> Vec<Message> {
    let s = format!(
        "You write {} filters for one table. Rules:
- Reply with exactly one statement \"SELECT * FROM {table} WHERE …\" in a single ```sql code block and nothing else.
- Filter on the columns of {table} only. If the request needs another table, use a subquery (column IN (SELECT …)); never JOIN.
- Write only the conditions the request asks for. Test each requested thing on ONE column: if a word matches a value listed under \"Values\", use that column only.
- The columns under \"Values\" contain only the values listed: compare with those exact values.
- Put conditions joined with OR in parentheses.
- Relative periods (last week, last 30 days): use date functions relative to now. A calendar year or month: a range like created_at >= '2024-01-01' AND created_at < '2025-01-01'.
- Add ORDER BY only when the request asks for a sort order or for the newest / largest / … rows. No LIMIT.
- {}",
        dialect_name(d),
        dialect_hints(d)
    );
    let mut u = format!("Table:\n{table_text}");
    if !values_text.is_empty() {
        u.push_str(&format!("\nValues:\n{values_text}"));
    }
    u.push_str(&format!("\nToday is {}.\n\nRequest: {}", today(), prompt.trim()));
    vec![sys(s), user(u)]
}

// ---------------------------------------------------------------------------
// Reply extraction

/// Removes <think> blocks (and a dangling one) from a reply.
pub(crate) fn strip_thinking(reply: &str) -> String {
    let mut s = reply.to_string();
    while let Some(i) = s.find("<think>") {
        match s[i..].find("</think>") {
            Some(j) => s.replace_range(i..i + j + "</think>".len(), ""),
            None => {
                s.truncate(i);
                break;
            }
        }
    }
    if let Some(i) = s.rfind("</think>") {
        s = s[i + "</think>".len()..].to_string();
    }
    s.trim().to_string()
}

const SQL_START: &[&str] = &[
    "select", "with", "insert", "update", "delete", "create", "alter", "drop", "show", "explain", "replace", "truncate",
    "describe", "desc", "pragma", "set", "call", "grant", "revoke",
];

/// The SQL of a reply: the first ``` code block, else the text from the first line that starts
/// with a SQL keyword.
pub(crate) fn extract_sql(reply: &str) -> String {
    let s = strip_thinking(reply);
    if let Some(i) = s.find("```") {
        let rest = &s[i + 3..];
        let Some(nl) = rest.find('\n') else { return String::new() };
        let mut body = &rest[nl + 1..];
        if let Some(j) = body.find("```") {
            body = &body[..j];
        }
        return body.trim().to_string();
    }
    let mut off = 0;
    for line in s.split_inclusive('\n') {
        let t = line.trim_start().to_lowercase();
        let first: String = t.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
        if SQL_START.contains(&first.as_str()) {
            return s[off..].trim().to_string();
        }
        off += line.len();
    }
    String::new()
}

/// The reply without its SQL code block(s) (the prose part of an answer).
pub(crate) fn prose_of(reply: &str) -> String {
    let s = strip_thinking(reply);
    let mut out = String::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find("```") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 3..];
        match after.find("```") {
            Some(j) => rest = &after[j + 3..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.lines().map(str::trim_end).collect::<Vec<_>>().join("\n").trim().to_string()
}

/// Lines "NEED_TABLES: a, b" -> requested names / prefixes (None when the reply has SQL).
pub(crate) fn parse_need_tables(reply: &str) -> Vec<String> {
    let s = strip_thinking(reply);
    if s.contains("```") {
        return vec![];
    }
    let Some(line) = s.lines().find(|l| l.trim_start().to_uppercase().starts_with("NEED_TABLES")) else {
        return vec![];
    };
    let Some((_, list)) = line.split_once(':') else { return vec![] };
    let mut out = vec![];
    let mut seen = HashSet::new();
    for part in list.split([',', ';']) {
        let mut t = part.trim().trim_matches(['`', '"', '\'', '(', ')', ' ']).to_string();
        if let Some(i) = t.find(['<', '*', '%', '{', '[']) {
            t.truncate(i);
        }
        let low = t.trim().to_lowercase();
        if low.len() >= 2 && seen.insert(low.clone()) {
            out.push(low);
        }
    }
    out
}

/// "EXPLORE: <select>" lines of a reply.
pub(crate) fn parse_explore(reply: &str) -> Vec<String> {
    let s = strip_thinking(reply);
    if s.contains("```sql") {
        return vec![];
    }
    s.lines()
        .filter_map(|l| {
            let t = l.trim().trim_start_matches(['-', '*', ' ']);
            let up = t.to_uppercase();
            if up.starts_with("EXPLORE:") {
                Some(t[8..].trim().trim_matches('`').trim().trim_end_matches(';').to_string())
            } else {
                None
            }
        })
        .filter(|q| !q.is_empty())
        .take(2)
        .collect()
}

/// Requested names / prefixes / keywords -> concrete table names.
pub(crate) fn resolve_requested_tables(terms: &[String], tables: &[TableInfo], max: usize) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut seen = HashSet::new();
    let exact: HashMap<String, &str> = tables.iter().map(|t| (t.name.to_lowercase(), t.name.as_str())).collect();
    let mut add = |n: &str, out: &mut Vec<String>| -> bool {
        if out.len() < max && seen.insert(n.to_lowercase()) {
            out.push(n.to_string());
            true
        } else {
            false
        }
    };
    for t in terms {
        if let Some(n) = exact.get(t) {
            add(n, &mut out);
        }
    }
    for t in terms.iter().filter(|t| !exact.contains_key(*t)) {
        let mut n = 0;
        for tb in tables {
            let lt = tb.name.to_lowercase();
            if lt.starts_with(t.as_str()) && !is_aux(&lt) && add(&tb.name, &mut out) {
                n += 1;
                if n >= 8 {
                    break;
                }
            }
        }
    }
    for t in terms.iter().filter(|t| !exact.contains_key(*t) && t.len() >= 3) {
        let mut n = 0;
        for tb in tables {
            let lt = tb.name.to_lowercase();
            if lt.contains(t.as_str()) && !is_aux(&lt) && add(&tb.name, &mut out) {
                n += 1;
                if n >= 4 {
                    break;
                }
            }
        }
    }
    out
}

/// Cleans a naming reply: first line, no quotes / markdown / "Title:" prefix / trailing period.
pub(crate) fn extract_title(reply: &str) -> String {
    let s = strip_thinking(reply);
    for line in s.lines() {
        let mut l = line.trim().trim_matches(['*', '#', '`', '>', '-', '_', ' ']).to_string();
        for p in ["title:", "name:", "query name:"] {
            if l.to_lowercase().starts_with(p) {
                l = l[p.len()..].trim().to_string();
            }
        }
        let l = l.trim_matches(['"', '\'', '“', '”', '‘', '’', '`', '*', ' ']).trim_end_matches(['.', '!']).to_string();
        if l.is_empty() || (l.to_lowercase().starts_with("sql") && l.len() <= 4) {
            continue;
        }
        let mut l: String = l.chars().take(60).collect();
        if s.chars().count() > 60 {
            if let Some(i) = l.rfind(' ') {
                if i > 30 {
                    l.truncate(i);
                }
            }
        }
        let mut c = l.chars();
        return match c.next() {
            Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            None => String::new(),
        };
    }
    String::new()
}

/// WHERE condition and ORDER BY list of a filter reply.
pub(crate) fn extract_filter(d: Driver, reply: &str) -> Result<(String, String), String> {
    let mut sql = extract_sql(reply);
    if sql.is_empty() {
        sql = strip_thinking(reply);
    }
    let sql = sql.trim().trim_end_matches(';').trim().to_string();
    if sql.is_empty() {
        return Err("empty reply".into());
    }
    let mut toks = sqltok::tokenize(d, &sql).tokens;
    let mut depth = 0;
    let mut idx: HashMap<String, usize> = HashMap::new();
    let mut alias = String::new();
    let clause_word = |w: &str| {
        matches!(
            w,
            "where" | "group" | "having" | "order" | "limit" | "offset" | "fetch" | "union" | "window" | "for" | "join" | "left"
                | "right" | "inner" | "outer" | "cross" | "natural" | "on" | "using"
        )
    };
    let mut cut = None;
    for i in 0..toks.len() {
        let t = &toks[i];
        if t.kind == Kind::Punct {
            match t.text.as_str() {
                "(" => depth += 1,
                ")" => depth -= 1,
                ";" if depth == 0 => {
                    cut = Some(i);
                    break;
                }
                _ => {}
            }
            continue;
        }
        if depth != 0 || t.kind != Kind::Word {
            continue;
        }
        if t.lower == "join" {
            return Err("the model joined another table; rephrase the request for this table's columns".into());
        }
        if matches!(t.lower.as_str(), "select" | "from" | "where" | "group" | "having" | "order" | "limit" | "offset" | "fetch" | "union" | "window" | "for") {
            idx.entry(t.lower.clone()).or_insert(i);
        }
        if t.lower == "from" && alias.is_empty() && i + 2 < toks.len() {
            let mut j = i + 1;
            while j + 2 < toks.len() && toks[j + 1].text == "." {
                j += 2;
            }
            let mut k = j + 1;
            if k < toks.len() && toks[k].is("as") {
                k += 1;
            }
            if k < toks.len() && matches!(toks[k].kind, Kind::Word | Kind::Ident) && !clause_word(&toks[k].lower) {
                alias = toks[k].lower.clone();
            }
        }
    }
    if let Some(c) = cut {
        toks.truncate(c);
    }
    if toks.is_empty() {
        return Err("empty reply".into());
    }
    let end = |start: usize, stops: &[&str]| -> usize {
        let mut e = toks.len();
        for s in stops {
            if let Some(&p) = idx.get(*s) {
                if p > start && p < e {
                    e = p;
                }
            }
        }
        e
    };
    let clause = |from: usize, to: usize| -> String {
        if from >= to {
            return String::new();
        }
        let part = &toks[from..to];
        let (start, stop) = (part[0].start, part[part.len() - 1].end);
        let mut b = String::new();
        let mut pos = start;
        if !alias.is_empty() {
            let mut i = 0;
            while i + 1 < part.len() {
                let t = &part[i];
                if matches!(t.kind, Kind::Word | Kind::Ident) && t.lower == alias && part[i + 1].text == "." {
                    b.push_str(&sql[pos..t.start]);
                    pos = part[i + 1].end;
                    i += 1;
                }
                i += 1;
            }
        }
        b.push_str(&sql[pos..stop]);
        b.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let has_select = idx.contains_key("select");
    let mut where_ = String::new();
    if !has_select {
        let start = if toks[0].is("where") { 1 } else { 0 };
        let e = end(start, &["order", "limit", "group", "having"]);
        let looks = toks[..e].iter().any(|t| {
            (t.kind == Kind::Punct && t.text.contains(['=', '<', '>', '!', '~']))
                || (t.kind == Kind::Word && matches!(t.lower.as_str(), "like" | "ilike" | "in" | "is" | "between" | "exists" | "glob" | "regexp" | "rlike" | "match"))
        });
        if start == 0 && !looks {
            return Err(format!("the model did not return a filter: {}", truncate_text(&sql, 200)));
        }
        where_ = clause(start, e);
    } else if let Some(&w) = idx.get("where") {
        let e = end(w, &["group", "having", "order", "limit", "offset", "fetch", "union", "window", "for"]);
        where_ = clause(w + 1, e);
    }
    let mut order_by = String::new();
    if let Some(&o) = idx.get("order") {
        if toks.get(o + 1).is_some_and(|t| t.is("by")) {
            let e = end(o, &["limit", "offset", "fetch", "union", "for"]);
            order_by = clause(o + 2, e);
        }
    }
    if where_.is_empty() && order_by.is_empty() {
        return Err("the model returned no filter".into());
    }
    Ok((where_, order_by))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, fk: Option<&str>) -> Column {
        Column {
            name: name.into(),
            type_name: "int".into(),
            pk: name == "entity_id",
            fk: fk.map(|t| FkRef { table: t.into(), column: "entity_id".into(), ..Default::default() }),
            ..Default::default()
        }
    }

    #[test]
    fn picks_tables() {
        let mut tables = vec![];
        for i in 0..40 {
            tables.push(TableInfo { name: format!("filler_{i}"), kind: TableKind::Table, comment: String::new(), rows: 10, columns: vec![col("id", None)] });
        }
        tables.push(TableInfo {
            name: "sales_order".into(),
            kind: TableKind::Table,
            comment: String::new(),
            rows: 2000,
            columns: vec![col("entity_id", None), col("customer_id", Some("customer_entity"))],
        });
        tables.push(TableInfo { name: "customer_entity".into(), kind: TableKind::Table, comment: String::new(), rows: 600, columns: vec![col("entity_id", None)] });
        tables.push(TableInfo {
            name: "sales_order_item".into(),
            kind: TableKind::Table,
            comment: String::new(),
            rows: 4900,
            columns: vec![col("item_id", None), col("order_id", Some("sales_order"))],
        });
        let picked = pick_tables("how many orders per customer", "", "", &tables, &PickOptions::small());
        let names: Vec<&str> = picked.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names[0], "sales_order");
        assert!(names.contains(&"customer_entity"));
        assert!(names.contains(&"sales_order_item"));
        let (text, _) = schema_text(&picked, "", &PickOptions::small());
        assert!(text.contains("customer_id int -> customer_entity.entity_id"));
    }

    #[test]
    fn extractors() {
        assert_eq!(extract_sql("Here:\n```sql\nSELECT 1\n```\nDone"), "SELECT 1");
        assert_eq!(extract_sql("<think>x</think>select 2"), "select 2");
        assert_eq!(prose_of("There are 5.\n```sql\nSELECT 1\n```"), "There are 5.");
        assert_eq!(parse_need_tables("NEED_TABLES: eav_attribute, catalog_product_entity_*"), vec!["eav_attribute", "catalog_product_entity_"]);
        assert_eq!(parse_explore("EXPLORE: SELECT DISTINCT status FROM sales_order LIMIT 20"), vec!["SELECT DISTINCT status FROM sales_order LIMIT 20"]);
        assert_eq!(extract_title("Title: \"paid orders per month.\""), "Paid orders per month");
        let (w, o) = extract_filter(Driver::Mysql, "```sql\nSELECT * FROM sales_order so WHERE so.status = 'x' ORDER BY so.created_at DESC\n```").unwrap();
        assert_eq!(w, "status = 'x'");
        assert_eq!(o, "created_at DESC");
        assert!(extract_filter(Driver::Mysql, "SELECT * FROM a JOIN b ON 1=1 WHERE x=1").is_err());
        assert_eq!(stem("categories"), "category");
        assert!(referenced_tables("select * from `shop`.`orders` o join items i on 1").contains("orders"));
    }
}
