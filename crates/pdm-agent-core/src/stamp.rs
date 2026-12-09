//! The PDM's stamp inside a design: which design a file is, so a check-in can refuse a file that is
//! another design copied over the checked-out one.
//!
//! - **What:** an opaque random id (`design`) under the PDM's own metadata key, written once, when
//!   the file is added. Every later save keeps it, so every checked-in version carries it. Nothing
//!   else goes in: designs go to vendors and clients, and the key shows in the program.
//! - **Who reads and writes it:** a connector that knows its program's file format
//!   ([`crate::connector::Connector::design_stamp`]). Files of other types aren't stamped or
//!   checked.
//! - **The key** is the configuration's `design_stamp_key` (reverse-DNS); without it nothing is
//!   stamped or checked.
//! - **It catches mistakes, not intent:** anyone can set the key in a design, and a Save As copy
//!   of the same design carries the same id.

use crate::hash::sha256_bytes;
use std::path::Path;

/// What a design file's stamp says. "Can't read" is never taken as "no stamp".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StampRead {
    Stamped(String),
    NotStamped,
    Unreadable(String),
}

/// Reads and writes the stamp in one program's design files.
pub trait DesignStamp: Send + Sync {
    /// The file types (lower case, no dot) it handles.
    fn extensions(&self) -> Vec<String>;
    /// The stamp under `key` in a design's bytes. Only the design's own (top-level) metadata
    /// counts, never that of the parts it contains.
    fn read(&self, bytes: &[u8], key: &str) -> StampRead;
    /// Write `id` under `key` into the design at `file`, changing nothing else in it. On failure
    /// the file is as it was.
    fn write(&self, file: &Path, key: &str, id: &str) -> Result<(), String>;
}

/// A new design id: 32 hex characters, unique (not secret).
pub fn new_design_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let mut seed = Vec::new();
    // RandomState's keys come from the operating system's random source.
    for i in 0..4u64 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(n ^ i);
        seed.extend(h.finish().to_le_bytes());
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    seed.extend(nanos.to_le_bytes());
    seed.extend(std::process::id().to_le_bytes());
    seed.extend(n.to_le_bytes());
    sha256_bytes(&seed)[..32].to_string()
}

/// A metadata key a tool may use: reverse-DNS, two or more labels of letters, digits, `_` and
/// `-`, at most 128 bytes (SolidCraft's rule for other tools' keys).
pub fn valid_key(key: &str) -> Result<(), String> {
    let labels: Vec<&str> = key.split('.').collect();
    let ok = key.len() <= 128
        && labels.len() >= 2
        && labels.iter().all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    if ok { Ok(()) } else { Err(format!("`{key}` isn't a reverse-DNS key such as com.example.pdm (letters, digits, _ and -, at most 128 bytes)")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_hex_and_keys_are_reverse_dns() {
        let (a, b) = (new_design_id(), new_design_id());
        assert_ne!(a, b);
        assert!(a.len() == 32 && a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        assert!(valid_key("com.example.pdm").is_ok() && valid_key("io.github.some-one.tool_x").is_ok());
        for bad in ["pdm", "com..pdm", ".com.pdm", "com.example.pdm!", "com example.pdm", ""] {
            assert!(valid_key(bad).is_err(), "{bad}");
        }
        assert!(valid_key(&format!("com.{}", "x".repeat(130))).is_err());
    }
}
