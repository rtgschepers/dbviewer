//go:build !(darwin && cgo && production && !server)

package store

import "path/filepath"

// newSecrets keeps secrets in secrets.json (0600) in the data dir; dev builds and tests use this on macOS too.
func newSecrets(dir string) Secrets {
	return &fileSecrets{path: filepath.Join(dir, "secrets.json")}
}
