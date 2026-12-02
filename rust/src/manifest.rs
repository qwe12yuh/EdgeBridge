// SPDX-License-Identifier: MIT

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

pub const MAX_ENTRIES: usize = 1_000;
pub const MAX_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    #[serde(flatten)]
    pub kind: Kind,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Kind {
    Directory,
    File { size: u64, sha256: String },
}

pub fn safe_relative_name(name: &str) -> bool {
    if name.is_empty() || name.encode_utf16().count() > 2_000 {
        return false;
    }
    let mut parts = name.split('/');
    !parts.by_ref().enumerate().any(|(i, part)| {
        let base = part
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let device = matches!(base.as_str(), "con" | "prn" | "aux" | "nul")
            || ["com", "lpt"].iter().any(|prefix| {
                base.strip_prefix(prefix).is_some_and(|suffix| {
                    matches!(
                        suffix,
                        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
            });
        i >= 32
            || part.is_empty()
            || part == "."
            || part == ".."
            || part.encode_utf16().count() > 200
            || part.ends_with(['.', ' '])
            || device
            || part
                .chars()
                .any(|c| c <= '\u{1f}' || "<>:\"\\|?*".contains(c))
    })
}

pub fn validate(entries: &[Entry], max_bytes: u64) -> io::Result<()> {
    if !(1..=MAX_ENTRIES).contains(&entries.len()) {
        return Err(invalid("entry count outside allowed range"));
    }
    let mut names = BTreeMap::new();
    let mut bytes = 0u64;
    for entry in entries {
        if !safe_relative_name(&entry.name) {
            return Err(invalid("unsafe file name"));
        }
        let key = entry.name.nfc().collect::<String>().to_lowercase();
        if names.insert(key, entry).is_some() {
            return Err(invalid("file name collision"));
        }
        if let Kind::File { size, sha256 } = &entry.kind {
            if sha256.len() != 64
                || !sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(invalid("invalid SHA-256"));
            }
            bytes = bytes
                .checked_add(*size)
                .filter(|sum| *sum <= max_bytes.min(MAX_BYTES))
                .ok_or_else(|| invalid("byte limit exceeded"))?;
        }
    }
    for entry in names.values() {
        let mut current = entry.name.as_str();
        while let Some((parent, _)) = current.rsplit_once('/') {
            let key = parent.nfc().collect::<String>().to_lowercase();
            if !names
                .get(&key)
                .is_some_and(|dir| dir.kind == Kind::Directory && dir.name == parent)
            {
                return Err(invalid("missing directory or file ancestor"));
            }
            current = parent;
        }
    }
    Ok(())
}

/// Write into a caller-owned temporary file; publication must wait for success.
/// The extra byte is consumed only to detect data beyond the declared size.
pub fn verify_into(
    reader: impl Read,
    mut temporary: impl Write,
    size: u64,
    expected: &str,
) -> io::Result<()> {
    let mut input = reader.take(size.saturating_add(1));
    let mut hash = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    let mut remaining = size;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(count as u64)
            .ok_or_else(|| invalid("file exceeds declared size"))?;
        let chunk = &buffer[..count];
        hash.update(chunk);
        temporary.write_all(chunk)?;
    }
    if remaining != 0 || format!("{:x}", hash.finalize()) != expected {
        return Err(invalid("file integrity mismatch"));
    }
    Ok(())
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn target_rejects_traversal_device_names_and_normalization_collisions() {
        for name in [
            "../a",
            "a/../../b",
            "a\\b",
            "c:/a",
            "a/AUX.txt",
            "com¹.bin",
            "a. ",
            "/a",
        ] {
            assert!(!safe_relative_name(name), "{name}");
        }
        let directories = ["Café", "CAFE\u{301}"].map(|name| Entry {
            name: name.into(),
            kind: Kind::Directory,
        });
        assert!(validate(&directories, MAX_BYTES).is_err());
    }

    #[test]
    fn accepts_node_manifest_and_requires_its_parent_and_byte_limit() {
        let entries: Vec<Entry> = serde_json::from_value(serde_json::json!([
            {"name":"演示", "kind":"directory"},
            {"name":"演示/a.pptx", "kind":"file", "size":3, "sha256":ABC},
        ]))
        .unwrap();
        assert!(validate(&entries, 3).is_ok());
        assert!(validate(&entries[1..], 3).is_err());
        assert!(validate(&entries, 2).is_err());
        assert_eq!(serde_json::to_value(&entries[1]).unwrap()["sha256"], ABC);
    }

    #[test]
    fn verifies_exact_size_and_bytes_before_commit() {
        let mut temp = Vec::new();
        verify_into(&b"abc"[..], &mut temp, 3, ABC).unwrap();
        assert_eq!(temp, b"abc");
        for bytes in [&b"ab"[..], &b"abcx"[..], &b"abd"[..]] {
            assert!(verify_into(bytes, Vec::new(), 3, ABC).is_err());
        }
    }
}
