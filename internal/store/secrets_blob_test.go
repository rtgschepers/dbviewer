package store

import (
	"errors"
	"sort"
	"testing"
)

// rawStore is an in-memory per-key store that counts reads and can refuse writes and deletes.
type rawStore struct {
	m          map[string]string
	reads      map[string]int
	failSet    map[string]bool
	failDelete bool
}

func newRaw(entries map[string]string) *rawStore {
	r := &rawStore{m: map[string]string{}, reads: map[string]int{}, failSet: map[string]bool{}}
	for k, v := range entries {
		r.m[k] = v
	}
	return r
}

func (r *rawStore) Get(k string) (string, bool, error) {
	r.reads[k]++
	v, ok := r.m[k]
	return v, ok, nil
}
func (r *rawStore) Set(k, v string) error {
	if r.failSet[k] {
		return errors.New("write refused")
	}
	r.m[k] = v
	return nil
}
func (r *rawStore) Delete(k string) error {
	if r.failDelete {
		return errors.New("delete refused")
	}
	delete(r.m, k)
	return nil
}
func (r *rawStore) Keys() ([]string, error) {
	var ks []string
	for k := range r.m {
		ks = append(ks, k)
	}
	return ks, nil
}
func (r *rawStore) All() (map[string]string, error) { return r.m, nil }

func mustGet(t *testing.T, s Secrets, key, want string) {
	t.Helper()
	v, ok, err := s.Get(key)
	if err != nil || !ok || v != want {
		t.Fatalf("Get(%s) = %q, %v, %v; want %q", key, v, ok, err, want)
	}
}

func sortedKeys(t *testing.T, s Secrets) []string {
	t.Helper()
	keys, err := s.Keys()
	if err != nil {
		t.Fatal(err)
	}
	sort.Strings(keys)
	return keys
}

func TestBlobSecretsRoundTrip(t *testing.T) {
	raw := newRaw(nil)
	s := newBlobSecrets(raw)
	if _, ok, err := s.Get("missing"); ok || err != nil {
		t.Fatalf("Get missing: ok=%v err=%v", ok, err)
	}
	for k, v := range sample {
		if err := s.Set(k, v); err != nil {
			t.Fatal(err)
		}
	}
	if len(raw.m) != 1 || raw.m[blobAccount] == "" {
		t.Fatalf("raw should hold only the blob: %v", raw.m)
	}
	// A fresh instance reads the same values back from the blob, reading it once.
	before := raw.reads[blobAccount]
	s2 := newBlobSecrets(raw)
	for k, v := range sample {
		mustGet(t, s2, k, v)
	}
	if n := raw.reads[blobAccount] - before; n != 1 {
		t.Fatalf("blob read %d times, want once", n)
	}
	if err := s2.Delete(secretKey("a", secretPassword)); err != nil {
		t.Fatal(err)
	}
	if _, ok, _ := newBlobSecrets(raw).Get(secretKey("a", secretPassword)); ok {
		t.Fatal("deleted secret still in the blob")
	}
	all, err := s2.All()
	if err != nil || len(all) != len(sample)-1 {
		t.Fatalf("All = %v, %v", all, err)
	}
}

func TestBlobSecretsLazyLoad(t *testing.T) {
	raw := newRaw(nil)
	newBlobSecrets(raw)
	if raw.reads[blobAccount] != 0 {
		t.Fatal("constructor read the blob")
	}
}

func TestBlobSecretsMovesLegacyOnGet(t *testing.T) {
	key := secretKey("a", secretPassword)
	raw := newRaw(map[string]string{key: "pw-a", "sshkey:/k": "phrase"})
	s := newBlobSecrets(raw)
	mustGet(t, s, key, "pw-a")
	if _, ok := raw.m[key]; ok {
		t.Fatal("legacy item not deleted after the move")
	}
	if _, ok := raw.m["sshkey:/k"]; !ok {
		t.Fatal("untouched legacy item removed")
	}
	mustGet(t, newBlobSecrets(raw), key, "pw-a")
	if raw.reads[key] != 1 {
		t.Fatalf("legacy item read %d times, want 1", raw.reads[key])
	}
}

func TestBlobSecretsLegacyDeleteFailureKeepsBlobValue(t *testing.T) {
	key := secretKey("a", secretPassword)
	raw := newRaw(map[string]string{key: "pw-a"})
	raw.failDelete = true
	s := newBlobSecrets(raw)
	mustGet(t, s, key, "pw-a")
	// Blob wins over the leftover legacy item.
	if err := s.Set(key, "newer"); err != nil {
		t.Fatal(err)
	}
	mustGet(t, newBlobSecrets(raw), key, "newer")
}

func TestBlobSecretsKeysBeforeRead(t *testing.T) {
	raw := newRaw(map[string]string{secretKey("a", secretPassword): "pw-a"})
	s := newBlobSecrets(raw)
	if _, err := s.Keys(); !errors.Is(err, errBlobNotRead) {
		t.Fatalf("Keys before any read: %v, want errBlobNotRead", err)
	}
	if raw.reads[blobAccount] != 0 {
		t.Fatal("Keys read the blob")
	}
}

func TestBlobSecretsSecondInstanceKeepsOtherWrites(t *testing.T) {
	a, b := secretKey("a", secretPassword), secretKey("b", secretPassword)
	raw := newRaw(nil)
	one, two := newBlobSecrets(raw), newBlobSecrets(raw)
	if _, _, err := two.Get("missing"); err != nil { // two caches the empty blob
		t.Fatal(err)
	}
	if err := one.Set(a, "pw-a"); err != nil {
		t.Fatal(err)
	}
	if err := two.Set(b, "pw-b"); err != nil {
		t.Fatal(err)
	}
	mustGet(t, two, a, "pw-a")
	fresh := newBlobSecrets(raw)
	mustGet(t, fresh, a, "pw-a")
	mustGet(t, fresh, b, "pw-b")
}

