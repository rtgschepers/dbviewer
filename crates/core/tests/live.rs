//! Live tests against the local test databases (testdata/README.md). Each test skips itself when
//! its database is unavailable. Nothing here writes outside temp tables / temp copies, and the app
//! state lives in a temp dir.
use dbviewer_core::*;
use std::path::PathBuf;
use std::sync::Arc;

const MYSQL_SOCK: &str = "/opt/workbench/data/run/mysqld/mysql84.sock";

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dbv-live-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn core(tag: &str) -> Arc<Core> {
    Core::open_in(tmpdir(tag)).unwrap()
}

fn project(c: &Core) -> String {
    c.projects().unwrap()[0].id.clone()
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sqlite_conn(c: &Core, read_only: bool) -> Option<ConnectionConfig> {
    let src = repo().join("testdata/dummy.sqlite");
    if !src.exists() {
        return None;
    }
    let dst = tmpdir("sqlite").join("dummy.sqlite");
    std::fs::copy(&src, &dst).unwrap();
    Some(
        c.save_connection(ConnectionConfig {
            project_id: project(c),
            driver: Driver::Sqlite,
            file_path: dst.to_string_lossy().into_owned(),
            read_only,
            ..Default::default()
        })
        .unwrap(),
    )
}

fn reachable(addr: &str) -> bool {
    std::net::TcpStream::connect_timeout(&addr.parse().unwrap(), std::time::Duration::from_millis(300)).is_ok()
}

/// The local MySQL socket, or a throw-away test container on 127.0.0.1:33099.
fn mysql_conn(c: &Core, db: &str, read_only: bool) -> Option<ConnectionConfig> {
    let (socket, host, port) = if std::path::Path::new(MYSQL_SOCK).exists() {
        (MYSQL_SOCK.to_string(), String::new(), 0)
    } else if reachable("127.0.0.1:33099") {
        (String::new(), "127.0.0.1".to_string(), 33099)
    } else {
        return None;
    };
    let cfg = c
        .save_connection(ConnectionConfig {
            project_id: project(c),
            driver: Driver::Mysql,
            socket,
            host,
            port,
            user: "root".into(),
            database: db.into(),
            read_only,
            ..Default::default()
        })
        .unwrap();
    if let Err(e) = c.connect(&cfg.id, None) { eprintln!("skip: {e}"); return None; }
    Some(cfg)
}

/// The dbviewer-pg container (55432), or a throw-away test container on 55499.
fn pg_conn(c: &Core) -> Option<ConnectionConfig> {
    let port = if reachable("127.0.0.1:55432") {
        55432
    } else if reachable("127.0.0.1:55499") {
        55499
    } else {
        return None;
    };
    let cfg = c
        .save_connection(ConnectionConfig {
            project_id: project(c),
            driver: Driver::Postgres,
            host: "127.0.0.1".into(),
            port,
            user: "postgres".into(),
            password: Some("dbviewer".into()),
            database: "dbviewer_dummy".into(),
            ssl_mode: "disable".into(),
            ..Default::default()
        })
        .unwrap();
    if let Err(e) = c.connect(&cfg.id, None) { eprintln!("skip: {e}"); return None; }
    Some(cfg)
}

fn q(c: &Core, conn: &str, sql: &str) -> Vec<QueryResult> {
    c.run_query(&QueryRequest { conn_id: conn.into(), sql: sql.into(), ..Default::default() }).unwrap()
}

/// Shared checks for every engine on the dummy schema.
fn exercise(c: &Core, conn: &str) {
    let st = c.connection_status(conn);
    assert!(st.connected, "{st:?}");
    assert!(!c.schemas(conn).unwrap().is_empty());
    let tables = c.tables(conn, "", false).unwrap();
    assert!(tables.iter().any(|t| t.name == "sales_order"));
    let cols = c.columns(conn, "", "sales_order").unwrap();
    assert!(cols.iter().any(|c| c.pk));
    let s = c.table_structure(conn, "", "sales_order").unwrap();
    assert!(!s.ddl.is_empty() && !s.ddl.starts_with("--"), "{}", s.ddl);
    assert!(!s.foreign_keys.is_empty());
    assert!(!s.indexes.is_empty());
    let cp = c.table_structure(conn, "", "customer_entity").unwrap();
    assert!(!cp.referenced_by.is_empty());

    let mut req = PageRequest { conn_id: conn.into(), table: "sales_order".into(), limit: 50, count_total: true, ..Default::default() };
    let page = c.fetch_page(&req).unwrap();
    assert_eq!(page.rows.len(), 50);
    assert!(page.has_more);
    assert_eq!(page.total, 2000);
    assert!(page.source.is_some());
    req.column_filters = vec![ColumnFilter { column: "customer_note".into(), op: FilterOp::Contains, value: "\\".into(), ..Default::default() }];
    let n = c.count_rows(&req).unwrap();
    assert!(n > 0, "backslash filter");
    req.column_filters = vec![ColumnFilter { column: "entity_id".into(), op: FilterOp::In, values: vec!["1".into(), "2".into()], ..Default::default() }];
    let p2 = c.fetch_page(&req).unwrap();
    assert_eq!(p2.rows.len(), 2);
    let pkname = cols.iter().find(|c| c.pk).unwrap().name.clone();
    let mut pk = std::collections::BTreeMap::new();
    pk.insert(pkname, p2.rows[0][0].clone());
    let v = c.cell_value(&CellRequest { conn_id: conn.into(), table: "sales_order".into(), pk, column: "customer_note".into(), ..Default::default() }).unwrap();
    assert!(!matches!(v, Value::LongText { .. }));

    let r = q(c, conn, "select count(*) as n from sales_order; select 1 as a, 'x' as b");
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].rows[0][0], Value::Int { v: 2000 });
    assert_eq!(r[1].columns[1].name, "b");
    let r = q(c, conn, "select * from no_such_table; select 1");
    assert_eq!(r.len(), 1);
    assert!(!r[0].error.is_empty());
    let r = c.run_query(&QueryRequest { conn_id: conn.into(), sql: "select * from sales_order".into(), max_rows: 10, ..Default::default() }).unwrap();
    assert_eq!(r[0].rows.len(), 10);
    assert!(r[0].has_more);
    let ex = c.explain(&QueryRequest { conn_id: conn.into(), sql: "select * from sales_order where entity_id = 5".into(), ..Default::default() }).unwrap();
    assert!(!ex.rows.is_empty());
    assert!(!c.history(conn, "", 10).unwrap().is_empty());

    let idx = c.schema_index(conn, "", false).unwrap();
    assert!(idx.tables.len() > 10);
    let hits = c.search_objects(&project(c), "sales_order grand", 20).unwrap();
    assert!(hits.iter().any(|h| h.kind == SearchHitKind::Column), "{hits:?}");

    let mut prog = 0;
    let found = c
        .find_in_database(
            &FindRequest { conn_id: conn.into(), term: "@".into(), tables: vec!["sales_order_grid".into(), "store".into()], ..Default::default() },
            &mut |_| prog += 1,
        )
        .unwrap();
    assert_eq!(prog, 2);
    assert!(!found.is_empty());
}

