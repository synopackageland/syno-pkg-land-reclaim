//! Prefix elimination and bounded, address-ordered checksum reads.
use super::*;
use crate::codec::checksum;
use std::io::{Read, Write};
use std::path::Path;

const PREFIX_SECTORS: u64 = 64;
const BATCH_BYTES: u64 = 8 * 1024 * 1024;
const BATCH_FILES: usize = 4096;
const CACHE_DIGESTS: usize = 131_072;
const CACHE_CHECKSUM_BYTES: usize = 16 * 1024 * 1024;
const CACHE_FILE_BYTES: u64 = 40 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"SRDSIG1\n";

type Digest = [u8; 32];

#[derive(Clone, Copy)]
struct Cached {
    prefix: Digest,
    full: Option<Digest>,
}

/// The keys include the checksum layout and the allocation generation, size
/// and address of each extent. Only positive results are kept.
#[derive(Default)]
pub(crate) struct SignatureCache {
    previous: CacheEntries,
    next: CacheEntries,
}

#[derive(Default)]
struct CacheEntries {
    files: BTreeMap<Digest, Cached>,
    ranges: BTreeMap<Digest, Vec<u8>>,
    range_bytes: usize,
}

impl SignatureCache {
    pub(crate) fn open(path: &Path) -> Self {
        let previous = (|| {
            let mut bytes = Vec::new();
            std::fs::File::open(path)
                .ok()?
                .take(CACHE_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            Self::decode(&bytes)
        })()
        .unwrap_or_default();
        Self {
            previous,
            next: CacheEntries::default(),
        }
    }

    fn decode(bytes: &[u8]) -> Option<CacheEntries> {
        if bytes.len() as u64 > CACHE_FILE_BYTES {
            return None;
        }
        let (data, integrity) = bytes.split_last_chunk::<8>()?;
        if checksum(data) != u64::from_le_bytes(*integrity) {
            return None;
        }
        let mut entries = CacheEntries::default();
        let mut rest = data.strip_prefix(MAGIC)?;
        let file_count = take_count(&mut rest)?;
        if file_count > CACHE_DIGESTS {
            return None;
        }
        for _ in 0..file_count {
            let key = take::<32>(&mut rest)?;
            let prefix = take::<32>(&mut rest)?;
            let full = match take::<1>(&mut rest)? {
                [0] => None,
                [1] => Some(take::<32>(&mut rest)?),
                _ => return None,
            };
            entries.files.insert(key, Cached { prefix, full });
        }
        let range_count = take_count(&mut rest)?;
        if range_count > CACHE_DIGESTS {
            return None;
        }
        for _ in 0..range_count {
            let key = take::<32>(&mut rest)?;
            let len = take_count(&mut rest)?;
            entries.range_bytes = entries.range_bytes.checked_add(len)?;
            if entries.range_bytes > CACHE_CHECKSUM_BYTES {
                return None;
            }
            let (value, remainder) = rest.split_at_checked(len)?;
            rest = remainder;
            entries.ranges.insert(key, value.to_vec());
        }
        rest.is_empty().then_some(entries)
    }

    pub(crate) fn write(&self, out: &mut dyn Write) -> io::Result<()> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&(self.next.files.len() as u32).to_le_bytes());
        for (key, value) in &self.next.files {
            bytes.extend_from_slice(key);
            bytes.extend_from_slice(&value.prefix);
            bytes.push(u8::from(value.full.is_some()));
            if let Some(full) = value.full {
                bytes.extend_from_slice(&full);
            }
        }
        bytes.extend_from_slice(&(self.next.ranges.len() as u32).to_le_bytes());
        for (key, range) in &self.next.ranges {
            bytes.extend_from_slice(key);
            bytes.extend_from_slice(&(range.len() as u32).to_le_bytes());
            bytes.extend_from_slice(range);
        }
        out.write_all(&bytes)?;
        out.write_all(&checksum(&bytes).to_le_bytes())
    }

    fn keep_range(&mut self, key: Digest, bytes: &[u8]) {
        let next = &mut self.next;
        if next.range_bytes + bytes.len() <= CACHE_CHECKSUM_BYTES
            && next.ranges.len() < CACHE_DIGESTS
            && !next.ranges.contains_key(&key)
        {
            next.range_bytes += bytes.len();
            next.ranges.insert(key, bytes.to_vec());
        }
    }
}