func TestBlobSecretsDeleteKeepsValueWhenLegacyStays(t *testing.T) {
	key := secretKey("a", secretPassword)
	raw := newRaw(map[string]string{key: "old"})
	raw.failDelete = true
	s := newBlobSecrets(raw)
	if err := s.Set(key, "new"); err != nil {
		t.Fatal(err)
	}
	if err := s.Delete(key); err == nil {
		t.Fatal("expected an error")
	}
	// The old item couldn't go, so the blob keeps the newer value instead of the old one coming back.
	mustGet(t, newBlobSecrets(raw), key, "new")
}

func TestBlobSecretsKeysUnion(t *testing.T) {
	legacy := secretKey("a", secretPassword)
	raw := newRaw(map[string]string{legacy: "pw-a", "sshkey:/k": "old"})
	s := newBlobSecrets(raw)
	if err := s.Set(secretKey("b", secretSSHPassword), "ssh-b"); err != nil {
		t.Fatal(err)
	}
	raw.m["sshkey:/k"] = "stale" // a leftover legacy copy of a blob key is listed once
	got := sortedKeys(t, s)
	want := []string{legacy, secretKey("b", secretSSHPassword), "sshkey:/k"}
	sort.Strings(want)
	if len(got) != len(want) {
		t.Fatalf("Keys = %v, want %v", got, want)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("Keys = %v, want %v", got, want)
		}
	}
	if raw.reads[legacy] != 0 {
		t.Fatal("Keys read a legacy value")
	}
}

func TestBlobSecretsSetAndDeleteClearLegacy(t *testing.T) {
	a, b := secretKey("a", secretPassword), secretKey("b", secretPassword)
	raw := newRaw(map[string]string{a: "old-a", b: "old-b"})
	s := newBlobSecrets(raw)
	if err := s.Set(a, "new-a"); err != nil {
		t.Fatal(err)
	}
	if _, ok := raw.m[a]; ok {
		t.Fatal("Set left the legacy item")
	}
	mustGet(t, s, a, "new-a")
	if err := s.Delete(b); err != nil {
		t.Fatal(err)
	}
	if _, ok := raw.m[b]; ok {
		t.Fatal("Delete left the legacy item")
	}
	if _, ok, _ := s.Get(b); ok {
		t.Fatal("deleted key still found")
	}
}

func TestBlobSecretsFailedWriteKeepsCache(t *testing.T) {
	key := secretKey("a", secretPassword)
	raw := newRaw(nil)
	s := newBlobSecrets(raw)
	if err := s.Set(key, "pw-a"); err != nil {
		t.Fatal(err)
	}
	raw.failSet[blobAccount] = true
	if err := s.Set(key, "changed"); err == nil {
		t.Fatal("expected an error")
	}
	if err := s.Set("sshkey:/k", "phrase"); err == nil {
		t.Fatal("expected an error")
	}
	if err := s.Delete(key); err == nil {
		t.Fatal("expected an error")
	}
	mustGet(t, s, key, "pw-a")
	if _, ok, _ := s.Get("sshkey:/k"); ok {
		t.Fatal("failed Set changed the cache")
	}
}

func TestBlobSecretsInvalidJSON(t *testing.T) {
	raw := newRaw(map[string]string{blobAccount: "{not json"})
	s := newBlobSecrets(raw)
	if _, _, err := s.Get("x"); err == nil {
		t.Fatal("Get: expected an error")
	}
	if err := s.Set("x", "y"); err == nil {
		t.Fatal("Set: expected an error")
	}
	if _, err := s.Keys(); err == nil {
		t.Fatal("Keys: expected an error")
	}
	if raw.m[blobAccount] != "{not json" {
		t.Fatal("damaged blob was overwritten")
	}
}

func TestBlobSecretsAllMovesLegacy(t *testing.T) {
	raw := newRaw(sample)
	s := newBlobSecrets(raw)
	all, err := s.All()
	if err != nil || len(all) != len(sample) {
		t.Fatalf("All = %v, %v", all, err)
	}
	for k, v := range sample {
		if all[k] != v {
			t.Fatalf("%s = %q, want %q", k, all[k], v)
		}
	}
	if len(raw.m) != 1 {
		t.Fatalf("legacy items left: %v", raw.m)
	}
	all["extra"] = "x" // callers get a copy
	if _, ok, _ := s.Get("extra"); ok {
		t.Fatal("All returned the cache itself")
	}
}

func TestBlobSecretsReservedKey(t *testing.T) {
	s := newBlobSecrets(newRaw(nil))
	if err := s.Set(blobAccount, "x"); err == nil {
		t.Fatal("Set of the blob key should fail")
	}
	if err := s.Set("x", "y"); err != nil {
		t.Fatal(err)
	}
	if keys := sortedKeys(t, s); len(keys) != 1 || keys[0] != "x" {
		t.Fatalf("Keys lists the blob item: %v", keys)
	}
}

func TestMigrateFileSecretsIntoBlob(t *testing.T) {
	src := writeFileSecrets(t, sample)
	raw := newRaw(nil)
	if err := migrateFileSecrets(src, newBlobSecrets(raw)); err != nil {
		t.Fatal(err)
	}
	s := newBlobSecrets(raw)
	for k, v := range sample {
		mustGet(t, s, k, v)
	}
}
