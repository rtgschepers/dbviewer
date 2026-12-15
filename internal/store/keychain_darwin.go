//go:build darwin && cgo

package store

/*
#cgo LDFLAGS: -framework Security -framework CoreFoundation
#include <stdlib.h>
#include <Security/Security.h>
#include <CoreFoundation/CoreFoundation.h>

static CFStringRef cfstr(const char *s) {
	return CFStringCreateWithCString(kCFAllocatorDefault, s, kCFStringEncodingUTF8);
}

// kcQuery returns NULL when a name is not valid UTF-8 (CFString creation fails and a NULL value would crash).
static CFMutableDictionaryRef kcQuery(const char *service, const char *account) {
	CFStringRef s = cfstr(service);
	CFStringRef a = account != NULL ? cfstr(account) : NULL;
	if (s == NULL || (account != NULL && a == NULL)) {
		if (s != NULL) CFRelease(s);
		if (a != NULL) CFRelease(a);
		return NULL;
	}
	CFMutableDictionaryRef q = CFDictionaryCreateMutable(kCFAllocatorDefault, 0,
		&kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
	CFDictionarySetValue(q, kSecClass, kSecClassGenericPassword);
	CFDictionarySetValue(q, kSecAttrService, s);
	CFRelease(s);
	if (a != NULL) {
		CFDictionarySetValue(q, kSecAttrAccount, a);
		CFRelease(a);
	}
	return q;
}

static OSStatus kcGet(const char *service, const char *account, char **out, int *outLen) {
	CFMutableDictionaryRef q = kcQuery(service, account);
	if (q == NULL) {
		return errSecParam;
	}
	CFDictionarySetValue(q, kSecReturnData, kCFBooleanTrue);
	CFDictionarySetValue(q, kSecMatchLimit, kSecMatchLimitOne);
	CFTypeRef res = NULL;
	OSStatus st = SecItemCopyMatching(q, &res);
	CFRelease(q);
	if (st != errSecSuccess) {
		return st;
	}
	CFDataRef d = (CFDataRef)res;
	CFIndex n = CFDataGetLength(d);
	*out = malloc(n > 0 ? n : 1);
	CFDataGetBytes(d, CFRangeMake(0, n), (UInt8 *)*out);
	*outLen = (int)n;
	CFRelease(res);
	return errSecSuccess;
}

static OSStatus kcSet(const char *service, const char *account, const char *value, int valueLen) {
	CFMutableDictionaryRef q = kcQuery(service, account);
	if (q == NULL) {
		return errSecParam;
	}
	CFDataRef data = CFDataCreate(kCFAllocatorDefault, (const UInt8 *)value, valueLen);
	CFMutableDictionaryRef upd = CFDictionaryCreateMutable(kCFAllocatorDefault, 0,
		&kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
	CFDictionarySetValue(upd, kSecValueData, data);
	OSStatus st = SecItemUpdate(q, upd);
	if (st == errSecItemNotFound) {
		CFMutableDictionaryRef add = CFDictionaryCreateMutableCopy(kCFAllocatorDefault, 0, q);
		CFDictionarySetValue(add, kSecValueData, data);
		st = SecItemAdd(add, NULL);
		CFRelease(add);
		// Another goroutine or app instance added it between the two calls.
		if (st == errSecDuplicateItem) {
			st = SecItemUpdate(q, upd);
		}
	}
	CFRelease(upd);
	CFRelease(q);
	CFRelease(data);
	return st;
}

static OSStatus kcDelete(const char *service, const char *account) {
	CFMutableDictionaryRef q = kcQuery(service, account);
	if (q == NULL) {
		return errSecParam;
	}
	OSStatus st = SecItemDelete(q);
	CFRelease(q);
	return st;
}

// kcAccount returns the account of item i, or NULL when it is missing or not a string (items made by other tools).
static CFStringRef kcAccount(CFArrayRef items, CFIndex i) {
	CFTypeRef a = CFDictionaryGetValue(CFArrayGetValueAtIndex(items, i), kSecAttrAccount);
	return a != NULL && CFGetTypeID(a) == CFStringGetTypeID() ? (CFStringRef)a : NULL;
}

// kcAccounts returns the account names of all items of the service, each NUL-terminated.
static OSStatus kcAccounts(const char *service, char **out, int *outLen) {
	CFMutableDictionaryRef q = kcQuery(service, NULL);
	if (q == NULL) {
		return errSecParam;
	}
	CFDictionarySetValue(q, kSecReturnAttributes, kCFBooleanTrue);
	CFDictionarySetValue(q, kSecMatchLimit, kSecMatchLimitAll);
	CFTypeRef res = NULL;
	OSStatus st = SecItemCopyMatching(q, &res);
	CFRelease(q);
	if (st != errSecSuccess) {
		return st;
	}
	CFArrayRef items = (CFArrayRef)res;
	CFIndex count = CFArrayGetCount(items);
	CFIndex cap = 1, used = 0;
	for (CFIndex i = 0; i < count; i++) {
		CFStringRef a = kcAccount(items, i);
		if (a != NULL) {
			cap += CFStringGetMaximumSizeForEncoding(CFStringGetLength(a), kCFStringEncodingUTF8) + 1;
		}
	}
	char *buf = malloc(cap);
	for (CFIndex i = 0; i < count; i++) {
		CFStringRef a = kcAccount(items, i);
		if (a != NULL && CFStringGetCString(a, buf + used, cap - used, kCFStringEncodingUTF8)) {
			used += strlen(buf + used) + 1;
		}
	}
	CFRelease(res);
	*out = buf;
	*outLen = (int)used;
	return errSecSuccess;
}

static char *kcErrorMessage(OSStatus st) {
	CFStringRef msg = SecCopyErrorMessageString(st, NULL);
	if (msg == NULL) {
		return NULL;
	}
	CFIndex cap = CFStringGetMaximumSizeForEncoding(CFStringGetLength(msg), kCFStringEncodingUTF8) + 1;
	char *buf = malloc(cap);
	if (!CFStringGetCString(msg, buf, cap, kCFStringEncodingUTF8)) {
		buf[0] = 0;
	}
	CFRelease(msg);
	return buf;
}
*/
import "C"

