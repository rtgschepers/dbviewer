package store

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sync"
)

const (
	secretPassword      = "password"
	secretSSHPassword   = "ssh-password"
	secretSSHPassphrase = "ssh-passphrase"
)

// Secret kinds accepted by Store.Secret.
const (
	SecretPassword      = secretPassword
	SecretSSHPassword   = secretSSHPassword
	SecretSSHPassphrase = secretSSHPassphrase
)

func secretKey(connID, kind string) string { return "conn:" + connID + ":" + kind }

// Secrets stores connection secrets. Get returns ok=false when absent.
type Secrets interface {
	Get(key string) (string, bool, error)
	Set(key, value string) error
	Delete(key string) error
	// Keys lists the stored keys without reading values (cheaper than All in the Keychain).
	Keys() ([]string, error)
	All() (map[string]string, error)
}

// migrateFileSecrets removes the file only after every entry reached dst, so a failed run is retried on the next start.
func migrateFileSecrets(src *fileSecrets, dst Secrets) error {
	if _, err := os.Stat(src.path); errors.Is(err, os.ErrNotExist) {
		return nil
	}
	m, err := src.All()
	if err != nil {
		return fmt.Errorf("read %s: %w", src.path, err)
	}
	failed := map[string]string{}
	var firstErr error
	for k, v := range m {
		if err := dst.Set(k, v); err != nil {
			failed[k] = v
			if firstErr == nil {
				firstErr = err
			}
		}
	}
	if firstErr != nil {
		// Keep only the failed entries, so a retry can't overwrite or bring back values changed or deleted since.
		if len(failed) < len(m) {
			src.mu.Lock()
			_ = src.save(failed)
			src.mu.Unlock()
		}
		return fmt.Errorf("%d of %d secrets not moved to the Keychain, kept in %s: %w", len(failed), len(m), src.path, firstErr)
	}
	if err := os.Remove(src.path); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return nil
}

type fileSecrets struct {
	path string
	mu   sync.Mutex
}

func (f *fileSecrets) load() (map[string]string, error) {
	m := map[string]string{}
	b, err := os.ReadFile(f.path)
	if errors.Is(err, os.ErrNotExist) {
		return m, nil
	}
	if err != nil {
		return nil, err
	}
	if len(b) == 0 {
		return m, nil
	}
	return m, json.Unmarshal(b, &m)
}

// save writes atomically: temp file (0600) in the same dir, fsync, rename.
func (f *fileSecrets) save(m map[string]string) error {
	b, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		return err
	}
	tmp, err := os.CreateTemp(filepath.Dir(f.path), ".secrets-*.tmp")
	if err != nil {
		return err
	}
	name := tmp.Name()
	ok := false
	defer func() {
		if !ok {
			tmp.Close()
			os.Remove(name)
		}
	}()
	if err := tmp.Chmod(0o600); err != nil {
		return err
	}
	if _, err := tmp.Write(b); err != nil {
		return err
	}
	if err := tmp.Sync(); err != nil {
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(name, f.path); err != nil {
		return err
	}
	ok = true
	return nil
}

func (f *fileSecrets) Get(key string) (string, bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	m, err := f.load()
	if err != nil {
		return "", false, err
	}
	v, ok := m[key]
	return v, ok, nil
}

func (f *fileSecrets) Set(key, value string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	m, err := f.load()
	if err != nil {
		return err
	}
	m[key] = value
	return f.save(m)
}

func (f *fileSecrets) Delete(key string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	m, err := f.load()
	if err != nil {
		return err
	}
	if _, ok := m[key]; !ok {
		return nil
	}
	delete(m, key)
	return f.save(m)
}

func (f *fileSecrets) Keys() ([]string, error) {
	m, err := f.All()
	if err != nil {
		return nil, err
	}
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	return keys, nil
}

func (f *fileSecrets) All() (map[string]string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.load()
}
