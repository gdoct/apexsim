//! Driver keys: what makes a driver profile's id (`Authenticate.driver_id`)
//! a proof rather than a claim.
//!
//! Each profile holds an Ed25519 key pair made on the player's machine
//! and never sent; the public half travels in `Authenticate.driver_key`.
//! The server answers with a random `AuthSuccess.key_challenge`, and the
//! client signs [`proof_message`] with its private key in
//! `ProveDriverKey`. Only then does the connection drive under the id.
//!
//! The first key a server sees for an id is that id's from then on (trust
//! on first use, `drivers.json` beside the records): a later connection
//! claiming the id with another key, or with none, drives without it, as a
//! client from before profiles does. No accounts and no service: a lost
//! install is a new driver.
//!
//! New bindings are limited: [`MAX_NEW_PER_MINUTE`] a minute across the
//! server and [`MAX_KEYS`] in all, so one client cannot claim ids by the
//! thousand before their owners connect. A proof past the limit drives
//! without its id, as a taken one does. `drivers.json` is written off the
//! caller's thread when there is a runtime, one write at a time.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tracing::{error, warn};
use uuid::Uuid;

/// New ids bound in any one minute, across the server.
pub const MAX_NEW_PER_MINUTE: usize = 30;
/// Ids a server keeps keys for.
pub const MAX_KEYS: usize = 100_000;
const MINUTE: Duration = Duration::from_secs(60);

/// What the signature covers, so a proof for one server's challenge and one
/// id is good for nothing else.
pub fn proof_message(challenge: &str, driver_id: Uuid) -> Vec<u8> {
    format!("apexsim driver key v1:{challenge}:{driver_id}").into_bytes()
}