import (
	"bytes"
	"fmt"
	"unsafe"
)

// keychainService is the service name of the app's generic password items; the account is the secret key.
const keychainService = "nl.bigbridge.dbviewer"

// keychainSecrets stores secrets as generic passwords in the login keychain (legacy file-based keychain).
type keychainSecrets struct {
	service string
}

func keychainErr(op string, st C.OSStatus) error {
	msg := ""
	if p := C.kcErrorMessage(st); p != nil {
		msg = C.GoString(p)
		C.free(unsafe.Pointer(p))
	}
	if msg == "" {
		return fmt.Errorf("Keychain %s failed: OSStatus %d", op, int(st))
	}
	return fmt.Errorf("Keychain %s failed: %s (OSStatus %d)", op, msg, int(st))
}

func (k *keychainSecrets) Get(key string) (string, bool, error) {
	svc, acc := C.CString(k.service), C.CString(key)
	defer C.free(unsafe.Pointer(svc))
	defer C.free(unsafe.Pointer(acc))
	var out *C.char
	var n C.int
	st := C.kcGet(svc, acc, &out, &n)
	if st == C.errSecItemNotFound {
		return "", false, nil
	}
	if st != C.errSecSuccess {
		return "", false, keychainErr("read", st)
	}
	defer C.free(unsafe.Pointer(out))
	return C.GoStringN(out, n), true, nil
}

func (k *keychainSecrets) Set(key, value string) error {
	svc, acc := C.CString(k.service), C.CString(key)
	defer C.free(unsafe.Pointer(svc))
	defer C.free(unsafe.Pointer(acc))
	// CString would cut the value at a NUL byte; pass the bytes with an explicit length.
	val := C.CBytes([]byte(value))
	defer C.free(val)
	if st := C.kcSet(svc, acc, (*C.char)(val), C.int(len(value))); st != C.errSecSuccess {
		return keychainErr("write", st)
	}
	return nil
}

func (k *keychainSecrets) Delete(key string) error {
	svc, acc := C.CString(k.service), C.CString(key)
	defer C.free(unsafe.Pointer(svc))
	defer C.free(unsafe.Pointer(acc))
	if st := C.kcDelete(svc, acc); st != C.errSecSuccess && st != C.errSecItemNotFound {
		return keychainErr("delete", st)
	}
	return nil
}

func (k *keychainSecrets) Keys() ([]string, error) {
	svc := C.CString(k.service)
	defer C.free(unsafe.Pointer(svc))
	var out *C.char
	var n C.int
	st := C.kcAccounts(svc, &out, &n)
	if st == C.errSecItemNotFound {
		return nil, nil
	}
	if st != C.errSecSuccess {
		return nil, keychainErr("list", st)
	}
	defer C.free(unsafe.Pointer(out))
	var keys []string
	for _, b := range bytes.Split(C.GoBytes(unsafe.Pointer(out), n), []byte{0}) {
		if len(b) > 0 {
			keys = append(keys, string(b))
		}
	}
	return keys, nil
}

// All reads each item on its own: the legacy keychain rejects kSecReturnData with kSecMatchLimitAll.
func (k *keychainSecrets) All() (map[string]string, error) {
	keys, err := k.Keys()
	if err != nil {
		return nil, err
	}
	m := make(map[string]string, len(keys))
	for _, key := range keys {
		v, ok, err := k.Get(key)
		if err != nil {
			return nil, err
		}
		if ok {
			m[key] = v
		}
	}
	return m, nil
}
