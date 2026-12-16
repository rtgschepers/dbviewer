//! Secret backends: `secrets.json` everywhere, and in macOS release builds one Keychain item
//! that holds every secret (same item and format as the Go build).
use crate::error::Result;
use crate::store::Secrets;
use crate::util::internal;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

/// Stores connection secrets by key (`conn:{id}:{kind}`, `sshkey:{path}`).
pub(crate) trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;
    /// Lists the stored keys without reading values (cheaper than `all` in the Keychain).
    fn keys(&self) -> Result<Vec<String>>;
    #[allow(dead_code)]
    fn all(&self) -> Result<BTreeMap<String, String>>;
}

/// Picks the backend for `dir`; only signed release builds keep Keychain access across rebuilds.
pub(crate) fn open(dir: &Path) -> Box<dyn SecretStore> {
    #[cfg(all(target_os = "macos", not(debug_assertions), not(test)))]
    {
        let s = BlobSecrets::new(keychain::Keychain {
            service: keychain::SERVICE.into(),
        });
        if let Err(e) = migrate_file_secrets(&Secrets::new(dir), &s) {
            eprintln!("dbviewer: secrets migration: {e}");
        }
        Box::new(s)
    }
    #[cfg(not(all(target_os = "macos", not(debug_assertions), not(test))))]
    {
        Box::new(Secrets::new(dir))
    }
}

/// Removes the file only after every entry reached `dst`, so a failed run is retried on the next start.
#[cfg_attr(not(all(target_os = "macos", not(debug_assertions))), allow(dead_code))]
pub(crate) fn migrate_file_secrets(src: &Secrets, dst: &dyn SecretStore) -> Result<()> {
    if !src.path.exists() {
        return Ok(());
    }
    let m = src
        .all()
        .map_err(|e| internal(format!("read {}: {e}", src.path.display())))?;
    let mut failed = BTreeMap::new();
    let mut first_err = None;
    for (k, v) in &m {
        if let Err(e) = dst.set(k, v) {
            failed.insert(k.clone(), v.clone());
            first_err.get_or_insert(e);
        }
    }
    if let Some(e) = first_err {
        // keep only the failed entries, so a retry can't bring back values changed or deleted since
        if failed.len() < m.len() {
            let _g = src.mu.lock().unwrap();
            let _ = src.save(&failed);
        }
        return Err(internal(format!(
            "{} of {} secrets not moved to the Keychain, kept in {}: {e}",
            failed.len(),
            m.len(),
            src.path.display()
        )));
    }
    match std::fs::remove_file(&src.path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// One item for all secrets

/// Raw key of the single item that holds every secret; it can't clash with conn:/sshkey: keys.
pub(crate) const BLOB_ACCOUNT: &str = "secrets";

/// Returned by `keys` until the blob was read, so listing connections never waits on a Keychain prompt.
pub(crate) const BLOB_NOT_READ: &str = "saved passwords not read yet";

/// Keeps all secrets as one JSON item in `raw`, so one Keychain approval covers every connection.
/// Items stored per key by older builds move into it when first read.
pub(crate) struct BlobSecrets<R: SecretStore> {
    raw: R,
    /// None until the blob has been read.
    cache: Mutex<Option<BTreeMap<String, String>>>,
}

type Cache = Option<BTreeMap<String, String>>;

#[cfg_attr(not(all(target_os = "macos", not(debug_assertions))), allow(dead_code))]
impl<R: SecretStore> BlobSecrets<R> {
    pub(crate) fn new(raw: R) -> Self {
        BlobSecrets {
            raw,
            cache: Mutex::new(None),
        }
    }

    fn reserved() -> crate::error::Error {
        internal(format!("key {BLOB_ACCOUNT:?} is reserved"))
    }

    /// Reads the stored blob without touching the cache.
    fn read(&self) -> Result<BTreeMap<String, String>> {
        match self.raw.get(BLOB_ACCOUNT)? {
            // refuse to go on rather than overwrite a damaged blob and lose every secret in it
            Some(v) if !v.is_empty() => serde_json::from_str(&v)
                .map_err(|e| internal(format!("Saved passwords are damaged: {e}"))),
            _ => Ok(BTreeMap::new()),
        }
    }

    /// Rereads the blob before a change, so a second app instance's writes aren't overwritten.
    fn refresh<'a>(&self, cache: &'a mut Cache) -> Result<&'a mut BTreeMap<String, String>> {
        Ok(cache.insert(self.read()?))
    }

    /// Stores `next` and only then makes it the cache, so a failed write leaves the cache as it was.
    fn write(&self, cache: &mut Cache, next: BTreeMap<String, String>) -> Result<()> {
        let data = serde_json::to_string(&next).map_err(|e| internal(e.to_string()))?;
        self.raw.set(BLOB_ACCOUNT, &data)?;
        *cache = Some(next);
        Ok(())
    }

    /// Deletes per-key items already copied into the blob; the blob value wins, so a failure is only logged.
    fn drop_legacy<'a>(&self, keys: impl IntoIterator<Item = &'a String>) {
        for k in keys {
            if let Err(e) = self.raw.delete(k) {
                eprintln!("dbviewer: delete old Keychain item {k}: {e}");
            }
        }
    }
}

