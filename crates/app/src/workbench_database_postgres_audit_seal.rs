//! Authenticated, ordered snapshot of the retained audit entries.
//! The legacy seed and every length-prefixed entry are covered by the final tag.

use std::collections::HashSet;

use ring::hmac;

use super::{Entry, MAX_ENTRIES, MAX_ENTRY_BYTES, Outbox, Snapshot, Unavailable};

const HEADER: &[u8] = b"CYDBAUDIT\x02";
const ENROLLED_HEADER: &[u8] = b"CYDBAUDIT\x03";
const TAG_BYTES: usize = 32;
const LEGACY_SEED_BYTES: usize = 32;
pub(super) const MAX_BYTES: u64 = HEADER.len() as u64 + LEGACY_SEED_BYTES as u64 + 2 + MAX_ENTRIES as u64 * (2 + MAX_ENTRY_BYTES) + TAG_BYTES as u64;
pub(super) const MAX_SNAPSHOT_BYTES: u64 = 2 * 1024 * 1024;

pub(super) fn encode(entries: &[Entry], legacy_seed: [u8; LEGACY_SEED_BYTES], key: &[u8; 32]) -> Result<Vec<u8>, Unavailable> {
    validate_entries(entries)?;
    let count = u16::try_from(entries.len()).map_err(|_| Unavailable)?;
    let mut data = HEADER.to_vec();
    data.extend_from_slice(&legacy_seed);
    data.extend_from_slice(&count.to_be_bytes());
    for entry in entries {
        let json = serde_json::to_vec(entry).map_err(|_| Unavailable)?;
        if json.len() as u64 > MAX_ENTRY_BYTES {
            return Err(Unavailable);
        }
        let length = u16::try_from(json.len()).map_err(|_| Unavailable)?;
        data.extend_from_slice(&length.to_be_bytes());
        data.extend_from_slice(&json);
    }
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), &data);
    data.extend_from_slice(tag.as_ref());
    Ok(data)
}

pub(super) fn decode(data: &[u8], key: &[u8; 32]) -> Result<([u8; LEGACY_SEED_BYTES], Vec<Entry>), Unavailable> {
    if data.len() as u64 > MAX_BYTES {
        return Err(Unavailable);
    }
    let authenticated = verify(data, key)?;

    let (legacy_seed, body) = authenticated.strip_prefix(HEADER).and_then(<[u8]>::split_first_chunk::<LEGACY_SEED_BYTES>).ok_or(Unavailable)?;
    let (count, mut payload) = body.split_first_chunk::<2>().ok_or(Unavailable)?;
    let count = usize::from(u16::from_be_bytes(*count));
    if count > MAX_ENTRIES {
        return Err(Unavailable);
    }

    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let (length, rest) = payload.split_first_chunk::<2>().ok_or(Unavailable)?;
        let length = u16::from_be_bytes(*length);
        if length == 0 || u64::from(length) > MAX_ENTRY_BYTES {
            return Err(Unavailable);
        }
        let (json, rest) = rest.split_at_checked(usize::from(length)).ok_or(Unavailable)?;
        payload = rest;
        entries.push(serde_json::from_slice(json).map_err(|_| Unavailable)?);
    }
    if !payload.is_empty() {
        return Err(Unavailable);
    }
    validate_entries(&entries)?;
    Ok((*legacy_seed, entries))
}

pub(super) fn encode_enrolled(entries: &[Entry], legacy_seed: [u8; 32], key: &[u8; 32], outbox: &Outbox) -> Result<Vec<u8>, Unavailable> {
    validate_entries(entries)?;
    outbox.validate(entries)?;
    let mut data = ENROLLED_HEADER.to_vec();
    data.extend_from_slice(&legacy_seed);
    serde_json::to_writer(&mut data, &(entries, outbox)).map_err(|_| Unavailable)?;
    if data.len() as u64 + TAG_BYTES as u64 > MAX_SNAPSHOT_BYTES {
        return Err(Unavailable);
    }
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), &data);
    data.extend_from_slice(tag.as_ref());
    Ok(data)
}

pub(super) fn decode_snapshot(data: &[u8], key: [u8; 32]) -> Result<Snapshot, Unavailable> {
    if data.starts_with(HEADER) {
        let (legacy_seed, entries) = decode(data, &key)?;
        return Ok(Snapshot { key, legacy_seed, entries, outbox: None });
    }
    if data.len() as u64 > MAX_SNAPSHOT_BYTES {
        return Err(Unavailable);
    }
    let (legacy_seed, payload) =
        verify(data, &key)?.strip_prefix(ENROLLED_HEADER).and_then(<[u8]>::split_first_chunk::<LEGACY_SEED_BYTES>).ok_or(Unavailable)?;
    let (entries, outbox): (Vec<Entry>, Outbox) = serde_json::from_slice(payload).map_err(|_| Unavailable)?;
    validate_entries(&entries)?;
    outbox.validate(&entries)?;
    Ok(Snapshot { key, legacy_seed: *legacy_seed, entries, outbox: Some(outbox) })
}

