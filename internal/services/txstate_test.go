package services

import (
	"database/sql"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"dbviewer/internal/model"
)

// Transaction state reported by RunQuery (QueryResult.InTransaction). Runs on a
// fresh SQLite file always; MySQL and Postgres only when their local servers answer.

type txEngine struct {
	name  string
	cfg   model.ConnectionConfig
	table string   // scratch table with columns (id, s)
	setup []string // run once on the pool before the tests
	drop  []string // cleanup
}

func txEngines(t *testing.T) []txEngine {
	sq := filepath.Join(t.TempDir(), "tx.sqlite")
	db, err := sql.Open("sqlite", sq)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec("CREATE TABLE tx_t (id INTEGER PRIMARY KEY, s TEXT)"); err != nil {
		t.Fatal(err)
	}
	db.Close()
	empty := ""
	return []txEngine{
		{name: "sqlite", cfg: model.ConnectionConfig{Name: "sqlite", Driver: model.DriverSQLite, FilePath: sq}, table: "tx_t"},
		{
			name: "mysql",
			cfg: model.ConnectionConfig{Name: "mysql", Driver: model.DriverMySQL, Socket: "/opt/workbench/data/run/mysqld/mysql84.sock",
				User: "root", Password: &empty},
			table: "dbviewer_txtest.tx_t",
			setup: []string{"CREATE DATABASE IF NOT EXISTS dbviewer_txtest",
				"DROP TABLE IF EXISTS dbviewer_txtest.tx_t",
				"CREATE TABLE dbviewer_txtest.tx_t (id int PRIMARY KEY AUTO_INCREMENT, s varchar(20)) ENGINE=InnoDB"},
			drop: []string{"DROP DATABASE IF EXISTS dbviewer_txtest"},
		},
		{
			name: "postgres",
			cfg: model.ConnectionConfig{Name: "pg", Driver: model.DriverPostgres, Host: "127.0.0.1", Port: 5432, User: "rick",
				Password: &empty, Database: "postgres", SSLMode: model.SSLDisable},
			table: "dbviewer_test_tx",
			setup: []string{"DROP TABLE IF EXISTS dbviewer_test_tx", "CREATE TABLE dbviewer_test_tx (id serial PRIMARY KEY, s text)"},
			drop:  []string{"DROP TABLE IF EXISTS dbviewer_test_tx"},
		},
	}
}

func TestTransactionState(t *testing.T) {
	for _, e := range txEngines(t) {
		t.Run(e.name, func(t *testing.T) {
			if e.cfg.Socket != "" {
				if _, err := os.Stat(e.cfg.Socket); err != nil {
					t.Skip("mysql socket not available")
				}
			}
			f := newFixture(t)
			conn := f.save(e.cfg)
			if _, err := f.cs.Connect(f.ctx, conn.ID, ""); err != nil {
				t.Skipf("%s not available: %v", e.name, err)
			}
			for _, q := range e.setup {
				f.exec(conn.ID, q)
			}
			t.Cleanup(func() {
				f.qs.CloseSession("tx-tab") // a failed test can leave a transaction whose locks block the DROP
				if p, err := f.core.Conns.Get(f.ctx, conn.ID); err == nil {
					for _, q := range e.drop {
						_, _ = p.DB.Exec(q)
					}
				}
			})
			testTxState(t, f, conn.ID, e)

			// a read-only connection never reports an open transaction
			ro := e.cfg
			ro.ID, ro.Name, ro.ReadOnly = "", e.name+" ro", true
			roConn := f.save(ro)
			for _, q := range []string{"SELECT 1", "BEGIN", "SELECT COUNT(*) FROM " + e.table} {
				r, err := f.qs.RunQuery(f.ctx, model.QueryRequest{ConnID: roConn.ID, SQL: q, SessionID: "ro"})
				if err != nil || len(r) != 1 {
					t.Fatalf("%s on ro: %+v %v", q, r, err)
				}
				if r[0].InTransaction {
					t.Fatalf("%s on ro: reported an open transaction", q)
				}
			}
		})
	}
}

