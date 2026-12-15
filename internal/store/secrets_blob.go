package store

import (
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"sync"
)

// blobAccount is the raw key of the single item that holds every secret; it can't clash with conn:/sshkey: keys.
const blobAccount = "secrets"

var errReservedKey = errors.New(`key "` + blobAccount + `" is reserved`)

// blobSecrets keeps all secrets as one JSON item in raw, so one Keychain approval covers every connection.
// Items stored per key by older builds are moved into it when first read.
type blobSecrets struct {
	raw   Secrets
	mu    sync.Mutex
	cache map[string]string // nil until the blob has been read
}

func newBlobSecrets(raw Secrets) *blobSecrets { return &blobSecrets{raw: raw} }

// errBlobNotRead keeps Keys from reading the blob, which would hold up the connection list on a Keychain prompt.
var errBlobNotRead = errors.New("saved passwords not read yet")

// read returns the stored blob without touching the cache.
func (b *blobSecrets) read() (map[string]string, error) {
	v, ok, err := b.raw.Get(blobAccount)
	if err != nil {
		return nil, err
	}
	m := map[string]string{}
	if ok && v != "" {
		// Refuse to go on rather than overwrite a damaged blob and lose every secret in it.
		if err := json.Unmarshal([]byte(v), &m); err != nil {
			return nil, fmt.Errorf("can't read saved passwords: %w", err)
		}
	}
	return m, nil
}

// load reads the blob on first use instead of at startup.
func (b *blobSecrets) load() error {
	if b.cache != nil {
		return nil
	}
	return b.refresh()
}

// refresh rereads the blob before a change, so a second app instance's writes aren't overwritten.
func (b *blobSecrets) refresh() error {
	m, err := b.read()
	if err != nil {
		return err
	}
	b.cache = m
	return nil
}

// write stores next and only then makes it the cache, so a failed write leaves the cache as it was.
func (b *blobSecrets) write(next map[string]string) error {
	data, err := json.Marshal(next)
	if err != nil {
		return err
	}
	if err := b.raw.Set(blobAccount, string(data)); err != nil {
		return err
	}
	b.cache = next
	return nil
}

// copyCache returns a changed copy of the cache, which write then swaps in.
func (b *blobSecrets) copyCache(change func(m map[string]string)) map[string]string {
	next := make(map[string]string, len(b.cache)+1)
	for k, v := range b.cache {
		next[k] = v
	}
	change(next)
	return next
}

// dropLegacy deletes per-key items already copied into the blob; the blob value wins, so a failure is only logged.
func (b *blobSecrets) dropLegacy(keys ...string) {
	for _, k := range keys {
		if err := b.raw.Delete(k); err != nil {
			log.Printf("dbviewer: delete old Keychain item %s: %v", k, err)
		}
	}
}

func (b *blobSecrets) Get(key string) (string, bool, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if err := b.load(); err != nil {
		return "", false, err
	}
	if v, ok := b.cache[key]; ok {
		return v, true, nil
	}
	if key == blobAccount {
		return "", false, nil
	}
	if err := b.refresh(); err != nil {
		return "", false, err
	}
	if v, ok := b.cache[key]; ok {
		return v, true, nil
	}
	v, ok, err := b.raw.Get(key)
	if err != nil || !ok {
		return "", false, err
	}
	// The value was read, so return it even when moving it fails; the next Get tries again.
	if err := b.write(b.copyCache(func(m map[string]string) { m[key] = v })); err != nil {
		log.Printf("dbviewer: move %s to the shared Keychain item: %v", key, err)
		return v, true, nil
	}
	b.dropLegacy(key)
	return v, true, nil
}

func (b *blobSecrets) Set(key, value string) error {
	if key == blobAccount {
		return errReservedKey
	}
	b.mu.Lock()
	defer b.mu.Unlock()
	if err := b.refresh(); err != nil {
		return err
	}
	if err := b.write(b.copyCache(func(m map[string]string) { m[key] = value })); err != nil {
		return err
	}
	b.dropLegacy(key)
	return nil
}

func (b *blobSecrets) Delete(key string) error {
	if key == blobAccount {
		return errReservedKey
	}
	b.mu.Lock()
	defer b.mu.Unlock()
	// Old item first: if it stays behind, a later Get would move its value back into the blob.
	if err := b.raw.Delete(key); err != nil {
		return err
	}
	if err := b.refresh(); err != nil {
		return err
	}
	if _, ok := b.cache[key]; !ok {
		return nil
	}
	return b.write(b.copyCache(func(m map[string]string) { delete(m, key) }))
}

// Keys fails until a Get or Set has read the blob; old items are listed by attributes, which never prompts.
func (b *blobSecrets) Keys() ([]string, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.cache == nil {
		return nil, errBlobNotRead
	}
	legacy, err := b.raw.Keys()
	if err != nil {
		return nil, err
	}
	keys := make([]string, 0, len(b.cache)+len(legacy))
	for k := range b.cache {
		keys = append(keys, k)
	}
	for _, k := range legacy {
		if _, ok := b.cache[k]; !ok && k != blobAccount {
			keys = append(keys, k)
		}
	}
	return keys, nil
}

// All moves every legacy item into the blob with a single write.
func (b *blobSecrets) All() (map[string]string, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if err := b.refresh(); err != nil {
		return nil, err
	}
	legacy, err := b.raw.Keys()
	if err != nil {
		return nil, err
	}
	found := map[string]string{}
	for _, k := range legacy {
		if _, ok := b.cache[k]; ok || k == blobAccount {
			continue
		}
		v, ok, err := b.raw.Get(k)
		if err != nil {
			return nil, err
		}
		if ok {
			found[k] = v
		}
	}
	next := b.copyCache(func(m map[string]string) {
		for k, v := range found {
			m[k] = v
		}
	})
	if len(found) == 0 {
		return next, nil
	}
	if err := b.write(next); err != nil {
		log.Printf("dbviewer: move old Keychain items: %v", err)
		return next, nil
	}
	moved := make([]string, 0, len(found))
	for k := range found {
		moved = append(moved, k)
	}
	b.dropLegacy(moved...)
	// next is now the cache; hand out a copy so callers can't change it.
	return b.copyCache(func(map[string]string) {}), nil
}