impl<R: SecretStore> SecretStore for BlobSecrets<R> {
    fn get(&self, key: &str) -> Result<Option<String>> {
        let mut cache = self.cache.lock().unwrap();
        if cache.is_none() {
            self.refresh(&mut cache)?;
        }
        if let Some(v) = cache.as_ref().and_then(|m| m.get(key)) {
            return Ok(Some(v.clone()));
        }
        if key == BLOB_ACCOUNT {
            return Ok(None);
        }
        if let Some(v) = self.refresh(&mut cache)?.get(key) {
            return Ok(Some(v.clone()));
        }
        let Some(v) = self.raw.get(key)? else {
            return Ok(None);
        };
        let mut next = cache.clone().unwrap_or_default();
        next.insert(key.to_string(), v.clone());
        // the value was read, so return it even when moving it fails; the next get tries again
        if let Err(e) = self.write(&mut cache, next) {
            eprintln!("dbviewer: move {key} to the shared Keychain item: {e}");
            return Ok(Some(v));
        }
        self.drop_legacy([&key.to_string()]);
        Ok(Some(v))
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        if key == BLOB_ACCOUNT {
            return Err(Self::reserved());
        }
        let mut cache = self.cache.lock().unwrap();
        let mut next = self.refresh(&mut cache)?.clone();
        next.insert(key.to_string(), value.to_string());
        self.write(&mut cache, next)?;
        self.drop_legacy([&key.to_string()]);
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        if key == BLOB_ACCOUNT {
            return Err(Self::reserved());
        }
        let mut cache = self.cache.lock().unwrap();
        // old item first: if it stays behind, a later get would move its value back into the blob
        self.raw.delete(key)?;
        let current = self.refresh(&mut cache)?;
        if !current.contains_key(key) {
            return Ok(());
        }
        let mut next = current.clone();
        next.remove(key);
        self.write(&mut cache, next)
    }

    /// Fails until a get or set has read the blob; old items are listed by attributes, which never prompts.
    fn keys(&self) -> Result<Vec<String>> {
        let cache = self.cache.lock().unwrap();
        let Some(m) = cache.as_ref() else {
            return Err(internal(BLOB_NOT_READ));
        };
        let legacy = self.raw.keys()?;
        let mut keys: Vec<String> = m.keys().cloned().collect();
        keys.extend(
            legacy
                .into_iter()
                .filter(|k| !m.contains_key(k) && k != BLOB_ACCOUNT),
        );
        Ok(keys)
    }

    /// Moves every legacy item into the blob with a single write.
    fn all(&self) -> Result<BTreeMap<String, String>> {
        let mut cache = self.cache.lock().unwrap();
        let current = self.refresh(&mut cache)?.clone();
        let mut found = BTreeMap::new();
        for k in self.raw.keys()? {
            if current.contains_key(&k) || k == BLOB_ACCOUNT {
                continue;
            }
            if let Some(v) = self.raw.get(&k)? {
                found.insert(k, v);
            }
        }
        if found.is_empty() {
            return Ok(current);
        }
        let mut next = current;
        next.extend(found.clone());
        if let Err(e) = self.write(&mut cache, next.clone()) {
            eprintln!("dbviewer: move old Keychain items: {e}");
            return Ok(next);
        }
        self.drop_legacy(found.keys());
        Ok(next)
    }
}

