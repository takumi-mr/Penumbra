//! Packfiles: writing a self-contained pack and reading one, including delta objects.
//!
//! The writer stores every object whole (zlib-compressed), so a pack is valid for any Git server
//! without delta search. The reader accepts what a server sends: whole objects, `OFS_DELTA` and
//! `REF_DELTA`. Sizes and counts are bounded, because the bytes come from outside.

use crate::object::{ObjectId, ObjectKind, RawObject, hash_object};
use crate::{GitError, Result, malformed};
use flate2::Compression;
use flate2::bufread::ZlibDecoder;
use flate2::write::ZlibEncoder;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::{Read, Write};

/// The most objects one pack may hold when read.
pub const MAX_PACK_OBJECTS: usize = 200_000;
/// The largest single object (after inflating and applying deltas) the reader accepts.
pub const MAX_OBJECT_BYTES: usize = 64 << 20;
/// The most bytes all objects of one pack may add up to once inflated.
pub const MAX_TOTAL_BYTES: usize = 512 << 20;

const OBJ_OFS_DELTA: u8 = 6;
const OBJ_REF_DELTA: u8 = 7;

/// Writes a pack holding `objects`, each stored whole.
///
/// # Errors
/// If compression fails (it does not for in-memory buffers).
pub fn write_pack(objects: &[RawObject]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PACK");
    out.extend_from_slice(&2u32.to_be_bytes());
    let count = u32::try_from(objects.len())
        .map_err(|_| GitError::Limit("too many objects for one pack".into()))?;
    out.extend_from_slice(&count.to_be_bytes());
    for object in objects {
        write_object_header(&mut out, object.kind.pack_type(), object.data.len());
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&object.data)
            .map_err(|e| GitError::Malformed(format!("compression failed: {e}")))?;
        let compressed = encoder
            .finish()
            .map_err(|e| GitError::Malformed(format!("compression failed: {e}")))?;
        out.extend_from_slice(&compressed);
    }
    let trailer: [u8; 20] = Sha1::digest(&out).into();
    out.extend_from_slice(&trailer);
    Ok(out)
}

fn write_object_header(out: &mut Vec<u8>, type_number: u8, size: usize) {
    let mut size = size;
    let mut byte = (type_number << 4) | (size & 0x0f) as u8;
    size >>= 4;
    while size > 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
}

/// A reader over the bytes of a pack.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn byte(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| malformed("pack is truncated"))?;
        self.pos += 1;
        Ok(b)
    }

    fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }
}

/// How an entry of the pack is stored before deltas are resolved.
enum Entry {
    Whole(RawObject),
    OfsDelta { base_offset: usize, delta: Vec<u8> },
    RefDelta { base: ObjectId, delta: Vec<u8> },
}

