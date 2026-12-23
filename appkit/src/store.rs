//! JSON records in the PDDB, done correctly.
//!
//! Facts about the PDDB this module is built around (xous-core `services/pddb`):
//! * `PddbKey` has **no** `set_len`/truncate. Writing a shorter value over a
//!   longer one leaves the old tail in place. The only correct update is
//!   `delete_key` then recreate — which is what upstream `apps/vault` does.
//! * With `basis_name = None`, reads see the union of all open bases, and a
//!   **new** key is created in the most recently opened basis. An existing key
//!   lives in exactly one basis; [`Store::save`] rewrites it *in that basis*, so
//!   data never migrates between bases behind the user's back.
//! * When the user locks or unlocks a basis, every cached value may be stale or
//!   may belong to a basis that just closed. Call [`watch_bases`] once and reload
//!   your cache when its message arrives. Do not cache secrets across that event.
//! * Only one program at a time can list keys; the others get `PermissionDenied`.
//!   [`Store::keys`] waits its turn. If it still fails, that is not an empty
//!   dictionary: say so, and don't write.
//! * Errors are `std::io::Error`. `NotFound` is a normal "no record yet".

use std::io::{ErrorKind, Read, Write};

use precursor_appkit_core::records::{seal, spare_name, unseal, SPARE};
use serde::{de::DeserializeOwned, Serialize};

/// Longest key name the PDDB takes.
const MAX_KEY: usize = 94;
/// How often, and how far apart, to ask for the keys while another program lists its own.
const LIST_TRIES: u32 = 20;
const LIST_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

pub type Result<T> = std::io::Result<T>;

/// A dictionary of JSON records.
pub struct Store {
    pddb: pddb::Pddb,
    dict: String,
}

impl Store {
    /// Open a store on `dict`. Blocks until the PDDB is mounted (the user has
    /// entered their PIN), so call it from `main` before loading state.
    pub fn open(dict: &str) -> Self {
        let pddb = pddb::Pddb::new();
        pddb.is_mounted_blocking();
        let store = Self { pddb, dict: dict.to_string() };
        if let Err(e) = store.recover() {
            log::warn!("couldn't tidy up {}: {:?}", dict, e.kind());
        }
        store
    }

