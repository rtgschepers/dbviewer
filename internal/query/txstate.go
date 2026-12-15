package query

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"reflect"
	"time"

	"dbviewer/internal/model"

	"github.com/jackc/pgx/v5/stdlib"
	"modernc.org/libc"
	sqlite3 "modernc.org/sqlite/lib"
)

// mysqlStatusInTrans is SERVER_STATUS_IN_TRANS from the MySQL protocol.
const mysqlStatusInTrans = 1

// inTransaction reads the transaction state from the driver; refresh pings MySQL first, since an error or a result cut off with KILL QUERY leaves its status flags stale.
// An error means the ping failed and the conn should be discarded.
func inTransaction(driverName string, c *sql.Conn, refresh bool) (bool, error) {
	if c == nil {
		return false, nil
	}
	open := false
	var pingErr error
	_ = c.Raw(func(dc any) error {
		switch driverName {
		case model.DriverPostgres:
			if pc, ok := dc.(*stdlib.Conn); ok {
				pg := pc.Conn().PgConn()
				// 'E' is a failed transaction: it still needs a ROLLBACK
				st := pg.TxStatus()
				open = !pg.IsClosed() && (st == 'T' || st == 'E')
			}
		case model.DriverMySQL:
			if p, ok := dc.(driver.Pinger); ok && refresh {
				ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
				pingErr = p.Ping(ctx)
				cancel()
				if pingErr != nil {
					return nil
				}
			}
			open = mysqlInTrans(dc)
		case model.DriverSQLite:
			open = sqliteInTrans(dc)
		}
		return nil
	})
	return open, pingErr
}

// mysqlInTrans reads go-sql-driver's unexported copy of the server status flags, which it has no accessor for.
func mysqlInTrans(dc any) bool {
	v := reflect.Indirect(reflect.ValueOf(dc))
	if v.Kind() != reflect.Struct {
		return false
	}
	f := v.FieldByName("status")
	return f.IsValid() && f.CanUint() && f.Uint()&mysqlStatusInTrans != 0
}

// sqliteInTrans calls sqlite3_get_autocommit on modernc's unexported handle, which it has no accessor for.
func sqliteInTrans(dc any) bool {
	v := reflect.Indirect(reflect.ValueOf(dc))
	if v.Kind() != reflect.Struct {
		return false
	}
	db, tls := v.FieldByName("db"), v.FieldByName("tls")
	if !db.IsValid() || db.Kind() != reflect.Uintptr || db.Uint() == 0 ||
		!tls.IsValid() || tls.Type() != reflect.TypeFor[*libc.TLS]() || tls.IsNil() {
		return false
	}
	return sqlite3.Xsqlite3_get_autocommit((*libc.TLS)(tls.UnsafePointer()), uintptr(db.Uint())) == 0
}
