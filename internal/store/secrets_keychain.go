//go:build darwin && cgo && production && !server

package store

import (
	"log"
	"path/filepath"
)

// newSecrets uses the login keychain; only signed production builds keep Keychain access across rebuilds.
func newSecrets(dir string) Secrets {
	kc := &keychainSecrets{service: keychainService}
	if err := migrateFileSecrets(&fileSecrets{path: filepath.Join(dir, "secrets.json")}, kc); err != nil {
		log.Printf("dbviewer: secrets migration: %v", err)
	}
	return kc
}