    /// Load a record. `Ok(None)` if it doesn't exist; `Err` if it exists but
    /// can't be read or parsed — in that case do **not** overwrite it blindly.
    pub fn load<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        match self.read_bytes(key)? {
            None => Ok(None),
            Some(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string())),
        }
    }

    /// Load a record or fall back to `T::default()` when it's missing. Parse
    /// errors are still returned so a corrupt record is never silently replaced.
    pub fn load_or_default<T: DeserializeOwned + Default>(&self, key: &str) -> Result<T> {
        Ok(self.load(key)?.unwrap_or_default())
    }

    /// Raw read of a whole key. `Ok(None)` if missing.
    pub fn read_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> { self.read_raw(key) }

    fn read_raw(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let mut k = match self.pddb.get(&self.dict, key, None, false, false, None, None::<fn()>) {
            Ok(k) => k,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let len = k.attributes().map(|a| a.len).unwrap_or(0);
        let mut buf = Vec::with_capacity(len);
        k.read_to_end(&mut buf)?;
        if buf.len() > len {
            buf.truncate(len);
        }
        Ok(Some(buf))
    }

    /// Save a record, replacing any previous value completely.
    pub fn save<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        let bytes =
            serde_json::to_vec(value).map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        self.write_bytes(key, &bytes)
    }

    /// Replace a key's bytes, in the basis it lives in. New keys go to the most
    /// recently opened basis (shown by [`Store::target_basis`]).
    ///
    /// Safe against the battery running out halfway: the new bytes first go to a
    /// spare key with a checksum, and only then replace the old ones. Whatever the
    /// moment, the next [`Store::open`] or read finds the old value or the new one.
    pub fn write_bytes(&self, key: &str, bytes: &[u8]) -> Result<()> {
        let basis = self.basis_of(key)?;
        let spare = spare_name(key);
        // Too long a name for a spare.
        if spare.len() > MAX_KEY {
            return self.put(key, basis.as_deref(), basis.is_some(), bytes);
        }
        // Normally there is no spare. If there is, finish that save first.
        let left = self.basis_of(&spare)?.is_some();
        if left {
            self.recover()?;
        }
        self.put(&spare, basis.as_deref(), false, &seal(bytes))?;
        self.put(key, basis.as_deref(), basis.is_some(), bytes)?;
        // No sync: a spare that comes back is the same as what was just written.
        self.pddb.delete_key(&self.dict, &spare, basis.as_deref())
    }

    /// Delete and recreate, the only way to shorten a key, and write it out.
    fn put(&self, key: &str, basis: Option<&str>, exists: bool, bytes: &[u8]) -> Result<()> {
        if exists {
            self.pddb.delete_key(&self.dict, key, basis)?;
        }
        let mut k = self.pddb.get(&self.dict, key, basis, true, true, Some(bytes.len().max(1)), None::<fn()>)?;
        k.write_all(bytes)?;
        drop(k);
        self.pddb.sync()
    }

    /// Finish or undo a save that was cut short.
    fn recover(&self) -> Result<()> {
        for spare in self.list()?.iter().filter(|k| k.ends_with(SPARE)) {
            let Some(basis) = self.basis_of(spare)? else { continue };
            if let Some(bytes) = self.read_raw(spare)?.as_deref().and_then(unseal) {
                log::info!("finishing a save that was cut short");
                let key = &spare[..spare.len() - SPARE.len()];
                self.put(key, Some(&basis), self.basis_of(key)?.is_some(), bytes)?;
            }
            self.pddb.delete_key(&self.dict, spare, Some(&basis))?;
            self.pddb.sync()?;
        }
        Ok(())
    }

    /// Delete a record. Missing keys are not an error.
    pub fn delete(&self, key: &str) -> Result<()> {
        match self.basis_of(key)? {
            Some(b) => {
                self.pddb.delete_key(&self.dict, key, Some(&b))?;
                self.pddb.sync()
            }
            None => Ok(()),
        }
    }

    /// Names of all keys in the dictionary (union view). Empty if the dict doesn't exist.
    pub fn keys(&self) -> Result<Vec<String>> {
        // A basis opened since `open` may hold a save that was cut short.
        self.recover()?;
        Ok(self.list()?.into_iter().filter(|k| !k.ends_with(SPARE)).collect())
    }

    /// Every key, spares too. The PDDB lists keys for one program at a time and
    /// turns the others away, so ask again for up to two seconds.
    fn list(&self) -> Result<Vec<String>> {
        let mut left = LIST_TRIES;
        loop {
            match self.pddb.list_keys(&self.dict, None) {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) if e.kind() == ErrorKind::PermissionDenied && left > 1 => {
                    left -= 1;
                    std::thread::sleep(LIST_WAIT);
                }
                done => return done,
            }
        }
    }

    /// Which basis holds `key`, if it exists.
    pub fn basis_of(&self, key: &str) -> Result<Option<String>> {
        match self.pddb.get(&self.dict, key, None, false, false, None, None::<fn()>) {
            Ok(k) => Ok(Some(k.attributes()?.basis)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Load every record whose key matches `prefix` (see
    /// `precursor_appkit_core::records`). Records that fail to read or parse
    /// are counted in `unreadable`, logged by key name only, and left alone.
    /// Call again when [`watch_bases`] fires.
    pub fn load_records<T, E: core::fmt::Debug>(
        &self,
        prefix: &str,
        parse: impl Fn(&[u8]) -> core::result::Result<T, E>,
    ) -> Result<precursor_appkit_core::records::Loaded<T>> {
        let mut out = precursor_appkit_core::records::Loaded::default();
        for name in self.keys()?.into_iter().filter(|n| precursor_appkit_core::records::is_key(prefix, n)) {
            match self.read_bytes(&name) {
                Ok(Some(bytes)) => match parse(&bytes) {
                    Ok(v) => {
                        let basis = self.basis_of(&name).ok().flatten();
                        out.items.push((name, v, basis));
                    }
                    Err(e) => {
                        log::warn!("record {} unreadable: {:?}", name, e);
                        out.unreadable += 1;
                    }
                },
                Ok(None) => {}
                Err(e) => {
                    log::warn!("couldn't read {}: {:?}", name, e.kind());
                    out.unreadable += 1;
                }
            }
        }
        Ok(out)
    }

    /// Write `bytes` as a new record under a fresh random key and return the
    /// key. Never reuses an existing key. Fails (writing nothing) if the
    /// entropy source fails or keeps repeating.
    pub fn create_record<E: precursor_appkit_core::entropy::Entropy + ?Sized>(
        &self,
        prefix: &str,
        entropy: &mut E,
        bytes: &[u8],
    ) -> Result<String> {
        // fresh_key retries on a collision so an existing record is never overwritten.
        let key = precursor_appkit_core::records::fresh_key(prefix, entropy, |k| {
            !matches!(self.basis_of(k), Ok(None))
        })
        .map_err(|_| std::io::Error::other("entropy source failed; record not created"))?;
        self.write_bytes(&key, bytes)?;
        Ok(key)
    }

    /// The basis new records will be written to. Show this to the user before
    /// saving anything sensitive.
    pub fn target_basis(&self) -> Option<String> { self.pddb.latest_basis() }

    pub fn dict(&self) -> &str { &self.dict }
}

/// Spawn a thread that sends `opcode` (non-blocking scalar) to `cid` every
/// time the set of open bases changes. On receipt, drop cached records and
/// reload them.
pub fn watch_bases(cid: xous::CID, opcode: usize) {
    std::thread::spawn(move || {
        let pddb = pddb::Pddb::new();
        loop {
            let open = pddb.monitor_basis(); // blocks until the basis list changes
            log::info!("basis set changed: {:?}", open);
            if xous::send_message(cid, xous::Message::new_scalar(opcode, open.len(), 0, 0, 0)).is_err() {
                break;
            }
        }
    });
}
