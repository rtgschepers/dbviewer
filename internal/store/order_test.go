package store

import (
	"database/sql"
	"errors"
	"path/filepath"
	"testing"

	"dbviewer/internal/model"
)

func openTest(t *testing.T, dir string) *Store {
	t.Helper()
	s, err := Open(dir)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { s.Close() })
	return s
}

func projectByID(t *testing.T, s *Store, id string) model.Project {
	t.Helper()
	ps, err := s.Projects()
	if err != nil {
		t.Fatal(err)
	}
	for _, p := range ps {
		if p.ID == id {
			return p
		}
	}
	t.Fatalf("project %s not found", id)
	return model.Project{}
}

func TestProjectOrderFlag(t *testing.T) {
	dir := t.TempDir()
	s := openTest(t, dir)
	if on, err := s.CustomProjectOrder(); err != nil || on {
		t.Fatalf("new store: custom project order = %v, %v; want false", on, err)
	}
	a, err := s.SaveProject(model.Project{Name: "B"})
	if err != nil {
		t.Fatal(err)
	}
	ps, _ := s.Projects()
	ids := []string{a.ID}
	for _, p := range ps {
		if p.ID != a.ID {
			ids = append(ids, p.ID)
		}
	}
	if err := s.ReorderProjects(ids); err != nil {
		t.Fatal(err)
	}
	if on, _ := s.CustomProjectOrder(); !on {
		t.Fatal("reorder did not set the custom project order")
	}
	if got := projectByID(t, s, a.ID).SortOrder; got != 0 {
		t.Fatalf("sort order = %d, want 0", got)
	}

	s.Close()
	s = openTest(t, dir)
	if on, _ := s.CustomProjectOrder(); !on {
		t.Fatal("custom project order did not survive a reopen")
	}
	if err := s.ResetProjectOrder(); err != nil {
		t.Fatal(err)
	}
	if on, _ := s.CustomProjectOrder(); on {
		t.Fatal("reset did not clear the custom project order")
	}
}

func TestConnectionOrderFlag(t *testing.T) {
	dir := t.TempDir()
	s := openTest(t, dir)
	p, err := s.SaveProject(model.Project{Name: "P"})
	if err != nil {
		t.Fatal(err)
	}
	other, err := s.SaveProject(model.Project{Name: "Other"})
	if err != nil {
		t.Fatal(err)
	}
	if p.CustomOrder || projectByID(t, s, p.ID).CustomOrder {
		t.Fatal("new project starts with a custom connection order")
	}
	var ids []string
	for _, n := range []string{"one", "two"} {
		c, err := s.SaveConnection(model.ConnectionConfig{ProjectID: p.ID, Name: n, Driver: model.DriverSQLite, FilePath: n + ".sqlite"})
		if err != nil {
			t.Fatal(err)
		}
		ids = append([]string{c.ID}, ids...)
	}
	if err := s.ReorderConnections(p.ID, ids); err != nil {
		t.Fatal(err)
	}
	if !projectByID(t, s, p.ID).CustomOrder {
		t.Fatal("reorder did not set the project's custom order")
	}
	if projectByID(t, s, other.ID).CustomOrder {
		t.Fatal("reorder set the custom order of another project")
	}
	// renaming must not clear the flag, even when the client sends false
	renamed, err := s.SaveProject(model.Project{ID: p.ID, Name: "P2", CustomOrder: false})
	if err != nil {
		t.Fatal(err)
	}
	if !renamed.CustomOrder {
		t.Fatal("rename cleared the custom order")
	}

	s.Close()
	s = openTest(t, dir)
	if !projectByID(t, s, p.ID).CustomOrder {
		t.Fatal("custom connection order did not survive a reopen")
	}
	if err := s.ResetConnectionOrder(p.ID); err != nil {
		t.Fatal(err)
	}
	if projectByID(t, s, p.ID).CustomOrder {
		t.Fatal("reset did not clear the custom order")
	}
	var ae *model.AppError
	if err := s.ResetConnectionOrder("missing"); !errors.As(err, &ae) || ae.Code != model.ErrNotFound {
		t.Fatalf("reset of a missing project: %v, want not found", err)
	}
}

func TestMigrateAddsCustomOrder(t *testing.T) {
	dir := t.TempDir()
	// a state db from a build before custom_order existed, with sort_order values from creation
	db, err := sql.Open("sqlite", "file:"+filepath.Join(dir, "state.sqlite"))
	if err != nil {
		t.Fatal(err)
	}
	for _, q := range []string{
		`CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, sort_order INTEGER NOT NULL DEFAULT 0)`,
		`INSERT INTO projects (id, name, sort_order) VALUES ('a', 'Zeta', 0), ('b', 'Alpha', 1)`,
	} {
		if _, err := db.Exec(q); err != nil {
			t.Fatal(err)
		}
	}
	db.Close()

	s := openTest(t, dir)
	ps, err := s.Projects()
	if err != nil {
		t.Fatal(err)
	}
	if len(ps) != 2 {
		t.Fatalf("got %d projects, want 2", len(ps))
	}
	for _, p := range ps {
		if p.CustomOrder {
			t.Fatalf("project %s starts with a custom order after migration", p.Name)
		}
	}
	if on, _ := s.CustomProjectOrder(); on {
		t.Fatal("custom project order is set after migration")
	}
	if err := s.ReorderConnections("a", nil); err != nil {
		t.Fatal(err)
	}
	if !projectByID(t, s, "a").CustomOrder {
		t.Fatal("custom_order column not writable after migration")
	}

	// a second open must not try to add the column again
	s.Close()
	openTest(t, dir)
}