// ---------------------------------------------------------------------------
// macOS Keychain

#[cfg(target_os = "macos")]
#[cfg_attr(debug_assertions, allow(dead_code))]
mod keychain {
    use super::SecretStore;
    use crate::error::Result;
    use crate::util::internal;
    use security_framework::base::Error as SecError;
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
    use security_framework::passwords;
    use std::collections::BTreeMap;

    /// Service name of the app's generic password items (as in the Go build); the account is the key.
    pub(crate) const SERVICE: &str = "nl.bigbridge.dbviewer";

    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    /// Generic passwords in the login keychain (the legacy file-based one, like the Go build).
    pub(crate) struct Keychain {
        pub(crate) service: String,
    }

    fn kc_err(op: &str, e: SecError) -> crate::error::Error {
        internal(format!("Keychain {op} failed: {e} (OSStatus {})", e.code()))
    }

    impl SecretStore for Keychain {
        fn get(&self, key: &str) -> Result<Option<String>> {
            match passwords::get_generic_password(&self.service, key) {
                Ok(b) => Ok(Some(String::from_utf8_lossy(&b).into_owned())),
                Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
                Err(e) => Err(kc_err("read", e)),
            }
        }

        fn set(&self, key: &str, value: &str) -> Result<()> {
            passwords::set_generic_password(&self.service, key, value.as_bytes())
                .map_err(|e| kc_err("write", e))
        }

        fn delete(&self, key: &str) -> Result<()> {
            match passwords::delete_generic_password(&self.service, key) {
                Err(e) if e.code() != ERR_SEC_ITEM_NOT_FOUND => Err(kc_err("delete", e)),
                _ => Ok(()),
            }
        }

        fn keys(&self) -> Result<Vec<String>> {
            let res = ItemSearchOptions::new()
                .class(ItemClass::generic_password())
                .service(&self.service)
                .load_attributes(true)
                .limit(Limit::All)
                .search();
            match res {
                Ok(items) => Ok(items
                    .iter()
                    .filter_map(|i| i.simplify_dict()?.remove("acct"))
                    .filter(|k| !k.is_empty())
                    .collect()),
                Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(Vec::new()),
                Err(e) => Err(kc_err("list", e)),
            }
        }

