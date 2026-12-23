//! Naming and loading for "one PDDB key per record" storage.
//!
//! Many small records (contacts, saved codes, notes) are best stored one per
//! key: delete really deletes, a corrupt record affects only itself, and each
//! record stays in the basis it was created in. Keys are `<prefix><16 hex>`,
//! named from fail-closed entropy so two devices never collide and no counter
//! has to be stored. The Xous side is `precursor_appkit::store::Store::load_records`.

use crate::entropy::{Entropy, EntropyError};

/// A fresh random record key: `prefix` followed by 16 lowercase hex digits.
pub fn new_key<E: Entropy + ?Sized>(prefix: &str, e: &mut E) -> Result<String, EntropyError> {
    let hi = e.try_u32()?;
    let lo = e.try_u32()?;
    Ok(format!("{prefix}{hi:08x}{lo:08x}"))
}

/// A fresh key not already in `taken`. Retries a few times so a duplicate
/// draw can't silently overwrite a record (round-1b planner/budget caught
/// this in tests with a re-seeded RNG); a source that keeps repeating is
/// reported as failed.
pub fn fresh_key<E: Entropy + ?Sized>(
    prefix: &str,
    e: &mut E,
    taken: impl Fn(&str) -> bool,
) -> Result<String, EntropyError> {
    for _ in 0..8 {
        let k = new_key(prefix, e)?;
        if !taken(&k) {
            return Ok(k);
        }
    }
    Err(EntropyError)
}

/// True if `name` was produced by [`new_key`] with this prefix. Lets a
/// dictionary also hold settings keys without them being parsed as records.
pub fn is_key(prefix: &str, name: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Result of loading every record in a dictionary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded<T> {
    /// `(key, record, basis)` for each record that parsed.
    pub items: Vec<(String, T, Option<String>)>,
    /// Records that exist but couldn't be read or parsed. Show this count and
    /// never overwrite those keys: they may be from a newer app version.
    pub unreadable: usize,
}

impl<T> Default for Loaded<T> {
    fn default() -> Self { Self { items: Vec::new(), unreadable: 0 } }
}

/// Ending of the spare key a save goes to first. Not for names of your own.
pub const SPARE: &str = "~new";

pub fn spare_name(key: &str) -> String { format!("{key}{SPARE}") }

/// `bytes` with a length and checksum behind them, so that [`unseal`] can tell a
/// whole one from one that was cut short.
pub fn seal(bytes: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(bytes.len() + 12);
    v.extend_from_slice(bytes);
    v.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    v.extend_from_slice(&fnv64(bytes).to_le_bytes());
    v
}

/// What was sealed, or `None` if any of it is missing or wrong.
pub fn unseal(v: &[u8]) -> Option<&[u8]> {
    let (bytes, tail) = v.split_at(v.len().checked_sub(12)?);
    let same = tail[..4] == (bytes.len() as u32).to_le_bytes() && tail[4..] == fnv64(bytes).to_le_bytes();
    same.then_some(bytes)
}

/// FNV-1a. Finds accidents, not forgeries.
fn fnv64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entropy::testing::{Broken, Seq};

    #[test]
    fn new_key_format_and_fail_closed() {
        let k = new_key("c.", &mut Seq(vec![0xdead_beef, 0x0000_0001], 0)).unwrap();
        assert_eq!(k, "c.deadbeef00000001");
        assert!(is_key("c.", &k));
        assert_eq!(new_key("c.", &mut Broken), Err(EntropyError));
    }

    #[test]
    fn fresh_key_skips_taken_and_rejects_stuck_source() {
        let mut e = Seq(vec![1, 1, 2, 2], 0);
        let k = fresh_key("r.", &mut e, |k| k == "r.0000000100000001").unwrap();
        assert_eq!(k, "r.0000000200000002");
        let stuck = crate::entropy::testing::Stuck(7);
        let mut stuck = stuck;
        assert_eq!(fresh_key("r.", &mut stuck, |_| true), Err(EntropyError));
    }

    #[test]
    fn is_key_rejects_other_names() {
        assert!(!is_key("c.", "settings"));
        assert!(!is_key("c.", "c.DEADBEEF00000001"));
        assert!(!is_key("c.", "c.deadbeef"));
        assert!(!is_key("c.", "x.deadbeef00000001"));
        assert!(is_key("", "0123456789abcdef"));
    }

    #[test]
    fn a_sealed_value_survives_whole_or_not_at_all() {
        for len in [0usize, 1, 12, 300] {
            let v: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
            let s = seal(&v);
            assert_eq!(unseal(&s), Some(&v[..]));
            for cut in 0..s.len() {
                assert_eq!(unseal(&s[..cut]), None, "{len} cut at {cut}");
                let mut bad = s.clone();
                bad[cut] ^= 0x10;
                assert_eq!(unseal(&bad), None, "{len} changed at {cut}");
                let mut blank = s.clone();
                blank[cut..].fill(0);
                assert!(unseal(&blank).is_none_or(|b| b == v), "{len} blank from {cut}");
            }
        }
        assert_eq!(unseal(&[0; 40]), None);
        assert_eq!(unseal(&[0xff; 40]), None);
    }
}