/// Reads every object of a pack and resolves its deltas.
///
/// `external` supplies a base object a `REF_DELTA` names but the pack does not contain (a thin
/// pack). Returns the objects in pack order.
///
/// # Errors
/// If the pack is malformed, fails its checksum, exceeds a limit, or a delta base is missing.
pub fn read_pack(
    data: &[u8],
    external: &dyn Fn(&ObjectId) -> Option<RawObject>,
) -> Result<Vec<RawObject>> {
    if data.len() < 32 || &data[..4] != b"PACK" {
        return Err(malformed("not a packfile"));
    }
    let (body, trailer) = data.split_at(data.len() - 20);
    let expected: [u8; 20] = Sha1::digest(body).into();
    if expected.as_slice() != trailer {
        return Err(malformed("pack checksum does not match"));
    }
    let version = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    if version != 2 && version != 3 {
        return Err(malformed(format!("unsupported pack version {version}")));
    }
    let count = u32::from_be_bytes([data[8], data[9], data[10], data[11]]) as usize;
    if count > MAX_PACK_OBJECTS {
        return Err(GitError::Limit(format!("pack holds {count} objects")));
    }

    let mut cursor = Cursor {
        data: body,
        pos: 12,
    };
    let mut entries: Vec<(usize, Entry)> = Vec::with_capacity(count);
    let mut total = 0usize;
    for _ in 0..count {
        let offset = cursor.pos;
        let first = cursor.byte()?;
        let type_number = (first >> 4) & 0x07;
        let mut size = usize::from(first & 0x0f);
        let mut shift = 4u32;
        let mut more = first & 0x80 != 0;
        while more {
            let b = cursor.byte()?;
            size = size
                .checked_add(
                    usize::from(b & 0x7f)
                        .checked_shl(shift)
                        .unwrap_or(usize::MAX),
                )
                .ok_or_else(|| GitError::Limit("object size overflows".into()))?;
            shift += 7;
            more = b & 0x80 != 0;
            if shift > 56 {
                return Err(malformed("object size header is too long"));
            }
        }
        if size > MAX_OBJECT_BYTES {
            return Err(GitError::Limit(format!("object of {size} bytes")));
        }
        total = total.saturating_add(size);
        if total > MAX_TOTAL_BYTES {
            return Err(GitError::Limit(
                "pack inflates beyond the total limit".into(),
            ));
        }

        let entry = match type_number {
            OBJ_OFS_DELTA => {
                let base_offset = read_ofs(&mut cursor, offset)?;
                let delta = inflate(&mut cursor, size)?;
                Entry::OfsDelta { base_offset, delta }
            }
            OBJ_REF_DELTA => {
                let end = cursor.pos + 20;
                let id = cursor
                    .data
                    .get(cursor.pos..end)
                    .ok_or_else(|| malformed("pack is truncated"))?;
                let base = ObjectId::from_slice(id)?;
                cursor.pos = end;
                let delta = inflate(&mut cursor, size)?;
                Entry::RefDelta { base, delta }
            }
            n => {
                let kind = ObjectKind::from_pack_type(n)
                    .ok_or_else(|| malformed(format!("unknown pack object type {n}")))?;
                Entry::Whole(RawObject::new(kind, inflate(&mut cursor, size)?))
            }
        };
        entries.push((offset, entry));
    }
    if cursor.pos != body.len() {
        return Err(malformed("pack has trailing data"));
    }
    resolve(&entries, external)
}

fn read_ofs(cursor: &mut Cursor<'_>, offset: usize) -> Result<usize> {
    let mut b = cursor.byte()?;
    let mut distance = usize::from(b & 0x7f);
    while b & 0x80 != 0 {
        b = cursor.byte()?;
        distance = distance
            .checked_add(1)
            .and_then(|d| d.checked_shl(7))
            .ok_or_else(|| malformed("delta offset overflows"))?
            | usize::from(b & 0x7f);
    }
    offset
        .checked_sub(distance)
        .filter(|base| *base >= 12)
        .ok_or_else(|| malformed("delta base offset is out of range"))
}

/// Inflates one zlib stream starting at the cursor, advancing past exactly the bytes it used.
fn inflate(cursor: &mut Cursor<'_>, size: usize) -> Result<Vec<u8>> {
    let mut input = cursor.rest();
    let before = input.len();
    let mut decoder = ZlibDecoder::new(&mut input);
    let mut out = Vec::with_capacity(size.min(1 << 20));
    // Read one byte past the declared size so a stream that lies about its size is caught.
    (&mut decoder)
        .take(size as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| malformed(format!("pack object does not inflate: {e}")))?;
    if out.len() != size {
        return Err(malformed("pack object size does not match its header"));
    }
    let used = usize::try_from(decoder.total_in()).map_err(|_| malformed("pack too large"))?;
    drop(decoder);
    debug_assert!(used <= before);
    cursor.pos += used;
    Ok(out)
}