fn take<const N: usize>(rest: &mut &[u8]) -> Option<[u8; N]> {
    let (word, remainder) = rest.split_first_chunk::<N>()?;
    *rest = remainder;
    Some(*word)
}

fn take_count(rest: &mut &[u8]) -> Option<usize> {
    Some(u32::from_le_bytes(take(rest)?) as usize)
}

fn hash_words(words: impl IntoIterator<Item = u64>) -> Digest {
    let mut hash = Sha256::new();
    for word in words {
        hash.update(&word.to_le_bytes());
    }
    hash.finish()
}

fn layout_key(layout: &Layout, inode: &Inode) -> Digest {
    hash_words(
        [layout.sector, layout.csum_size as u64, inode.candidate.size]
            .into_iter()
            .chain(inode.extents.iter().flat_map(|e| {
                [
                    e.file_offset,
                    e.bytenr,
                    e.disk_bytes,
                    e.generation,
                    e.offset,
                    e.len,
                    u64::from(e.prealloc),
                    u64::from(e.compressed),
                ]
            })),
    )
}

#[derive(Clone, Copy)]
enum Piece {
    Zero(u64),
    Data {
        start: u64,
        sectors: u64,
        extent: FileExtent,
    },
}

fn plan(layout: &Layout, inode: &Inode) -> Result<Vec<Piece>, Signature> {
    if inode.extents.iter().any(|e| e.file_offset == u64::MAX) {
        return Err(Signature::NoChecksums);
    }
    if inode.extents.iter().any(|e| e.compressed && e.bytenr != 0) {
        return Err(Signature::Compressed);
    }
    let sector = layout.sector;
    let sectors = inode.candidate.size.div_ceil(sector);
    let mut pieces = Vec::new();
    let mut at = 0;
    for extent in &inode.extents {
        if extent.file_offset % sector != 0 || extent.offset % sector != 0 {
            return Err(Signature::NoChecksums);
        }
        let first = extent.file_offset / sector;
        if first >= sectors {
            break;
        }
        if first < at {
            return Err(Signature::Changed);
        }
        if first > at {
            pieces.push(Piece::Zero(first - at));
        }
        let count = extent.len.div_ceil(sector).min(sectors - first);
        if extent.bytenr == 0 || extent.prealloc {
            pieces.push(Piece::Zero(count));
        } else {
            pieces.push(Piece::Data {
                start: extent.bytenr + extent.offset,
                sectors: count,
                extent: *extent,
            });
        }
        at = first + count;
    }
    if at < sectors {
        pieces.push(Piece::Zero(sectors - at));
    }
    Ok(pieces)
}

struct FilePlan {
    key: Digest,
    size: u64,
    pieces: Vec<Piece>,
    members: Vec<usize>,
    prefix: Option<Digest>,
    full: Option<Digest>,
    persist: bool,
}

fn prefix_pieces(pieces: &[Piece]) -> impl Iterator<Item = Piece> + '_ {
    let mut left = PREFIX_SECTORS;
    pieces.iter().copied().map_while(move |piece| {
        if left == 0 {
            return None;
        }
        let take = |n: u64, left: &mut u64| {
            let count = n.min(*left);
            *left -= count;
            count
        };
        Some(match piece {
            Piece::Zero(n) => Piece::Zero(take(n, &mut left)),
            Piece::Data {
                start,
                sectors,
                extent,
            } => Piece::Data {
                start,
                sectors: take(sectors, &mut left),
                extent,
            },
        })
    })
}

fn first_address(file: &FilePlan) -> u64 {
    file.pieces
        .iter()
        .find_map(|piece| match piece {
            Piece::Data { start, .. } => Some(*start),
            Piece::Zero(_) => None,
        })
        .unwrap_or_default()
}