fn verify<'a>(data: &'a [u8], key: &[u8; 32]) -> Result<&'a [u8], Unavailable> {
    let (authenticated, tag) = data.split_at(data.len().checked_sub(TAG_BYTES).ok_or(Unavailable)?);
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, key), authenticated, tag).map_err(|_| Unavailable)?;
    Ok(authenticated)
}

fn validate_entries(entries: &[Entry]) -> Result<(), Unavailable> {
    if entries.len() > MAX_ENTRIES {
        return Err(Unavailable);
    }
    let mut ids = HashSet::with_capacity(entries.len());
    for entry in entries {
        if !entry.valid(&entry.id) || !ids.insert(entry.id.as_str()) {
            return Err(Unavailable);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Engine, Environment, Operation, Outcome, VERSION};
    use super::*;

    const KEY: [u8; 32] = [7; 32];
    const LEGACY_SEED: [u8; 32] = [9; 32];

    fn entry(id: u64) -> Entry {
        Entry {
            version: VERSION,
            id: format!("{id:032x}"),
            operation: Operation::Transfer,
            outcome: Outcome::Applied,
            engine: Engine::Postgres,
            environment: Environment::Staging,
            endpoint_fingerprint: "c".repeat(64),
            started_at_ms: 1,
            finished_at_ms: Some(2),
        }
    }

    #[test]
    fn round_trip_preserves_all_entries_in_order() {
        let entries: Vec<_> = (0..MAX_ENTRIES as u64).rev().map(entry).collect();
        let bytes = encode(&entries, LEGACY_SEED, &KEY).unwrap();
        assert!(bytes.len() as u64 <= MAX_BYTES);
        assert_eq!(decode(&bytes, &KEY), Ok((LEGACY_SEED, entries)));
        assert_eq!(decode(&encode(&[], LEGACY_SEED, &KEY).unwrap(), &KEY), Ok((LEGACY_SEED, Vec::new())));
    }

    #[test]
    fn wrong_key_modified_fields_and_reordered_entries_fail_authentication() {
        let original = encode(&[entry(2), entry(1)], LEGACY_SEED, &KEY).unwrap();
        assert_eq!(decode(&original, &[8; 32]), Err(Unavailable));
        for offset in [HEADER.len() - 1, HEADER.len() + 1, HEADER.len() + LEGACY_SEED_BYTES + 4, original.len() - 1] {
            let mut modified = original.clone();
            modified[offset] ^= 1;
            assert_eq!(decode(&modified, &KEY), Err(Unavailable));
        }
        let mut reordered = encode(&[entry(1), entry(2)], LEGACY_SEED, &KEY).unwrap();
        let tag_offset = original.len() - TAG_BYTES;
        reordered[tag_offset..].copy_from_slice(&original[tag_offset..]);
        assert_eq!(decode(&reordered, &KEY), Err(Unavailable));
        assert_eq!(decode(&original[..original.len() - 1], &KEY), Err(Unavailable));
    }

    #[test]
    fn rejects_duplicate_ids_and_authenticated_malformed_framing() {
        let duplicate = entry(1);
        assert_eq!(encode(&[duplicate.clone(), duplicate], LEGACY_SEED, &KEY), Err(Unavailable));
        let valid = encode(&[entry(1)], LEGACY_SEED, &KEY).unwrap();
        let body = &valid[..valid.len() - TAG_BYTES];
        let count_end = HEADER.len() + LEGACY_SEED_BYTES + 2;
        for invalid in [
            [HEADER, &LEGACY_SEED, &[0, 0], b"trailing"].concat(),
            [HEADER, &LEGACY_SEED, &[0, 1, 0, 0]].concat(),
            [HEADER, &LEGACY_SEED, &[0, 1, 4, 1]].concat(),
            [HEADER, &LEGACY_SEED, &[0, 1, 0, 5], b"{}"].concat(),
            [HEADER, &LEGACY_SEED, &[1, 1]].concat(),
            [HEADER, &LEGACY_SEED, &[0, 2], &body[count_end..], &body[count_end..]].concat(),
        ] {
            let mut signed = invalid;
            let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &KEY), &signed);
            signed.extend_from_slice(tag.as_ref());
            assert_eq!(decode(&signed, &KEY), Err(Unavailable));
        }
    }
}