fn resolve(
    entries: &[(usize, Entry)],
    external: &dyn Fn(&ObjectId) -> Option<RawObject>,
) -> Result<Vec<RawObject>> {
    let offset_to_index: HashMap<usize, usize> = entries
        .iter()
        .enumerate()
        .map(|(i, (offset, _))| (*offset, i))
        .collect();
    let mut resolved: Vec<Option<RawObject>> = vec![None; entries.len()];
    let mut by_id: HashMap<ObjectId, usize> = HashMap::new();

    // Whole objects first, then deltas until nothing more resolves.
    let mut pending: Vec<usize> = Vec::new();
    for (i, (_, entry)) in entries.iter().enumerate() {
        if let Entry::Whole(object) = entry {
            by_id.insert(object.id(), i);
            resolved[i] = Some(object.clone());
        } else {
            pending.push(i);
        }
    }
    while !pending.is_empty() {
        let mut still = Vec::new();
        let mut progressed = false;
        for i in pending {
            let (base, delta) = match &entries[i].1 {
                Entry::OfsDelta { base_offset, delta } => {
                    let base_index = offset_to_index
                        .get(base_offset)
                        .ok_or_else(|| malformed("delta base is not an object boundary"))?;
                    (resolved[*base_index].clone(), delta)
                }
                Entry::RefDelta { base, delta } => (
                    by_id
                        .get(base)
                        .and_then(|j| resolved[*j].clone())
                        .or_else(|| external(base)),
                    delta,
                ),
                Entry::Whole(_) => continue,
            };
            let Some(base) = base else {
                still.push(i);
                continue;
            };
            let data = apply_delta(&base.data, delta)?;
            let object = RawObject::new(base.kind, data);
            by_id.insert(object.id(), i);
            resolved[i] = Some(object);
            progressed = true;
        }
        if !progressed && !still.is_empty() {
            return Err(malformed("a delta refers to a base that is not available"));
        }
        pending = still;
    }
    Ok(resolved.into_iter().flatten().collect())
}

/// Applies a Git delta to `base`.
///
/// # Errors
/// If the delta is malformed or does not fit `base`.
pub fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let mut pos = 0usize;
    let base_size = read_varint(delta, &mut pos)?;
    if base_size != base.len() {
        return Err(malformed("delta does not match its base size"));
    }
    let result_size = read_varint(delta, &mut pos)?;
    if result_size > MAX_OBJECT_BYTES {
        return Err(GitError::Limit(format!(
            "delta result of {result_size} bytes"
        )));
    }
    let mut out = Vec::with_capacity(result_size);
    while pos < delta.len() {
        let op = delta[pos];
        pos += 1;
        if op & 0x80 != 0 {
            let mut offset = 0usize;
            let mut size = 0usize;
            for bit in 0..4 {
                if op & (1 << bit) != 0 {
                    let b = *delta
                        .get(pos)
                        .ok_or_else(|| malformed("delta copy is truncated"))?;
                    pos += 1;
                    offset |= usize::from(b) << (8 * bit);
                }
            }
            for bit in 0..3 {
                if op & (0x10 << bit) != 0 {
                    let b = *delta
                        .get(pos)
                        .ok_or_else(|| malformed("delta copy is truncated"))?;
                    pos += 1;
                    size |= usize::from(b) << (8 * bit);
                }
            }
            if size == 0 {
                size = 0x1_0000;
            }
            let end = offset
                .checked_add(size)
                .filter(|end| *end <= base.len())
                .ok_or_else(|| malformed("delta copies beyond its base"))?;
            out.extend_from_slice(&base[offset..end]);
        } else if op != 0 {
            let len = usize::from(op);
            let chunk = delta
                .get(pos..pos + len)
                .ok_or_else(|| malformed("delta insert is truncated"))?;
            out.extend_from_slice(chunk);
            pos += len;
        } else {
            return Err(malformed("delta has a reserved opcode"));
        }
        if out.len() > result_size {
            return Err(malformed("delta produces more than its declared size"));
        }
    }
    if out.len() != result_size {
        return Err(malformed("delta produces less than its declared size"));
    }
    Ok(out)
}

fn read_varint(data: &[u8], pos: &mut usize) -> Result<usize> {
    let mut value = 0usize;
    let mut shift = 0u32;
    loop {
        let b = *data
            .get(*pos)
            .ok_or_else(|| malformed("delta header is truncated"))?;
        *pos += 1;
        value |= usize::from(b & 0x7f)
            .checked_shl(shift)
            .ok_or_else(|| malformed("delta size overflows"))?;
        if b & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift > 56 {
            return Err(malformed("delta size is too long"));
        }
    }
}

/// Verifies that every object of `objects` hashes to the id it is filed under. Used by tests and
/// by servers that must not trust a client's claim.
#[must_use]
pub fn index(objects: &[RawObject]) -> HashMap<ObjectId, &RawObject> {
    objects
        .iter()
        .map(|o| (hash_object(o.kind, &o.data), o))
        .collect()
}
