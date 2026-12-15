//go:build darwin && cgo

package store

import (
	"os"
	"sort"
	"testing"
)

// TestKeychainRoundTrip uses the real login keychain, so it only runs with DBVIEWER_KEYCHAIN_TEST=1.
func TestKeychainRoundTrip(t *testing.T) {
	if os.Getenv("DBVIEWER_KEYCHAIN_TEST") != "1" {
		t.Skip("set DBVIEWER_KEYCHAIN_TEST=1 to test against the real login keychain")
	}
	// Separate service so the test never touches the app's own items.
	k := &keychainSecrets{service: keychainService + ".test"}
	cleanup := func() {
		keys, _ := k.Keys()
		for _, key := range keys {
			_ = k.Delete(key)
		}
	}
	cleanup()
	t.Cleanup(cleanup)

	if _, ok, err := k.Get("missing"); ok || err != nil {
		t.Fatalf("Get missing: ok=%v err=%v", ok, err)
	}
	if keys, err := k.Keys(); err != nil || len(keys) != 0 {
		t.Fatalf("Keys on empty service: %v %v", keys, err)
	}
	want := map[string]string{"conn:x:password": "päss w0rd\x00tail", "sshkey:/tmp/id": "phrase"}
	for key, v := range want {
		if err := k.Set(key, v); err != nil {
			t.Fatal(err)
		}
	}
	if err := k.Set("sshkey:/tmp/id", "phrase2"); err != nil { // overwrite
		t.Fatal(err)
	}
	want["sshkey:/tmp/id"] = "phrase2"
	all, err := k.All()
	if err != nil {
		t.Fatal(err)
	}
	if len(all) != len(want) {
		t.Fatalf("All = %v", all)
	}
	for key, v := range want {
		if all[key] != v {
			t.Fatalf("%s = %q, want %q", key, all[key], v)
		}
	}
	keys, _ := k.Keys()
	sort.Strings(keys)
	if len(keys) != 2 || keys[0] != "conn:x:password" {
		t.Fatalf("Keys = %v", keys)
	}
	if err := k.Delete("conn:x:password"); err != nil {
		t.Fatal(err)
	}
	if err := k.Delete("conn:x:password"); err != nil { // already gone
		t.Fatal(err)
	}
	if _, ok, _ := k.Get("conn:x:password"); ok {
		t.Fatal("deleted item still present")
	}
}