#[test]
fn sqlite_live() {
    let c = core("sqlite");
    let Some(cfg) = sqlite_conn(&c, false) else { return };
    c.connect(&cfg.id, None).unwrap();
    exercise(&c, &cfg.id);
    // a session keeps state between runs
    let sess = QueryRequest { conn_id: cfg.id.clone(), session_id: "s1".into(), ..Default::default() };
    c.run_query(&QueryRequest { sql: "create temp table tt(a int); insert into tt values (1),(2)".into(), ..sess.clone() }).unwrap();
    let r = c.run_query(&QueryRequest { sql: "select count(*) from tt".into(), ..sess.clone() }).unwrap();
    assert_eq!(r[0].rows[0][0], Value::Int { v: 2 });
    c.close_session("s1");
}

#[test]
fn sqlite_read_only() {
    let c = core("sqlite-ro");
    let Some(cfg) = sqlite_conn(&c, true) else { return };
    let e = c.run_query(&QueryRequest { conn_id: cfg.id.clone(), sql: "delete from store".into(), ..Default::default() }).unwrap_err();
    assert_eq!(e.code, ErrorCode::ReadOnly);
    let e = c
        .fetch_page(&PageRequest { conn_id: cfg.id.clone(), table: "store".into(), where_clause: "1=1; drop table store".into(), ..Default::default() })
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ReadOnly);
    assert_eq!(q(&c, &cfg.id, "select count(*) from store")[0].rows[0][0], Value::Int { v: 4 });
}