pub(super) fn read<S: MetadataSource + ?Sized>(
    source: &mut S,
    layout: &Layout,
    inodes: &[Inode],
    valid: &[bool],
    boundary: &mut dyn BatchBoundary,
    searches: &mut u64,
    cache: &mut SignatureCache,
) -> Result<Vec<Signature>, WalkError> {
    let mut result = vec![Signature::Changed; inodes.len()];
    let mut index = HashMap::<Digest, usize>::new();
    let mut files = Vec::<FilePlan>::new();
    let mut reader = Reader {
        source,
        layout,
        boundary,
        searches,
        cache,
    };
    for (i, inode) in inodes.iter().enumerate().filter(|(i, _)| valid[*i]) {
        let key = layout_key(layout, inode);
        if let Some(&known) = index.get(&key) {
            files[known].members.push(i);
            continue;
        }
        let pieces = match plan(layout, inode) {
            Ok(pieces) => pieces,
            // Keep the legacy order of checks when a layout is malformed.
            Err(Signature::Changed | Signature::NoChecksums) => {
                result[i] = signature(
                    reader.source,
                    layout,
                    inode,
                    reader.boundary,
                    reader.searches,
                )?;
                continue;
            }
            Err(status) => {
                result[i] = status;
                continue;
            }
        };
        let persist = pieces.iter().all(|piece| match piece {
            Piece::Zero(_) => true,
            Piece::Data { extent, .. } => extent.generation != 0,
        });
        let cached = persist
            .then(|| reader.cache.previous.files.get(&key))
            .flatten();
        index.insert(key, files.len());
        files.push(FilePlan {
            key,
            size: inode.candidate.size,
            pieces,
            members: vec![i],
            prefix: cached.map(|s| s.prefix),
            full: cached.and_then(|s| s.full),
            persist,
        });
    }
    drop(index);
    files.sort_by_key(first_address);
    let missing_prefix: Vec<usize> = (0..files.len())
        .filter(|&i| files[i].prefix.is_none())
        .collect();
    for batch in missing_prefix.chunks(
        BATCH_FILES.min((BATCH_BYTES / (PREFIX_SECTORS * layout.csum_size as u64)) as usize),
    ) {
        let mut work: Vec<_> = batch
            .iter()
            .map(|&i| Work::new(files[i].size, prefix_pieces(&files[i].pieces).collect()))
            .collect();
        reader.hash(&mut work, false)?;
        for (&i, work) in batch.iter().zip(work) {
            files[i].prefix = work.finish();
        }
    }
    let mut counts = HashMap::<(u64, Digest), usize>::new();
    for file in &files {
        if let Some(prefix) = file.prefix {
            *counts.entry((file.size, prefix)).or_default() += file.members.len();
        }
    }
    let mut full = Vec::new();
    for (i, file) in files.iter().enumerate() {
        let found = match file.prefix {
            None => Signature::NoChecksums,
            Some(prefix) if counts[&(file.size, prefix)] == 1 => Signature::Distinct,
            Some(_) => match file.full {
                Some(digest) => Signature::Content(digest),
                None => {
                    full.push(i);
                    continue;
                }
            },
        };
        for &member in &file.members {
            result[member] = found;
        }
    }
    let mut next = full.as_slice();
    while !next.is_empty() {
        let mut bytes = 0;
        let count = next
            .iter()
            .take(BATCH_FILES)
            .take_while(|&&i| {
                let cost = files[i]
                    .pieces
                    .iter()
                    .map(|p| match p {
                        Piece::Zero(_) => 0,
                        Piece::Data { sectors, .. } => sectors * layout.csum_size as u64,
                    })
                    .sum::<u64>();
                let fits = bytes + cost <= BATCH_BYTES;
                bytes += cost;
                fits
            })
            .count()
            .max(1);
        let (batch, rest) = next.split_at(count);
        next = rest;
        let mut work: Vec<_> = batch
            .iter()
            .map(|&i| Work::new(files[i].size, files[i].pieces.clone()))
            .collect();
        reader.hash(&mut work, true)?;
        for (&i, work) in batch.iter().zip(work) {
            let file = &mut files[i];
            file.full = work.finish();
            let signed = file.full.map_or(Signature::NoChecksums, Signature::Content);
            if file.full.is_none() {
                file.prefix = None;
            }
            for &member in &file.members {
                result[member] = signed;
            }
        }
    }
    for file in files {
        if let Some(prefix) = file.prefix
            && file.persist
            && reader.cache.next.files.len() < CACHE_DIGESTS
        {
            reader.cache.next.files.insert(
                file.key,
                Cached {
                    prefix,
                    full: file.full,
                },
            );
        }
    }
    // A warm run can reuse file digests without touching any extent entries.
    // Retain unchanged byte ranges for the next run within the same bounds.
    for (key, bytes) in std::mem::take(&mut reader.cache.previous.ranges) {
        reader.cache.keep_range(key, &bytes);
    }
    Ok(result)
}

struct Work {
    pieces: std::vec::IntoIter<Piece>,
    hash: Sha256,
    complete: bool,
}

impl Work {
    fn new(size: u64, pieces: Vec<Piece>) -> Self {
        let mut hash = Sha256::new();
        hash.update(&size.to_le_bytes());
        Self {
            pieces: pieces.into_iter(),
            hash,
            complete: true,
        }
    }