func testTxState(t *testing.T, f *fixture, id string, e txEngine) {
	session := "tx-tab"
	run := func(sql string) []model.QueryResult {
		t.Helper()
		r, err := f.qs.RunQuery(f.ctx, model.QueryRequest{ConnID: id, SQL: sql, SessionID: session})
		if err != nil {
			t.Fatalf("%s: %v", sql, err)
		}
		return r
	}
	open := func(sql string, want bool) {
		t.Helper()
		r := run(sql)
		if got := r[len(r)-1].InTransaction; got != want {
			t.Fatalf("%q: inTransaction %v, want %v (error %q)", sql, got, want, r[len(r)-1].Error)
		}
	}
	insert := "INSERT INTO " + e.table + " (s) VALUES ('x')"

	open("SELECT 1", false)
	// open in one run, still open in the next, closed by COMMIT
	open("BEGIN", true)
	open(insert, true)
	open("COMMIT", false)
	open("BEGIN", true)
	open("ROLLBACK", false)

	// per statement within one run
	r := run("BEGIN; " + insert + "; ROLLBACK")
	if len(r) != 3 || !r[0].InTransaction || !r[1].InTransaction || r[2].InTransaction {
		t.Fatalf("per statement: %+v", txFlags(r))
	}

	// a failed statement keeps the transaction open (Postgres: aborted, still needs ROLLBACK)
	open("BEGIN", true)
	r = run("SELECT * FROM dbviewer_no_such_table")
	if r[0].Error == "" || !r[0].InTransaction {
		t.Fatalf("error in tx: %+v", r[0])
	}
	if e.name == "postgres" {
		if r := run("SELECT 1"); !strings.Contains(r[0].Error, "aborted") || !r[0].InTransaction {
			t.Fatalf("aborted tx: %+v", r[0])
		}
	}
	open("ROLLBACK", false)

	// a session discard rolls back: CloseSession, then the next run starts clean
	open("BEGIN", true)
	f.qs.CloseSession(session)
	open("SELECT 1", false)

	// disconnecting closes the console sessions of the connection
	open("BEGIN", true)
	if err := f.cs.Disconnect(id); err != nil {
		t.Fatal(err)
	}
	if _, err := f.cs.Connect(f.ctx, id, ""); err != nil {
		t.Fatal(err)
	}
	open("SELECT 1", false)

	// without a sessionId the conn is thrown away after the run
	rs, err := f.qs.RunQuery(f.ctx, model.QueryRequest{ConnID: id, SQL: "BEGIN"})
	if err != nil || rs[0].InTransaction {
		t.Fatalf("no session: %+v %v", rs, err)
	}

	switch e.name {
	case "mysql":
		// a failing DDL statement commits implicitly before it fails
		open("BEGIN", true)
		open(insert, true)
		r = run("CREATE TABLE " + e.table + " (id int)")
		if r[0].Error == "" || r[0].InTransaction {
			t.Fatalf("failing DDL in tx: %+v", r[0])
		}
		// autocommit off: the next statement opens a transaction
		open("SET autocommit = 0", false)
		open(insert, true)
		open("COMMIT", false)
		// a result cut off with KILL QUERY ends without the status packet that says autocommit=0 opened a transaction
		open("SET SESSION cte_max_recursion_depth = 200000", false)
		open("CREATE TABLE dbviewer_txtest.big ENGINE=InnoDB AS WITH RECURSIVE n(i) AS "+
			"(SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 200000) SELECT i FROM n", false)
		open("SELECT * FROM dbviewer_txtest.big", true)
		open("COMMIT", false)
		open("SET autocommit = 1", false)
		open("START TRANSACTION", true)
		open("LOCK TABLES "+e.table+" WRITE", false)
		open("UNLOCK TABLES", false)
	case "postgres":
		// DEALLOCATE discards the session conn, which rolls back
		open("BEGIN", true)
		open("DEALLOCATE ALL", false)
		open("SELECT 1", false)
	case "sqlite":
		open("BEGIN IMMEDIATE", true)
		open("SAVEPOINT a", true)
		open("ROLLBACK TO a", true)
		open("RELEASE a", true)
		open("END", false)
		// a savepoint outside BEGIN starts a transaction
		open("SAVEPOINT b", true)
		open("RELEASE b", false)
	}
}

func txFlags(r []model.QueryResult) []bool {
	out := make([]bool, len(r))
	for i, x := range r {
		out[i] = x.InTransaction
	}
	return out
}