        /// Reads each item on its own: the legacy keychain rejects returning data for a match-all query.
        fn all(&self) -> Result<BTreeMap<String, String>> {
            let mut m = BTreeMap::new();
            for k in self.keys()? {
                if let Some(v) = self.get(&k)? {
                    m.insert(k, v);
                }
            }
            Ok(m)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::secret_key;
    use std::collections::HashMap;

    /// In-memory per-key store that counts reads and can refuse writes and deletes.
    #[derive(Default)]
    struct Raw {
        m: Mutex<BTreeMap<String, String>>,
        reads: Mutex<HashMap<String, usize>>,
        fail_set: Mutex<Vec<String>>,
        fail_delete: Mutex<bool>,
    }

    impl Raw {
        fn with(entries: &BTreeMap<String, String>) -> Raw {
            let r = Raw::default();
            *r.m.lock().unwrap() = entries.clone();
            r
        }
        fn val(&self, k: &str) -> Option<String> {
            self.m.lock().unwrap().get(k).cloned()
        }
        fn len(&self) -> usize {
            self.m.lock().unwrap().len()
        }
        fn reads(&self, k: &str) -> usize {
            self.reads.lock().unwrap().get(k).copied().unwrap_or(0)
        }
        fn put(&self, k: &str, v: &str) {
            self.m.lock().unwrap().insert(k.into(), v.into());
        }
    }

    impl SecretStore for &Raw {
        fn get(&self, key: &str) -> Result<Option<String>> {
            *self.reads.lock().unwrap().entry(key.into()).or_default() += 1;
            Ok(self.val(key))
        }
        fn set(&self, key: &str, value: &str) -> Result<()> {
            if self.fail_set.lock().unwrap().iter().any(|k| k == key) {
                return Err(internal("write refused"));
            }
            self.put(key, value);
            Ok(())
        }
        fn delete(&self, key: &str) -> Result<()> {
            if *self.fail_delete.lock().unwrap() {
                return Err(internal("delete refused"));
            }
            self.m.lock().unwrap().remove(key);
            Ok(())
        }
        fn keys(&self) -> Result<Vec<String>> {
            Ok(self.m.lock().unwrap().keys().cloned().collect())
        }
        fn all(&self) -> Result<BTreeMap<String, String>> {
            Ok(self.m.lock().unwrap().clone())
        }
    }

    fn sample() -> BTreeMap<String, String> {
        BTreeMap::from([
            (secret_key("a", "password"), "pw-a".to_string()),
            (secret_key("b", "ssh-password"), "ssh-b".to_string()),
            (
                "sshkey:/home/x/.ssh/id_ed25519".to_string(),
                "phrase".to_string(),
            ),
        ])
    }

    fn must_get(s: &dyn SecretStore, key: &str, want: &str) {
        assert_eq!(s.get(key).unwrap().as_deref(), Some(want), "get({key})");
    }

    fn sorted_keys(s: &dyn SecretStore) -> Vec<String> {
        let mut k = s.keys().unwrap();
        k.sort();
        k
    }

    fn temp_dir() -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("dbviewer-secrets-test-{}", crate::util::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn file_with(entries: &BTreeMap<String, String>) -> Secrets {
        let f = Secrets::new(&temp_dir());
        for (k, v) in entries {
            f.set(k, v).unwrap();
        }
        f
    }

    #[test]
    fn blob_round_trip() {
        let raw = Raw::default();
        let s = BlobSecrets::new(&raw);
        assert_eq!(s.get("missing").unwrap(), None);
        for (k, v) in sample() {
            s.set(&k, &v).unwrap();
        }
        assert!(
            raw.len() == 1 && raw.val(BLOB_ACCOUNT).is_some(),
            "raw should hold only the blob"
        );
        // a fresh instance reads the same values back from the blob, reading it once
        let before = raw.reads(BLOB_ACCOUNT);
        let s2 = BlobSecrets::new(&raw);
        for (k, v) in sample() {
            must_get(&s2, &k, &v);
        }
        assert_eq!(raw.reads(BLOB_ACCOUNT) - before, 1);
        s2.delete(&secret_key("a", "password")).unwrap();
        assert_eq!(
            BlobSecrets::new(&raw)
                .get(&secret_key("a", "password"))
                .unwrap(),
            None
        );
        assert_eq!(s2.all().unwrap().len(), sample().len() - 1);
    }

    #[test]
    fn blob_matches_go_format() {
        let raw = Raw::default();
        let s = BlobSecrets::new(&raw);
        s.set("conn:b:password", "y").unwrap();
        s.set("conn:a:password", "x\"").unwrap();
        // Go's json.Marshal of a map: compact, keys sorted
        assert_eq!(
            raw.val(BLOB_ACCOUNT).unwrap(),
            r#"{"conn:a:password":"x\"","conn:b:password":"y"}"#
        );
        raw.put(BLOB_ACCOUNT, r#"{"sshkey:/k":"p<q"}"#);
        must_get(&BlobSecrets::new(&raw), "sshkey:/k", "p<q");
    }

    #[test]
    fn blob_lazy_load() {
        let raw = Raw::default();
        let _s = BlobSecrets::new(&raw);
        assert_eq!(raw.reads(BLOB_ACCOUNT), 0, "constructor read the blob");
    }

    #[test]
    fn blob_moves_legacy_on_get() {
        let key = secret_key("a", "password");
        let raw = Raw::with(&BTreeMap::from([
            (key.clone(), "pw-a".into()),
            ("sshkey:/k".into(), "phrase".into()),
        ]));
        must_get(&BlobSecrets::new(&raw), &key, "pw-a");
        assert_eq!(
            raw.val(&key),
            None,
            "legacy item not deleted after the move"
        );
        assert!(
            raw.val("sshkey:/k").is_some(),
            "untouched legacy item removed"
        );
        must_get(&BlobSecrets::new(&raw), &key, "pw-a");
        assert_eq!(raw.reads(&key), 1);
    }

    #[test]
    fn blob_legacy_delete_failure_keeps_blob_value() {
        let key = secret_key("a", "password");
        let raw = Raw::with(&BTreeMap::from([(key.clone(), "pw-a".into())]));
        *raw.fail_delete.lock().unwrap() = true;
        let s = BlobSecrets::new(&raw);
        must_get(&s, &key, "pw-a");
        // blob wins over the leftover legacy item
        s.set(&key, "newer").unwrap();
        must_get(&BlobSecrets::new(&raw), &key, "newer");
    }

    #[test]
    fn blob_keys_before_read() {
        let raw = Raw::with(&BTreeMap::from([(
            secret_key("a", "password"),
            "pw-a".into(),
        )]));
        let s = BlobSecrets::new(&raw);
        assert_eq!(s.keys().unwrap_err().message, BLOB_NOT_READ);
        assert_eq!(raw.reads(BLOB_ACCOUNT), 0, "keys read the blob");
    }

    #[test]
    fn blob_second_instance_keeps_other_writes() {
        let (a, b) = (secret_key("a", "password"), secret_key("b", "password"));
        let raw = Raw::default();
        let (one, two) = (BlobSecrets::new(&raw), BlobSecrets::new(&raw));
        two.get("missing").unwrap(); // two caches the empty blob
        one.set(&a, "pw-a").unwrap();
        two.set(&b, "pw-b").unwrap();
        must_get(&two, &a, "pw-a");
        let fresh = BlobSecrets::new(&raw);
        must_get(&fresh, &a, "pw-a");
        must_get(&fresh, &b, "pw-b");
    }

    #[test]
    fn blob_delete_keeps_value_when_legacy_stays() {
        let key = secret_key("a", "password");
        let raw = Raw::with(&BTreeMap::from([(key.clone(), "old".into())]));
        *raw.fail_delete.lock().unwrap() = true;
        let s = BlobSecrets::new(&raw);
        s.set(&key, "new").unwrap();
        assert!(s.delete(&key).is_err());
        // the old item couldn't go, so the blob keeps the newer value instead of the old one coming back
        must_get(&BlobSecrets::new(&raw), &key, "new");
    }

    #[test]
    fn blob_keys_union() {
        let legacy = secret_key("a", "password");
        let raw = Raw::with(&BTreeMap::from([
            (legacy.clone(), "pw-a".into()),
            ("sshkey:/k".into(), "old".into()),
        ]));
        let s = BlobSecrets::new(&raw);
        s.set(&secret_key("b", "ssh-password"), "ssh-b").unwrap();
        raw.put("sshkey:/k", "stale"); // a leftover legacy copy of a blob key is listed once
        let mut want = vec![
            legacy.clone(),
            secret_key("b", "ssh-password"),
            "sshkey:/k".to_string(),
        ];
        want.sort();
        assert_eq!(sorted_keys(&s), want);
        assert_eq!(raw.reads(&legacy), 0, "keys read a legacy value");
    }

    #[test]
    fn blob_set_and_delete_clear_legacy() {
        let (a, b) = (secret_key("a", "password"), secret_key("b", "password"));
        let raw = Raw::with(&BTreeMap::from([
            (a.clone(), "old-a".into()),
            (b.clone(), "old-b".into()),
        ]));
        let s = BlobSecrets::new(&raw);
        s.set(&a, "new-a").unwrap();
        assert_eq!(raw.val(&a), None, "set left the legacy item");
        must_get(&s, &a, "new-a");
        s.delete(&b).unwrap();
        assert_eq!(raw.val(&b), None, "delete left the legacy item");
        assert_eq!(s.get(&b).unwrap(), None);
    }

    #[test]
    fn blob_failed_write_keeps_cache() {
        let key = secret_key("a", "password");
        let raw = Raw::default();
        let s = BlobSecrets::new(&raw);
        s.set(&key, "pw-a").unwrap();
        raw.fail_set.lock().unwrap().push(BLOB_ACCOUNT.into());
        assert!(s.set(&key, "changed").is_err());
        assert!(s.set("sshkey:/k", "phrase").is_err());
        assert!(s.delete(&key).is_err());
        must_get(&s, &key, "pw-a");
        assert_eq!(
            s.get("sshkey:/k").unwrap(),
            None,
            "failed set changed the cache"
        );
    }

    #[test]
    fn blob_invalid_json() {
        let raw = Raw::with(&BTreeMap::from([(
            BLOB_ACCOUNT.to_string(),
            "{not json".to_string(),
        )]));
        let s = BlobSecrets::new(&raw);
        assert!(s.get("x").is_err());
        assert!(s.set("x", "y").is_err());
        assert!(s.all().is_err());
        assert_eq!(
            raw.val(BLOB_ACCOUNT).as_deref(),
            Some("{not json"),
            "damaged blob was overwritten"
        );
    }

    #[test]
    fn blob_all_moves_legacy() {
        let raw = Raw::with(&sample());
        let s = BlobSecrets::new(&raw);
        let mut all = s.all().unwrap();
        assert_eq!(all, sample());
        assert_eq!(raw.len(), 1, "legacy items left");
        all.insert("extra".into(), "x".into()); // callers get a copy
        assert_eq!(s.get("extra").unwrap(), None);
    }

    #[test]
    fn blob_reserved_key() {
        let raw = Raw::default();
        let s = BlobSecrets::new(&raw);
        assert!(s.set(BLOB_ACCOUNT, "x").is_err());
        assert!(s.delete(BLOB_ACCOUNT).is_err());
        assert_eq!(s.get(BLOB_ACCOUNT).unwrap(), None);
        s.set("x", "y").unwrap();
        assert_eq!(
            sorted_keys(&s),
            vec!["x".to_string()],
            "keys lists the blob item"
        );
    }

    #[test]
    fn migrate_success() {
        let src = file_with(&sample());
        let dst = Raw::default();
        migrate_file_secrets(&src, &&dst).unwrap();
        assert_eq!(*dst.m.lock().unwrap(), sample());
        assert!(!src.path.exists(), "secrets.json not removed");
        // a second run without the file is a no-op
        migrate_file_secrets(&src, &&dst).unwrap();
        assert_eq!(dst.len(), sample().len());
    }

    #[test]
    fn migrate_partial_failure_keeps_file() {
        let (a, b) = (secret_key("a", "password"), secret_key("b", "ssh-password"));
        let src = file_with(&sample());
        let dst = Raw::default();
        dst.fail_set.lock().unwrap().push(b.clone());
        assert!(migrate_file_secrets(&src, &&dst).is_err());
        assert_eq!(
            src.all().unwrap(),
            BTreeMap::from([(b.clone(), "ssh-b".to_string())]),
            "secrets.json should keep only the failed entry"
        );
        // a value changed after the partial run must survive the retry
        dst.put(&a, "newer");
        dst.fail_set.lock().unwrap().clear();
        migrate_file_secrets(&src, &&dst).unwrap();
        assert_eq!(dst.len(), sample().len());
        assert_eq!(dst.val(&a).as_deref(), Some("newer"));
        assert!(!src.path.exists(), "secrets.json not removed after rerun");
    }

    #[test]
    fn migrate_unreadable_file_kept() {
        let src = Secrets::new(&temp_dir());
        std::fs::write(&src.path, "{not json").unwrap();
        assert!(migrate_file_secrets(&src, &&Raw::default()).is_err());
        assert!(src.path.exists(), "secrets.json removed");
    }

    #[test]
    fn migrate_no_file() {
        let src = Secrets::new(&temp_dir());
        let dst = Raw::default();
        migrate_file_secrets(&src, &&dst).unwrap();
        assert_eq!(dst.len(), 0);
    }

    #[test]
    fn file_keys() {
        let f = file_with(&sample());
        let mut keys = f.keys().unwrap();
        keys.sort();
        assert_eq!(keys, sample().into_keys().collect::<Vec<_>>());
    }

    #[test]
    fn migrate_into_blob() {
        let src = file_with(&sample());
        let raw = Raw::default();
        migrate_file_secrets(&src, &BlobSecrets::new(&raw)).unwrap();
        let s = BlobSecrets::new(&raw);
        for (k, v) in sample() {
            must_get(&s, &k, &v);
        }
    }
}
