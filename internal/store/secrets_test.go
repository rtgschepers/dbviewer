package store

import (
	"errors"
	"os"
	"path/filepath"
	"testing"
)

// memSecrets is an in-memory Secrets that fails Set for the keys in failOn.
type memSecrets struct {
	m      map[string]string
	failOn map[string]bool
}

func newMem() *memSecrets { return &memSecrets{m: map[string]string{}, failOn: map[string]bool{}} }

func (s *memSecrets) Get(k string) (string, bool, error) { v, ok := s.m[k]; return v, ok, nil }
func (s *memSecrets) Set(k, v string) error {
	if s.failOn[k] {
		return errors.New("write refused")
	}
	s.m[k] = v
	return nil
}
func (s *memSecrets) Delete(k string) error { delete(s.m, k); return nil }
func (s *memSecrets) Keys() ([]string, error) {
	var ks []string
	for k := range s.m {
		ks = append(ks, k)
	}
	return ks, nil
}
func (s *memSecrets) All() (map[string]string, error) { return s.m, nil }

func writeFileSecrets(t *testing.T, entries map[string]string) *fileSecrets {
	t.Helper()
	f := &fileSecrets{path: filepath.Join(t.TempDir(), "secrets.json")}
	for k, v := range entries {
		if err := f.Set(k, v); err != nil {
			t.Fatal(err)
		}
	}
	return f
}

var sample = map[string]string{
	secretKey("a", secretPassword):    "pw-a",
	secretKey("b", secretSSHPassword): "ssh-b",
	"sshkey:/home/x/.ssh/id_ed25519":  "phrase",
}

func TestMigrateFileSecretsSuccess(t *testing.T) {
	src := writeFileSecrets(t, sample)
	dst := newMem()
	if err := migrateFileSecrets(src, dst); err != nil {
		t.Fatal(err)
	}
	for k, v := range sample {
		if dst.m[k] != v {
			t.Fatalf("%s = %q, want %q", k, dst.m[k], v)
		}
	}
	if _, err := os.Stat(src.path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("secrets.json not removed: %v", err)
	}
	// a second run without the file is a no-op
	if err := migrateFileSecrets(src, dst); err != nil {
		t.Fatal(err)
	}
	if len(dst.m) != len(sample) {
		t.Fatalf("dst changed on second run: %v", dst.m)
	}
}

func TestMigrateFileSecretsPartialFailureKeepsFile(t *testing.T) {
	src := writeFileSecrets(t, sample)
	dst := newMem()
	dst.failOn[secretKey("b", secretSSHPassword)] = true
	if err := migrateFileSecrets(src, dst); err == nil {
		t.Fatal("expected an error")
	}
	left, err := src.All()
	if err != nil || len(left) != 1 || left[secretKey("b", secretSSHPassword)] != "ssh-b" {
		t.Fatalf("secrets.json should keep only the failed entry: %v %v", left, err)
	}
	// a value changed after the partial run must survive the retry
	dst.m[secretKey("a", secretPassword)] = "newer"
	// once the write works, a rerun completes and removes the file
	dst.failOn = map[string]bool{}
	if err := migrateFileSecrets(src, dst); err != nil {
		t.Fatal(err)
	}
	if len(dst.m) != len(sample) || dst.m[secretKey("a", secretPassword)] != "newer" {
		t.Fatalf("dst after rerun: %v", dst.m)
	}
	if _, err := os.Stat(src.path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("secrets.json not removed after rerun: %v", err)
	}
}

func TestMigrateFileSecretsUnreadableFileKept(t *testing.T) {
	src := &fileSecrets{path: filepath.Join(t.TempDir(), "secrets.json")}
	if err := os.WriteFile(src.path, []byte("{not json"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := migrateFileSecrets(src, newMem()); err == nil {
		t.Fatal("expected an error")
	}
	if _, err := os.Stat(src.path); err != nil {
		t.Fatalf("secrets.json removed: %v", err)
	}
}

func TestMigrateFileSecretsNoFile(t *testing.T) {
	src := &fileSecrets{path: filepath.Join(t.TempDir(), "secrets.json")}
	dst := newMem()
	if err := migrateFileSecrets(src, dst); err != nil || len(dst.m) != 0 {
		t.Fatalf("err=%v dst=%v", err, dst.m)
	}
}

func TestFileSecretsKeys(t *testing.T) {
	f := writeFileSecrets(t, sample)
	keys, err := f.Keys()
	if err != nil || len(keys) != len(sample) {
		t.Fatalf("keys=%v err=%v", keys, err)
	}
	for _, k := range keys {
		if _, ok := sample[k]; !ok {
			t.Fatalf("unexpected key %q", k)
		}
	}
}