/// A fresh challenge: 32 random bytes as hex.
pub fn challenge() -> String {
    crate::udp_seal::generate_key()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Whether `signature` (hex, 64 bytes) is `key`'s (hex, 32 bytes) over
/// [`proof_message`] for this challenge and id.
pub fn verify(key: &str, challenge: &str, driver_id: Uuid, signature: &str) -> bool {
    let (Some(key), Some(signature)) = (unhex(key), unhex(signature)) else {
        return false;
    };
    if key.len() != 32 || signature.len() != 64 {
        return false;
    }
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(&proof_message(challenge, driver_id), &signature)
        .is_ok()
}

/// What [`DriverKeys::bind`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    /// The id had no key yet: it is this one's now.
    New,
    /// The id's own key.
    Known,
    /// The id belongs to another key on this server, or the server takes
    /// no new key just now (the limits above): it is not this one's.
    Taken,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DriversFile {
    version: u32,
    /// Driver id -> its public key, hex.
    keys: BTreeMap<Uuid, String>,
}

#[derive(Default)]
struct Inner {
    keys: BTreeMap<Uuid, String>,
    path: Option<PathBuf>,
    /// When the ids of the last minute were bound, oldest first.
    recent: std::collections::VecDeque<Instant>,
}

/// Each driver id's key. Shared, cheap to clone; the default is empty and
/// kept in memory only.
#[derive(Clone, Default)]
pub struct DriverKeys {
    inner: Arc<RwLock<Inner>>,
    /// Held across a write of `drivers.json`, so writes never interleave
    /// and the last one holds the newest keys.
    writing: Arc<Mutex<()>>,
}

impl DriverKeys {
    /// Load `path` (a missing file is empty) and keep writing there. A
    /// corrupt one is logged and moved aside to `drivers.json.corrupt`,
    /// never written over: its keys can be put back by hand.
    pub fn open(&self, path: impl Into<PathBuf>) {
        let path = path.into();
        let keys = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<DriversFile>(&text) {
                Ok(file) => file.keys,
                Err(e) => {
                    let mut aside = path.as_os_str().to_os_string();
                    aside.push(".corrupt");
                    let aside = PathBuf::from(aside);
                    let fate = match std::fs::rename(&path, &aside) {
                        Ok(()) => format!("moved to {}", aside.display()),
                        Err(e) => format!("left in place ({e})"),
                    };
                    error!(
                        "Driver keys {} are not readable ({}); starting with none, the file {}",
                        path.display(),
                        e,
                        fate
                    );
                    BTreeMap::new()
                }
            },
            Err(_) => BTreeMap::new(),
        };
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.keys = keys;
        inner.path = Some(path);
    }

    /// The key an id is bound to, if any.
    pub fn key_of(&self, driver_id: Uuid) -> Option<String> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys
            .get(&driver_id)
            .cloned()
    }

    /// Bind `driver_id` to `key` unless another key has it. Call only with a
    /// key whose proof checked out.
    pub fn bind(&self, driver_id: Uuid, key: &str) -> Binding {
        let key = key.to_ascii_lowercase();
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        match inner.keys.get(&driver_id) {
            Some(known) if *known == key => return Binding::Known,
            Some(_) => return Binding::Taken,
            None => {}
        }
        let now = Instant::now();
        while inner
            .recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= MINUTE)
        {
            inner.recent.pop_front();
        }
        if inner.recent.len() >= MAX_NEW_PER_MINUTE || inner.keys.len() >= MAX_KEYS {
            warn!(
                "Driver {} not bound to its key: {} new ids this minute, {} in all",
                driver_id,
                inner.recent.len(),
                inner.keys.len()
            );
            return Binding::Taken;
        }
        inner.recent.push_back(now);
        inner.keys.insert(driver_id, key);
        let saving = inner.path.is_some();
        drop(inner);
        if saving {
            self.save_soon();
        }
        Binding::New
    }

    /// Write `drivers.json` on the blocking pool when there is a runtime
    /// (a bind comes from a connection's task), else here.
    fn save_soon(&self) {
        let this = self.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(move || this.save());
            }
            Err(_) => this.save(),
        }
    }

    /// Write the keys as they are now, beside and renamed.
    fn save(&self) {
        let _one_at_a_time = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let (path, file) = {
            let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let Some(path) = inner.path.clone() else {
                return;
            };
            let file = DriversFile {
                version: 1,
                keys: inner.keys.clone(),
            };
            (path, file)
        };
        match serde_json::to_vec_pretty(&file) {
            Ok(bytes) => {
                let tmp = path.with_extension("json.tmp");
                if let Err(e) =
                    std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, &path))
                {
                    warn!("Cannot write driver keys {}: {e}", path.display());
                }
            }
            Err(e) => warn!("Cannot encode driver keys: {e}"),
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn key_pair(seed: u8) -> ring::signature::Ed25519KeyPair {
        ring::signature::Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap()
    }

    #[test]
    fn a_proof_holds_for_its_own_challenge_and_id_only() {
        let pair = key_pair(1);
        let key = hex(pair.public_key().as_ref());
        let id = Uuid::from_u128(7);
        let sig = hex(pair.sign(&proof_message("abcd", id)).as_ref());
        assert!(verify(&key, "abcd", id, &sig));
        assert!(!verify(&key, "abce", id, &sig), "another challenge");
        assert!(
            !verify(&key, "abcd", Uuid::from_u128(8), &sig),
            "another id"
        );
        let other = hex(key_pair(2).public_key().as_ref());
        assert!(!verify(&other, "abcd", id, &sig), "another key");
        assert!(!verify(&key, "abcd", id, "00"), "not a signature");
        assert!(!verify("zz", "abcd", id, &sig), "not a key");
    }

    /// The client's OpenSSL signs the same bytes (Ed25519 is deterministic):
    /// `ApexSim.Net.DriverKey` pins this pair too.
    #[test]
    fn a_known_seed_signs_a_known_proof() {
        let pair = key_pair(3);
        let id = Uuid::from_u128(7);
        let key = hex(pair.public_key().as_ref());
        let sig = hex(pair.sign(&proof_message("abcd", id)).as_ref());
        assert_eq!(
            key,
            "ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1"
        );
        assert_eq!(
            sig,
            "d1d7215720771c6c9167b0b43456f67e3c1a0f153d1b031d0ced996beb0bcc61\
             32bca87bbeb7dc859a69a70e34785e08d38dbaac09b880890ceeae6a28fdf707"
        );
        assert!(verify(&key, "abcd", id, &sig));
    }

    #[test]
    fn the_first_key_keeps_the_id_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("apexsim-drivers-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("drivers.json");
        let id = Uuid::from_u128(42);
        let keys = DriverKeys::default();
        keys.open(&path);
        assert_eq!(keys.bind(id, "AA11"), Binding::New);
        assert_eq!(keys.bind(id, "aa11"), Binding::Known);
        assert_eq!(keys.bind(id, "bb22"), Binding::Taken);
        let again = DriverKeys::default();
        again.open(&path);
        assert_eq!(again.key_of(id).as_deref(), Some("aa11"));
        assert_eq!(again.bind(id, "bb22"), Binding::Taken);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One client cannot claim ids by the thousand: past the minute's
    /// limit a new id is not bound, while a known one still is.
    #[test]
    fn new_bindings_are_limited_per_minute() {
        let keys = DriverKeys::default();
        for n in 0..MAX_NEW_PER_MINUTE {
            assert_eq!(keys.bind(Uuid::from_u128(n as u128), "aa"), Binding::New);
        }
        let late = Uuid::from_u128(1_000_000);
        assert_eq!(keys.bind(late, "aa"), Binding::Taken);
        assert!(keys.key_of(late).is_none());
        assert_eq!(keys.bind(Uuid::from_u128(0), "aa"), Binding::Known);
    }

    /// A drivers.json that does not parse is moved aside, not written over.
    #[test]
    fn a_corrupt_file_is_kept_aside() {
        let dir = std::env::temp_dir().join(format!("apexsim-drivers-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("drivers.json");
        std::fs::write(&path, "{ not json").unwrap();
        let keys = DriverKeys::default();
        keys.open(&path);
        assert!(keys.is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.join("drivers.json.corrupt")).unwrap(),
            "{ not json"
        );
        keys.bind(Uuid::from_u128(1), "aa");
        assert!(std::fs::read_to_string(&path).unwrap().contains("aa"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