#[test]
fn mysql_live() {
    let c = core("mysql");
    let Some(cfg) = mysql_conn(&c, "dbviewer_dummy", false) else { return };
    exercise(&c, &cfg.id);
    // cancel a running query
    let c2 = c.clone();
    let id = cfg.id.clone();
    let h = std::thread::spawn(move || {
        c2.run_query(&QueryRequest { conn_id: id, query_id: "q-sleep".into(), sql: "select sleep(10)".into(), ..Default::default() }).unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(c.cancel_query("q-sleep"));
    let r = h.join().unwrap();
    assert!(r[0].error.starts_with("canceled"), "{:?}", r[0]);
    // session: USE carries over
    let sess = QueryRequest { conn_id: cfg.id.clone(), session_id: "s".into(), ..Default::default() };
    c.run_query(&QueryRequest { sql: "set @x = 41".into(), ..sess.clone() }).unwrap();
    let r = c.run_query(&QueryRequest { sql: "select @x + 1".into(), ..sess.clone() }).unwrap();
    assert_eq!(r[0].rows[0][0], Value::Int { v: 42 });
    c.close_session("s");
}

#[test]
fn mysql_read_only_session() {
    let c = core("mysql-ro");
    let Some(cfg) = mysql_conn(&c, "dbviewer_dummy_ro", true) else { return };
    let e = c.run_query(&QueryRequest { conn_id: cfg.id.clone(), sql: "update store set name = 'x'".into(), ..Default::default() }).unwrap_err();
    assert_eq!(e.code, ErrorCode::ReadOnly);
    // the session itself is read-only too
    let r = q(&c, &cfg.id, "select @@session.transaction_read_only");
    assert_eq!(r[0].rows[0][0], Value::Int { v: 1 });
}

#[test]
fn postgres_live() {
    let c = core("pg");
    let Some(cfg) = pg_conn(&c) else { return };
    exercise(&c, &cfg.id);
    let r = q(&c, &cfg.id, "select 1.50::numeric, now()::date, '{1,2}'::int[], interval '1 day 2 hours', 'a'::text, true, 0.1::float4, null::int");
    assert!(r[0].error.is_empty(), "{}", r[0].error);
    assert_eq!(r[0].rows[0][0], Value::text("1.50"));
    assert_eq!(r[0].rows[0][2], Value::text("{1,2}"));
    assert_eq!(r[0].rows[0][3], Value::text("1 day 02:00:00"));
    assert_eq!(r[0].rows[0][5], Value::Bool { v: true });
    assert_eq!(r[0].rows[0][6], Value::Float { v: 0.1 });
}

#[test]
fn password_required_for_ask_mode() {
    let c = core("ask");
    let Some(cfg) = sqlite_conn(&c, false) else { return };
    let mut cfg = cfg;
    cfg.driver = Driver::Mysql;
    cfg.password_mode = PasswordMode::Ask;
    cfg.socket = MYSQL_SOCK.into();
    let cfg = c.save_connection(cfg).unwrap();
    let e = c.connect(&cfg.id, None).unwrap_err();
    assert_eq!(e.code, ErrorCode::PasswordRequired, "{}", e.message);
    let e = c.tables(&cfg.id, "", false).unwrap_err();
    assert_eq!(e.code, ErrorCode::PasswordRequired, "{}", e.message);
}

/// Staged changes, copy as SQL, export and structure changes on a table the test creates and drops.
fn changes_roundtrip(c: &Core, conn: &str, d: Driver) {
    let t = format!("dbv_core_test_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let ddl = match d {
        Driver::Postgres => format!("create table {t} (id serial primary key, name text not null, amount numeric(10,2), flag boolean, data bytea)"),
        Driver::Mysql => format!("create table {t} (id int auto_increment primary key, name varchar(50) not null, amount decimal(10,2), flag tinyint(1), data blob)"),
        Driver::Sqlite => format!("create table {t} (id integer primary key, name text not null, amount numeric, flag boolean, data blob)"),
    };
    let r = q(c, conn, &ddl);
    assert!(r[0].error.is_empty(), "{}", r[0].error);
    c.tables(conn, "", true).unwrap();
    let mut cs = ChangeSet { conn_id: conn.into(), table: t.clone(), ..Default::default() };
    for (n, a) in [("a", "1.50"), ("b'q", "2")] {
        let mut v = std::collections::BTreeMap::new();
        v.insert("name".to_string(), Value::text(n));
        v.insert("amount".to_string(), Value::text(a));
        v.insert("flag".to_string(), Value::Bool { v: true });
        v.insert("data".to_string(), Value::Binary { bytes: vec![1, 2, 255], size: 3, truncated: false });
        cs.inserts.push(RowInsert { values: v });
    }
    let prev = c.preview_changes(&cs).unwrap();
    assert!(prev[1].contains("'b''q'"), "{prev:?}");
    let res = c.apply_changes(&cs).unwrap();
    assert!(res.ok, "{}", res.error);
    let page = c.fetch_page(&PageRequest { conn_id: conn.into(), table: t.clone(), ..Default::default() }).unwrap();
    assert_eq!(page.rows.len(), 2);
    assert_eq!(page.rows[0][3], Value::Bool { v: true });
    assert!(matches!(&page.rows[0][4], Value::Binary { bytes, .. } if bytes == &vec![1, 2, 255]));
    let id0 = page.rows[0][0].clone();
    let mut pk = std::collections::BTreeMap::new();
    pk.insert("id".to_string(), id0.clone());
    let mut set = std::collections::BTreeMap::new();
    set.insert("name".to_string(), Value::text("renamed"));
    let mut pk2 = std::collections::BTreeMap::new();
    pk2.insert("id".to_string(), page.rows[1][0].clone());
    let cs2 = ChangeSet {
        conn_id: conn.into(),
        table: t.clone(),
        updates: vec![RowUpdate { pk: pk.clone(), set }],
        deletes: vec![RowDelete { pk: pk2.clone() }],
        ..Default::default()
    };
    let res = c.apply_changes(&cs2).unwrap();
    assert!(res.ok, "{}", res.error);
    assert_eq!(res.statements.len(), 2);
    assert!(res.statements[0].starts_with("DELETE"));
    // deleting the same row again matches nothing: rolled back with an error
    let res = c.apply_changes(&ChangeSet { conn_id: conn.into(), table: t.clone(), deletes: vec![RowDelete { pk: pk2 }], ..Default::default() }).unwrap();
    assert!(!res.ok && res.failed_index == Some(0));

    let sql = c
        .copy_as_sql(&CopySqlRequest {
            conn_id: conn.into(),
            table: t.clone(),
            kind: "update".into(),
            columns: vec!["id".into(), "name".into()],
            rows: vec![vec![id0.clone(), Value::text("x")]],
            ..Default::default()
        })
        .unwrap();
    assert!(sql.starts_with("UPDATE") && sql.contains("WHERE"), "{sql}");

    let dir = std::env::temp_dir().join(format!("dbv-export-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for f in ExportFormat::ALL {
        let path = dir.join(format!("out.{}", f.extension()));
        let r = c
            .export(&ExportRequest {
                conn_id: conn.into(),
                page: Some(PageRequest { conn_id: conn.into(), table: t.clone(), ..Default::default() }),
                format: f,
                path: path.to_string_lossy().into_owned(),
                include_header: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r.rows, 1);
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("renamed"), "{f:?}: {body}");
    }
    let r = c
        .export(&ExportRequest {
            conn_id: conn.into(),
            sql: format!("select name from {t}"),
            format: ExportFormat::Json,
            path: dir.join("q.json").to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r.rows, 1);

    let ch = StructureChange {
        conn_id: conn.into(),
        table: t.clone(),
        add_columns: vec![ColumnDef { name: "note".into(), type_name: "varchar(20)".into(), nullable: true, ..Default::default() }],
        ..Default::default()
    };
    assert_eq!(c.preview_structure_changes(&ch).unwrap().len(), 1);
    let r = c.apply_structure_changes(&ch).unwrap();
    assert!(r.ok, "{}", r.error);
    assert!(c.columns(conn, "", &t).unwrap().iter().any(|c| c.name == "note"));
    q(c, conn, &format!("drop table {t}"));
}

#[test]
fn changes_sqlite() {
    let c = core("ch-sqlite");
    let Some(cfg) = sqlite_conn(&c, false) else { return };
    changes_roundtrip(&c, &cfg.id, Driver::Sqlite);
}

#[test]
fn changes_mysql() {
    let c = core("ch-mysql");
    let Some(cfg) = mysql_conn(&c, "dbviewer_dummy", false) else { return };
    changes_roundtrip(&c, &cfg.id, Driver::Mysql);
}

#[test]
fn changes_postgres() {
    let c = core("ch-pg");
    let Some(cfg) = pg_conn(&c) else { return };
    changes_roundtrip(&c, &cfg.id, Driver::Postgres);
}

/// Real AI round trips (Claude haiku). Opt-in: DBV_AI_LIVE=1 (costs tokens).
#[test]
fn ai_live() {
    if std::env::var("DBV_AI_LIVE").is_err() {
        return;
    }
    let c = core("ai");
    let Some(cfg) = sqlite_conn(&c, true) else { return };
    let provs = c.ai_providers(false);
    assert!(provs.iter().any(|p| p.provider == AiProvider::Claude && p.available), "{provs:?}");
    let mut events = vec![];
    let ans = c
        .ai_run(
            &AiRequest {
                request_id: "r1".into(),
                conn_id: cfg.id.clone(),
                provider: AiProvider::Claude,
                model: "haiku".into(),
                task: AiTask::Ask,
                prompt: "how many orders does each store have? use the store name".into(),
                allow_explore: true,
                ..Default::default()
            },
            &mut |e| events.push(e),
        )
        .unwrap();
    eprintln!("ASK: {ans:?}\nEVENTS: {}", events.len());
    assert!(ans.sql.to_lowercase().contains("sales_order"), "{ans:?}");
    assert!(!ans.writes);
    assert!(events.iter().any(|e| matches!(e, AiEvent::Text { .. })));
    let r = q(&c, &cfg.id, &ans.sql);
    assert!(r[0].error.is_empty(), "{}", r[0].error);
    let f = c
        .ai_run(
            &AiRequest {
                conn_id: cfg.id.clone(),
                provider: AiProvider::Claude,
                model: "haiku".into(),
                task: AiTask::Filter,
                table: "sales_order".into(),
                prompt: "canceled orders, newest first".into(),
                ..Default::default()
            },
            &mut |_| {},
        )
        .unwrap();
    eprintln!("FILTER: {f:?}");
    assert!(f.sql.contains("cancel"), "{f:?}");
    let n = c
        .ai_run(&AiRequest { conn_id: cfg.id.clone(), provider: AiProvider::Claude, model: "haiku".into(), task: AiTask::Name, sql: ans.sql.clone(), ..Default::default() }, &mut |_| {})
        .unwrap();
    eprintln!("NAME: {}", n.text);
    assert!(!n.text.is_empty());
}

/// Exploration round trip and the Antigravity CLI. Opt-in: DBV_AI_LIVE=1.
#[test]
fn ai_live_explore() {
    if std::env::var("DBV_AI_LIVE").is_err() {
        return;
    }
    let c = core("ai2");
    let Some(cfg) = sqlite_conn(&c, false) else { return };
    let mut events = vec![];
    let ans = c
        .ai_run(
            &AiRequest {
                conn_id: cfg.id.clone(),
                provider: AiProvider::Claude,
                model: "haiku".into(),
                task: AiTask::Ask,
                prompt: "Before answering, use EXPLORE to check how customer_entity.email values look. Then: how many customers use a gmail address?".into(),
                allow_explore: true,
                ..Default::default()
            },
            &mut |e| events.push(e),
        )
        .unwrap();
    eprintln!("EXPLORE ASK: {ans:?}");
    assert!(events.iter().any(|e| matches!(e, AiEvent::Explored { .. })), "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, AiEvent::Text { delta } if delta.contains("EXPLORE"))));
    let agy = c.ai_providers(false).into_iter().find(|p| p.provider == AiProvider::Antigravity).unwrap();
    if agy.available {
        let n = c
            .ai_run(&AiRequest { conn_id: cfg.id.clone(), provider: AiProvider::Antigravity, task: AiTask::Name, sql: "select * from sales_order where status = 'canceled'".into(), ..Default::default() }, &mut |_| {})
            .unwrap();
        eprintln!("AGY NAME: {} ({:?})", n.text, agy.models);
    }
}

#[test]
fn ssh_failure_is_reported() {
    let c = core("ssh");
    let cfg = c
        .save_connection(ConnectionConfig {
            project_id: project(&c),
            driver: Driver::Mysql,
            host: "127.0.0.1".into(),
            user: "root".into(),
            ssh: SshTunnel { enabled: true, host: "dbv-no-such-host.invalid".into(), ..Default::default() },
            ..Default::default()
        })
        .unwrap();
    let e = c.connect(&cfg.id, None).unwrap_err();
    assert_eq!(e.code, ErrorCode::Ssh, "{e}");
    assert!(e.message.contains("dbv-no-such-host"), "{e}");
    assert!(!c.connection_status(&cfg.id).error.is_empty());
}

// ---------------------------------------------------------------------------
// Bug hunt regressions

fn no_debug_leak(msg: &str) {
    for bad in ["Error {", "Error{", "(os error", "DriverError", "IoError", "MySqlError", "kind:"] {
        assert!(!msg.contains(bad), "debug format leaked: {msg}");
    }
}

#[test]
fn errors_are_human() {
    let c = core("errs");
    // closed port: mysql and postgres
    for (driver, port) in [(Driver::Mysql, 1u16), (Driver::Postgres, 1u16)] {
        let cfg = c
            .save_connection(ConnectionConfig {
                project_id: project(&c),
                driver,
                host: "127.0.0.1".into(),
                port,
                user: "x".into(),
                database: "x".into(),
                ssl_mode: "disable".into(),
                ..Default::default()
            })
            .unwrap();
        let e = c.connect(&cfg.id, None).unwrap_err();
        no_debug_leak(&e.message);
        assert!(e.message.to_lowercase().contains("refused") || e.message.to_lowercase().contains("connect"), "{e}");
    }
    let e = c
        .test_connection(&ConnectionConfig { driver: Driver::Sqlite, file_path: "/nonexistent/x.db".into(), project_id: project(&c), ..Default::default() })
        .unwrap_err();
    no_debug_leak(&e.message);
    if let Some(cfg) = mysql_conn(&c, "dbviewer_dummy", false) {
        let r = q(&c, &cfg.id, "select * from no_such_table");
        assert!(r[0].error.contains("MySQL error 1146"), "{}", r[0].error);
        no_debug_leak(&r[0].error);
        let e = c.fetch_page(&PageRequest { conn_id: cfg.id.clone(), table: "store".into(), where_clause: "nope = 1".into(), ..Default::default() }).unwrap_err();
        no_debug_leak(&e.message);
    }
    if let Some(cfg) = pg_conn(&c) {
        let r = q(&c, &cfg.id, "select * from no_such_table");
        assert!(r[0].error.contains("does not exist"), "{}", r[0].error);
        no_debug_leak(&r[0].error);
    }
    if let Some(cfg) = sqlite_conn(&c, false) {
        let r = q(&c, &cfg.id, "select * from no_such_table");
        assert!(r[0].error.contains("no such table"), "{}", r[0].error);
        no_debug_leak(&r[0].error);
    }
}

/// An idle pooled connection killed on the server (like after sleep) is replaced transparently.
#[test]
fn mysql_stale_connection_retry() {
    let c = core("stale-my");
    let Some(cfg) = mysql_conn(&c, "dbviewer_dummy", false) else { return };
    let id = cfg.id.clone();
    // a session connection that stays checked out, used to kill the idle one
    let killer = QueryRequest { conn_id: id.clone(), session_id: "killer".into(), ..Default::default() };
    c.run_query(&QueryRequest { sql: "select 1".into(), ..killer.clone() }).unwrap();
    let victim = q(&c, &id, "select connection_id()")[0].rows[0][0].clone();
    let Value::Int { v: victim } = victim else { panic!("{victim:?}") };
    let r = c.run_query(&QueryRequest { sql: format!("kill {victim}"), ..killer.clone() }).unwrap();
    assert!(r[0].error.is_empty(), "{}", r[0].error);
    std::thread::sleep(std::time::Duration::from_millis(200));
    let page = c.fetch_page(&PageRequest { conn_id: id.clone(), table: "store".into(), ..Default::default() }).unwrap();
    assert_eq!(page.rows.len(), 4);
    // the same for a console read
    let victim = q(&c, &id, "select connection_id()")[0].rows[0][0].clone();
    let Value::Int { v: victim } = victim else { panic!() };
    c.run_query(&QueryRequest { sql: format!("kill {victim}"), ..killer.clone() }).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let r = q(&c, &id, "select count(*) from store");
    assert!(r[0].error.is_empty(), "{}", r[0].error);
    assert_eq!(r[0].rows[0][0], Value::Int { v: 4 });
    c.close_session("killer");
}

#[test]
fn postgres_stale_connection_retry() {
    let c = core("stale-pg");
    let Some(cfg) = pg_conn(&c) else { return };
    let id = cfg.id.clone();
    let killer = QueryRequest { conn_id: id.clone(), session_id: "killer".into(), ..Default::default() };
    c.run_query(&QueryRequest { sql: "select 1".into(), ..killer.clone() }).unwrap();
    let Value::Int { v: pid } = q(&c, &id, "select pg_backend_pid()")[0].rows[0][0].clone() else { panic!() };
    let r = c.run_query(&QueryRequest { sql: format!("select pg_terminate_backend({pid})"), ..killer.clone() }).unwrap();
    assert!(r[0].error.is_empty(), "{}", r[0].error);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let page = c.fetch_page(&PageRequest { conn_id: id.clone(), table: "store".into(), ..Default::default() }).unwrap();
    assert_eq!(page.rows.len(), 4);
    c.close_session("killer");
}

#[test]
fn mysql_value_edge_cases() {
    let c = core("dec-my");
    let Some(cfg) = mysql_conn(&c, "dbviewer_dummy", false) else { return };
    let id = cfg.id.clone();
    let t = format!("dbv_core_dec_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let s = QueryRequest { conn_id: id.clone(), session_id: "dec".into(), ..Default::default() };
    let r = c
        .run_query(&QueryRequest {
            sql: format!(
                "set session sql_mode = '';
create table {t} (id int primary key, ub bigint unsigned, d decimal(20,4), b1 bit(1), b8 bit(8), j json, zd date, zdt datetime(3), tm time(2), e enum('a','b'), st set('x','y'), bl blob, f float, tf tinyint(1));
insert into {t} values (1, 18446744073709551615, 12345.6789, b'1', b'10100101', '{{\"a\": [1, 2]}}', '0000-00-00', '0000-00-00 00:00:00', '100:00:00.25', 'b', 'x,y', x'00ff10', 0.1, 1)"
            ),
            ..s.clone()
        })
        .unwrap();
    assert!(r.iter().all(|r| r.error.is_empty()), "{:?}", r.iter().map(|r| &r.error).collect::<Vec<_>>());
    c.tables(&id, "", true).unwrap();
    let check = |row: &Vec<Value>, path: &str| {
        assert_eq!(row[1], Value::text("18446744073709551615"), "{path} ub");
        assert_eq!(row[2], Value::text("12345.6789"), "{path} decimal");
        assert_eq!(row[6], Value::text("0000-00-00"), "{path} zero date");
        assert_eq!(row[7], Value::text("0000-00-00 00:00:00.000"), "{path} zero datetime");
        assert_eq!(row[8], Value::text("100:00:00.25"), "{path} time");
        assert_eq!(row[9], Value::text("b"), "{path} enum");
        assert_eq!(row[10], Value::text("x,y"), "{path} set");
        assert!(matches!(&row[11], Value::Binary { bytes, .. } if bytes == &vec![0, 255, 16]), "{path} blob {:?}", row[11]);
        assert_eq!(row[12], Value::Float { v: 0.1 }, "{path} float");
        assert!(matches!(&row[5], Value::Text { v } if v.contains("\"a\"")), "{path} json {:?}", row[5]);
        assert!(matches!(&row[4], Value::Binary { bytes, .. } if bytes == &vec![0xa5]), "{path} bit(8) {:?}", row[4]);
    };
    // text protocol (no params) and binary protocol (a bound filter)
    let page = c.fetch_page(&PageRequest { conn_id: id.clone(), table: t.clone(), ..Default::default() }).unwrap();
    check(&page.rows[0], "text");
    assert_eq!(page.rows[0][3], Value::Bool { v: true }, "bit(1) as bool");
    assert_eq!(page.rows[0][13], Value::Bool { v: true });
    let page = c
        .fetch_page(&PageRequest {
            conn_id: id.clone(),
            table: t.clone(),
            column_filters: vec![ColumnFilter { column: "id".into(), op: FilterOp::Eq, value: "1".into(), ..Default::default() }],
            ..Default::default()
        })
        .unwrap();
    check(&page.rows[0], "binary");
    let r = c.run_query(&QueryRequest { sql: format!("select * from {t}"), ..s.clone() }).unwrap();
    check(&r[0].rows[0], "console");
    assert_eq!(r[0].rows[0][3], Value::Bool { v: true }, "console bit(1)");
    c.run_query(&QueryRequest { sql: format!("drop table {t}"), ..s.clone() }).unwrap();
    c.close_session("dec");
}

#[test]
fn postgres_value_edge_cases() {
    let c = core("dec-pg");
    let Some(cfg) = pg_conn(&c) else { return };
    let r = q(
        &c,
        &cfg.id,
        r"select array['a b', null, 'c']::text[], '00000000-0000-0000-0000-000000000001'::uuid, interval '1 year 2 mons 3 days 04:05:06.5',
          'NaN'::numeric, -0.0005::numeric(10,4), '\xdeadbeef'::bytea, 'infinity'::timestamp, '10.0.0.0/8'::cidr, '192.168.1.5'::inet,
          B'101', '08:00:2b:01:02:03'::macaddr, '(1,2)'::point, int4range(1, 5), row(1, 'a b'), '{1,2}'::int[][], '{{1,2},{3,4}}'::int[],
          '<a/>'::xml, 'fat cat'::tsvector, 12345678901234567890::numeric, '2024-01-02'::date, '12:30:00'::time, 1.5::float8, 2::int2",
    );
    assert!(r[0].error.is_empty(), "{}", r[0].error);
    let row = &r[0].rows[0];
    assert_eq!(row[0], Value::text("{\"a b\",NULL,c}"));
    assert_eq!(row[1], Value::text("00000000-0000-0000-0000-000000000001"));
    assert_eq!(row[2], Value::text("1 year 2 mons 3 days 04:05:06.5"));
    assert_eq!(row[3], Value::text("NaN"));
    assert_eq!(row[4], Value::text("-0.0005"));
    assert!(matches!(&row[5], Value::Binary { bytes, .. } if bytes == &vec![0xde, 0xad, 0xbe, 0xef]));
    assert_eq!(row[6], Value::text("infinity"));
    assert_eq!(row[7], Value::text("10.0.0.0/8"));
    assert_eq!(row[8], Value::text("192.168.1.5"));
    assert_eq!(row[9], Value::text("101"));
    assert_eq!(row[10], Value::text("08:00:2b:01:02:03"));
    assert_eq!(row[11], Value::text("(1,2)"));
    assert_eq!(row[12], Value::text("[1,5)"));
    assert_eq!(row[13], Value::text("(1,\"a b\")"));
    assert_eq!(row[15], Value::text("{{1,2},{3,4}}"));
    assert_eq!(row[16], Value::text("<a/>"));
    assert!(matches!(&row[17], Value::Text { v } if v.contains("fat") || !v.is_empty()));
    assert_eq!(row[18], Value::text("12345678901234567890"));
    assert_eq!(row[19], Value::text("2024-01-02"));
    assert_eq!(row[20], Value::text("12:30:00"));
    assert_eq!(row[21], Value::Float { v: 1.5 });
    assert_eq!(row[22], Value::Int { v: 2 });
}

/// Identifiers with quotes, backticks, spaces and dots work everywhere.
fn odd_identifiers(c: &Core, conn: &str, d: Driver) {
    let t = "odd `t\"able. x";
    let col = "we\"ird `col";
    let qt = dbviewer_core::sqltext::quote_ident(d, t);
    let qc = dbviewer_core::sqltext::quote_ident(d, col);
    let r = q(c, conn, &format!("create table {qt} (id int primary key, {qc} varchar(20))"));
    assert!(r[0].error.is_empty(), "{}", r[0].error);
    c.tables(conn, "", true).unwrap();
    let mut v = std::collections::BTreeMap::new();
    v.insert("id".to_string(), Value::Int { v: 1 });
    v.insert(col.to_string(), Value::text("it's"));
    let res = c.apply_changes(&ChangeSet { conn_id: conn.into(), table: t.into(), inserts: vec![RowInsert { values: v }], ..Default::default() }).unwrap();
    assert!(res.ok, "{}", res.error);
    let page = c
        .fetch_page(&PageRequest {
            conn_id: conn.into(),
            table: t.into(),
            column_filters: vec![ColumnFilter { column: col.into(), op: FilterOp::Contains, value: "'".into(), ..Default::default() }],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0][1], Value::text("it's"));
    let s = c.table_structure(conn, "", t).unwrap();
    assert_eq!(s.columns.len(), 2);
    q(c, conn, &format!("drop table {qt}"));
}

#[test]
fn odd_identifiers_all_engines() {
    let c = core("odd");
    if let Some(cfg) = sqlite_conn(&c, false) {
        c.connect(&cfg.id, None).unwrap();
        odd_identifiers(&c, &cfg.id, Driver::Sqlite);
    }
    if let Some(cfg) = mysql_conn(&c, "dbviewer_dummy", false) {
        odd_identifiers(&c, &cfg.id, Driver::Mysql);
    }
    if let Some(cfg) = pg_conn(&c) {
        odd_identifiers(&c, &cfg.id, Driver::Postgres);
    }
}

/// Paging a table without a primary key is stable; table views and consoles run concurrently;
/// metadata of a ~270 table schema loads quickly.
#[test]
fn mysql_paging_concurrency_and_speed() {
    let c = core("conc");
    let Some(cfg) = mysql_conn(&c, "dbviewer_dummy", false) else { return };
    let id = cfg.id.clone();
    let start = std::time::Instant::now();
    let tables = c.tables(&id, "", true).unwrap();
    let idx = c.schema_index(&id, "", false).unwrap();
    assert!(tables.len() > 250 && idx.tables.len() == tables.len());
    assert!(start.elapsed() < std::time::Duration::from_secs(3), "metadata took {:?}", start.elapsed());
    // no primary key: pages do not overlap and cover every row
    let mut seen = 0;
    let mut offset = 0;
    loop {
        let p = c.fetch_page(&PageRequest { conn_id: id.clone(), table: "customer_visitor_log".into(), limit: 150, offset, ..Default::default() }).unwrap();
        assert!(p.source.is_none());
        seen += p.rows.len();
        offset += 150;
        if !p.has_more {
            break;
        }
    }
    assert_eq!(seen, 400);
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let c = c.clone();
            let id = id.clone();
            std::thread::spawn(move || {
                for _ in 0..5 {
                    if i % 2 == 0 {
                        let p = c.fetch_page(&PageRequest { conn_id: id.clone(), table: "sales_order".into(), limit: 100, ..Default::default() }).unwrap();
                        assert_eq!(p.rows.len(), 100);
                    } else {
                        let r = c
                            .run_query(&QueryRequest { conn_id: id.clone(), session_id: format!("s{i}"), sql: "select count(*) from sales_order_item".into(), ..Default::default() })
                            .unwrap();
                        assert!(r[0].error.is_empty(), "{}", r[0].error);
                    }
                }
                c.close_session(&format!("s{i}"));
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

/// Real SSH tunnel through a throwaway sshd container (opt-in: DBV_SSH_TEST_KEY = private key,
/// DBV_SSH_TEST_PORT = sshd port; the sshd reaches MySQL as `dbv-core-test-my:3306`).
#[test]
fn ssh_tunnel_live() {
    let (Ok(key), Ok(port)) = (std::env::var("DBV_SSH_TEST_KEY"), std::env::var("DBV_SSH_TEST_PORT")) else { return };
    let port: u16 = port.parse().unwrap();
    let dir = tmpdir("ssh-live");
    // SAFETY: tests in this binary that read this variable only run here
    unsafe { std::env::set_var("DBVIEWER_SSH_KNOWN_HOSTS", dir.join("known_hosts")) };
    let c = core("ssh-live");
    let mk = |db_port: u16, key: &str| {
        c.save_connection(ConnectionConfig {
            project_id: project(&c),
            driver: Driver::Mysql,
            host: "dbv-core-test-my".into(),
            port: db_port,
            user: "root".into(),
            database: "dbviewer_dummy".into(),
            ssh: SshTunnel { enabled: true, host: "127.0.0.1".into(), port, user: "root".into(), auth_method: "key".into(), key_path: key.into(), ..Default::default() },
            ..Default::default()
        })
        .unwrap()
    };
    let cfg = mk(3306, &key);
    let st = c.connect(&cfg.id, None).unwrap();
    assert!(st.connected);
    let page = c.fetch_page(&PageRequest { conn_id: cfg.id.clone(), table: "store".into(), ..Default::default() }).unwrap();
    assert_eq!(page.rows.len(), 4);
    // the tunnel dies (sleep, network change): the next call reconnects transparently
    let _ = std::process::Command::new("/usr/bin/pkill").args(["-f", "dbv-core-test-my:3306"]).status();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let page = c.fetch_page(&PageRequest { conn_id: cfg.id.clone(), table: "store".into(), ..Default::default() }).unwrap();
    assert_eq!(page.rows.len(), 4);
    // database not reachable behind the tunnel
    let bad = mk(3399, &key);
    let e = c.connect(&bad.id, None).unwrap_err();
    assert!(e.message.contains("not reachable from SSH host"), "{e}");
    // wrong key
    let other = dir.join("other_key");
    std::process::Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&other).status().unwrap();
    let wrong = mk(3306, &other.to_string_lossy());
    let e = c.connect(&wrong.id, None).unwrap_err();
    assert_eq!(e.code, ErrorCode::Ssh);
    assert!(e.message.contains("authentication"), "{e}");
    // nothing left running after shutdown
    c.shutdown();
    std::thread::sleep(std::time::Duration::from_millis(800));
    let out = std::process::Command::new("/usr/bin/pgrep").args(["-f", "dbv-core-test-my:3306"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty(), "tunnel processes left: {}", String::from_utf8_lossy(&out.stdout));
}


/// Magento "basic attributes" come from the EAV value tables (opt-in: DBV_AI_LIVE=1). The dummy
/// SQLite copy gets eav_attribute / eav_entity_type and the decimal / int / text value tables.
#[test]
fn ai_live_eav_basic_attributes() {
    if std::env::var("DBV_AI_LIVE").is_err() {
        return;
    }
    let c = core("ai-eav");
    let Some(cfg) = sqlite_conn(&c, false) else { return };
    let r = q(&c, &cfg.id, r#"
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
"#);
    assert!(r.iter().all(|r| r.error.is_empty()), "{:?}", r.iter().map(|r| &r.error).collect::<Vec<_>>());
    c.tables(&cfg.id, "", true).unwrap();
    let mut events = vec![];
    let ans = c
        .ai_run(
            &AiRequest {
                conn_id: cfg.id.clone(),
                provider: AiProvider::Claude,
                model: "haiku".into(),
                task: AiTask::Ask,
                prompt: "can you select 10 products with basic attributes".into(),
                ..Default::default()
            },
            &mut |e| events.push(e),
        )
        .unwrap();
    eprintln!("EAV ASK: {}\n{}\ntables: {:?}", ans.text, ans.sql, ans.tables_read);
    let sql = ans.sql.to_lowercase();
    assert!(sql.contains("catalog_product_entity_varchar") && sql.contains("catalog_product_entity_decimal"), "{sql}");
    assert!(sql.contains("73") && sql.contains("77"), "name / price attribute ids: {sql}");
    assert!(ans.tables_read.len() <= 14, "{:?}", ans.tables_read);
    let r = q(&c, &cfg.id, &ans.sql);
    assert!(r[0].error.is_empty(), "{}", r[0].error);
}

/// Transaction state reported by run_query on a console session (the Go build's txstate test).
fn tx_state(c: &Core, id: &str, d: Driver) {
    let t = format!("dbv_core_test_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let ddl = match d {
        Driver::Postgres => format!("create table {t} (id serial primary key, s text)"),
        Driver::Mysql => format!("create table {t} (id int auto_increment primary key, s varchar(20)) engine=InnoDB"),
        Driver::Sqlite => format!("create table {t} (id integer primary key, s text)"),
    };
    assert!(q(c, id, &ddl)[0].error.is_empty());
    let session = "tx-tab";
    let run = |sql: &str| c.run_query(&QueryRequest { conn_id: id.into(), sql: sql.into(), session_id: session.into(), ..Default::default() }).unwrap();
    let open = |sql: &str, want: bool| {
        let r = run(sql);
        let last = r.last().unwrap();
        assert_eq!(last.in_transaction, want, "{sql} (error {:?})", last.error);
    };
    let insert = format!("INSERT INTO {t} (s) VALUES ('x')");

    open("SELECT 1", false);
    open("BEGIN", true);
    open(&insert, true);
    open("COMMIT", false);
    open("BEGIN", true);
    open("ROLLBACK", false);
    let flags: Vec<bool> = run(&format!("BEGIN; {insert}; ROLLBACK")).iter().map(|r| r.in_transaction).collect();
    assert_eq!(flags, [true, true, false]);

    // a failed statement keeps the transaction open (Postgres: aborted, still needs ROLLBACK)
    open("BEGIN", true);
    let r = run("SELECT * FROM dbviewer_no_such_table");
    assert!(!r[0].error.is_empty() && r[0].in_transaction, "{:?}", r[0]);
    if d == Driver::Postgres {
        let r = run("SELECT 1");
        assert!(r[0].error.contains("aborted") && r[0].in_transaction, "{:?}", r[0]);
    }
    open("ROLLBACK", false);

    // closing the session rolls back; so does a disconnect
    open("BEGIN", true);
    c.close_session(session);
    open("SELECT 1", false);
    open("BEGIN", true);
    c.disconnect(id).unwrap();
    c.connect(id, None).unwrap();
    open("SELECT 1", false);
    // without a session id the conn is thrown away after the run
    assert!(!q(c, id, "BEGIN")[0].in_transaction);

    match d {
        Driver::Mysql => {
            // a canceled statement is stopped with KILL QUERY, so the session and its transaction stay
            let count = format!("SELECT COUNT(*) FROM {t}");
            let Value::Int { v: before } = run(&count)[0].rows[0][0] else { panic!() };
            open("BEGIN", true);
            open(&insert, true);
            let qid = "tx-cancel";
            std::thread::scope(|s| {
                let h = s.spawn(|| {
                    c.run_query(&QueryRequest { conn_id: id.into(), sql: "SELECT SLEEP(5)".into(), session_id: session.into(), query_id: qid.into(), ..Default::default() })
                        .unwrap()
                });
                std::thread::sleep(std::time::Duration::from_millis(500));
                assert!(c.cancel_query(qid));
                let r = h.join().unwrap();
                assert!(r[0].in_transaction, "{:?}", r[0]);
            });
            let r = run(&count);
            assert!(r[0].error.is_empty() && r[0].in_transaction, "{:?}", r[0]);
            assert_eq!(r[0].rows[0][0], Value::Int { v: before + 1 }, "the insert was rolled back");
            open("ROLLBACK", false);
            // a failing DDL statement commits implicitly before it fails
            open("BEGIN", true);
            open(&insert, true);
            let r = run(&format!("CREATE TABLE {t} (id int)"));
            assert!(!r[0].error.is_empty() && !r[0].in_transaction, "{:?}", r[0]);
            // autocommit off: the next statement opens a transaction
            open("SET autocommit = 0", false);
            open(&insert, true);
            open("COMMIT", false);
            // a result cut off at max rows ends without the OK packet that reports the implicit transaction
            open("SET SESSION cte_max_recursion_depth = 200000", false);
            open(&format!("CREATE TABLE {t}_big ENGINE=InnoDB AS WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 200000) SELECT i FROM n"), false);
            let r = run(&format!("SELECT * FROM {t}_big"));
            assert!(r[0].truncated && r[0].in_transaction, "{:?}", r[0].error);
            open("COMMIT", false);
            open("SET autocommit = 1", false);
            open("START TRANSACTION", true);
            open(&format!("LOCK TABLES {t} WRITE"), false);
            open("UNLOCK TABLES", false);
            q(c, id, &format!("DROP TABLE {t}_big"));
        }
        Driver::Postgres => {
            // DEALLOCATE discards the session conn, which rolls back
            open("BEGIN", true);
            open("DEALLOCATE ALL", false);
            open("SELECT 1", false);
        }
        Driver::Sqlite => {}
    }
    c.close_session(session);
    q(c, id, &format!("DROP TABLE {t}"));
}

#[test]
fn transaction_state_mysql() {
    let c = core("tx-mysql");
    let Some(cfg) = mysql_conn(&c, "dbviewer_dummy", false) else { return };
    tx_state(&c, &cfg.id, Driver::Mysql);
}

#[test]
fn transaction_state_postgres() {
    let c = core("tx-pg");
    let Some(cfg) = pg_conn(&c) else { return };
    tx_state(&c, &cfg.id, Driver::Postgres);
}