    fn finish(self) -> Option<Digest> {
        self.complete.then(|| self.hash.finish())
    }
}

struct Reader<'a, S: ?Sized> {
    source: &'a mut S,
    layout: &'a Layout,
    boundary: &'a mut dyn BatchBoundary,
    searches: &'a mut u64,
    cache: &'a mut SignatureCache,
}

impl<S: MetadataSource + ?Sized> Reader<'_, S> {
    fn hash(&mut self, work: &mut [Work], keep_ranges: bool) -> Result<(), WalkError> {
        let max_sectors = BATCH_BYTES / self.layout.csum_size as u64;
        loop {
            let mut steps = Vec::new();
            let mut ranges = Vec::new();
            let mut keys = Vec::new();
            let mut unique = HashMap::new();
            let mut budget = max_sectors;
            for (i, w) in work.iter_mut().enumerate() {
                while w.complete && budget > 0 {
                    let Some(piece) = w.pieces.next() else { break };
                    match piece {
                        Piece::Zero(count) => steps.push((i, Piece::Zero(count), 0)),
                        Piece::Data {
                            start,
                            sectors,
                            extent,
                        } => {
                            let count = sectors.min(budget);
                            if count < sectors {
                                // Process a very large file in bounded windows while
                                // keeping each file's hash in logical order.
                                let mut remainder = w.pieces.as_slice().to_vec();
                                remainder.insert(
                                    0,
                                    Piece::Data {
                                        start: start + count * self.layout.sector,
                                        sectors: sectors - count,
                                        extent,
                                    },
                                );
                                w.pieces = remainder.into_iter();
                            }
                            budget -= count;
                            let len = count * self.layout.sector;
                            let key = hash_words([
                                self.layout.sector,
                                self.layout.csum_size as u64,
                                extent.bytenr,
                                extent.disk_bytes,
                                extent.generation,
                                start,
                                len,
                            ]);
                            let slot = *unique.entry(key).or_insert_with(|| {
                                let slot = ranges.len();
                                ranges.push((start, len));
                                keys.push((key, extent.generation != 0));
                                slot
                            });
                            steps.push((i, piece, slot));
                        }
                    }
                }
            }
            if steps.is_empty() {
                return Ok(());
            }
            if let ControlFlow::Break(reason) = self.boundary.after_batch() {
                return Err(WalkError::Stopped(reason));
            }
            let mut unknown = Vec::new();
            let mut values = Vec::with_capacity(ranges.len());
            for (slot, &(key, persist)) in keys.iter().enumerate() {
                let cached = persist
                    .then(|| {
                        self.cache
                            .next
                            .ranges
                            .get(&key)
                            .or_else(|| self.cache.previous.ranges.get(&key))
                    })
                    .flatten();
                values.push(cached.cloned());
                if cached.is_none() {
                    unknown.push(slot);
                }
            }
            if !unknown.is_empty() {
                let requested: Vec<_> = unknown.iter().map(|&slot| ranges[slot]).collect();
                let fetched = csum::read_many(
                    self.source,
                    self.layout,
                    &requested,
                    self.boundary,
                    self.searches,
                )?;
                for (slot, value) in unknown.into_iter().zip(fetched) {
                    values[slot] = value;
                }
            }
            if keep_ranges {
                for ((key, persist), value) in keys.into_iter().zip(&values) {
                    if persist && let Some(value) = value {
                        self.cache.keep_range(key, value);
                    }
                }
            }
            for (i, piece, slot) in steps {
                let w = &mut work[i];
                if !w.complete {
                    continue;
                }
                match piece {
                    Piece::Zero(mut count) => {
                        const ZERO: [u8; 4096] = [2; 4096];
                        while count > 0 {
                            let n = count.min(ZERO.len() as u64) as usize;
                            w.hash.update(&ZERO[..n]);
                            count -= n as u64;
                            if let ControlFlow::Break(reason) = self.boundary.after_batch() {
                                return Err(WalkError::Stopped(reason));
                            }
                        }
                    }
                    Piece::Data { .. } => match &values[slot] {
                        Some(value) => {
                            for csum in value.chunks_exact(self.layout.csum_size) {
                                w.hash.update(&[1]);
                                w.hash.update(csum);
                            }
                        }
                        None => w.complete = false,
                    },
                }
            }
        }
    }
}
