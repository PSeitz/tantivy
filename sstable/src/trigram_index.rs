use std::borrow::Cow;
use std::cmp::Reverse;
use std::io;

use common::BinarySerializable;

use crate::vint;

const TARGET_CHUNK_BYTES: usize = 16_384;
const NO_CHUNK: u8 = u8::MAX;
const NUM_LETTERS: usize = 26;
const NUM_DIGITS: usize = 10;
const NUM_LETTER_TRIGRAMS: usize = NUM_LETTERS.pow(3);
/// Number of trigrams (`[a-z]^3` and `[0-9]^3`) mapped by [`trigram_to_id`].
pub const NUM_TRIGRAMS: usize = NUM_LETTER_TRIGRAMS + NUM_DIGITS.pow(3);

/// Encodes three bytes in `base..base + radix` as a 3-digit base-`radix` integer.
#[inline]
fn encode_trigram(trigram: [u8; 3], base: u8, radix: usize) -> usize {
    let [a, b, c] = trigram.map(|byte| (byte - base) as usize);
    (a * radix + b) * radix + c
}

/// Maps a trigram in `[a-z]^3` or `[0-9]^3` to an ID in `0..NUM_TRIGRAMS`.
#[inline]
pub fn trigram_to_id(trigram: [u8; 3]) -> Option<u16> {
    if trigram.iter().all(u8::is_ascii_lowercase) {
        Some(encode_trigram(trigram, b'a', NUM_LETTERS) as u16)
    } else if trigram.iter().all(u8::is_ascii_digit) {
        Some((NUM_LETTER_TRIGRAMS + encode_trigram(trigram, b'0', NUM_DIGITS)) as u16)
    } else {
        None
    }
}

/// Limits controlling which trigrams are stored in the trigram block index.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrigramIndexOptions {
    /// Target byte limit for the stored trigram chunks.
    ///
    /// At least one trigram is stored whenever any trigram is eligible.
    pub max_bytes: usize,
    /// Maximum percentage of SSTable blocks a stored trigram may appear in (`0.0..=100.0`).
    ///
    /// Trigrams appearing in too many blocks skip too few blocks to be worth storing.
    pub max_occurrence_percent: f64,
}

impl Default for TrigramIndexOptions {
    fn default() -> Self {
        Self {
            max_bytes: 400_000,
            max_occurrence_percent: 10.0,
        }
    }
}

/// Tracks which SSTable blocks contain each trigram while writing an SSTable,
/// then serializes the highest-scoring selective trigrams into score-ordered chunks.
///
/// Layout: `[chunk_0]..[chunk_{C-1}][chunk_table][chunk_table_len: u32][is_zstd: u8]`
///
/// Each chunk contains repeated
/// `(trigram_id: u16, encoded_len: vint, delta_vint(block_ids))`.
pub(crate) struct TrigramBlockIndexBuilder {
    options: TrigramIndexOptions,
    block_ids_by_trigram: Vec<Vec<u32>>,
    trigram_scores: Vec<u32>,
    current_block_id: u32,
}

impl TrigramBlockIndexBuilder {
    pub(crate) fn new(options: TrigramIndexOptions, trigram_scores: Vec<u32>) -> Self {
        assert!(
            (0.0..=100.0).contains(&options.max_occurrence_percent),
            "max_occurrence_percent must be in 0.0..=100.0, got {}",
            options.max_occurrence_percent
        );
        assert_eq!(trigram_scores.len(), NUM_TRIGRAMS);
        Self {
            options,
            block_ids_by_trigram: vec![Vec::new(); NUM_TRIGRAMS],
            trigram_scores,
            current_block_id: 0,
        }
    }

    pub(crate) fn add_key(&mut self, key: &[u8]) {
        let block_id = self.current_block_id;
        for window in key.windows(3) {
            if let Some(id) = trigram_to_id([window[0], window[1], window[2]]) {
                let block_ids = &mut self.block_ids_by_trigram[id as usize];
                if block_ids.last() != Some(&block_id) {
                    block_ids.push(block_id);
                }
            }
        }
    }

    pub(crate) fn finish_block(&mut self) {
        self.current_block_id += 1;
    }

    pub(crate) fn finish(self) -> io::Result<Option<Vec<u8>>> {
        let max_blocks_per_trigram = ((self.current_block_id as f64)
            * (self.options.max_occurrence_percent / 100.0))
            .floor() as usize;

        let mut eligible: Vec<u16> = (0..NUM_TRIGRAMS)
            .filter(|&id| {
                let blocks = &self.block_ids_by_trigram[id];
                self.trigram_scores[id] > 0
                    && !blocks.is_empty()
                    && blocks.len() <= max_blocks_per_trigram
            })
            .map(|id| id as u16)
            .collect();
        if eligible.is_empty() {
            return Ok(None);
        }
        eligible.sort_unstable_by_key(|&id| (Reverse(self.trigram_scores[id as usize]), id));

        let chunk_target_bytes = TARGET_CHUNK_BYTES
            .max(self.options.max_bytes / 128)
            .min(self.options.max_bytes);
        let mut output = Vec::new();
        let mut chunk_offsets = vec![0u32];
        let mut trigram_to_chunk = vec![NO_CHUNK; NUM_TRIGRAMS];
        let mut current_chunk = Vec::new();
        let mut encoded_block_ids = Vec::new();

        for (i, trigram_id) in eligible.iter().copied().enumerate() {
            let chunk_idx = (chunk_offsets.len() - 1) as u8;
            trigram_to_chunk[trigram_id as usize] = chunk_idx;

            encoded_block_ids.clear();
            let mut prev = 0u32;
            for &block_id in &self.block_ids_by_trigram[trigram_id as usize] {
                vint::serialize_into_vec(u64::from(block_id - prev), &mut encoded_block_ids);
                prev = block_id;
            }
            current_chunk.extend_from_slice(&trigram_id.to_le_bytes());
            vint::serialize_into_vec(encoded_block_ids.len() as u64, &mut current_chunk);
            current_chunk.extend_from_slice(&encoded_block_ids);

            if current_chunk.len() >= chunk_target_bytes || i + 1 == eligible.len() {
                output.extend_from_slice(&compress_chunk(&current_chunk)?);
                chunk_offsets.push(output.len() as u32);
                current_chunk.clear();
                if output.len() >= self.options.max_bytes
                    || chunk_offsets.len() - 1 == NO_CHUNK as usize
                {
                    break;
                }
            }
        }

        let mut raw_chunk_table = Vec::new();
        chunk_offsets.serialize(&mut raw_chunk_table)?;
        trigram_to_chunk.serialize(&mut raw_chunk_table)?;
        let chunk_table = compress_chunk(&raw_chunk_table)?;
        output.extend_from_slice(&chunk_table);
        output.extend_from_slice(&(chunk_table.len() as u32).to_le_bytes());
        output.push(u8::from(USE_ZSTD));
        Ok(Some(output))
    }
}

#[cfg(feature = "zstd-compression")]
const USE_ZSTD: bool = true;
#[cfg(not(feature = "zstd-compression"))]
const USE_ZSTD: bool = false;

#[cfg(feature = "zstd-compression")]
fn compress_chunk(raw: &[u8]) -> io::Result<Vec<u8>> {
    zstd::bulk::compress(raw, 3)
}

#[cfg(not(feature = "zstd-compression"))]
fn compress_chunk(raw: &[u8]) -> io::Result<Vec<u8>> {
    Ok(raw.to_vec())
}

#[cfg(feature = "zstd-compression")]
fn decompress_chunk(chunk: &[u8], is_zstd: bool) -> io::Result<Cow<'_, [u8]>> {
    if !is_zstd {
        return Ok(Cow::Borrowed(chunk));
    }
    let capacity = zstd::bulk::Decompressor::upper_bound(chunk).unwrap_or(1024 * 1024);
    let mut out = Vec::with_capacity(capacity);
    zstd::bulk::Decompressor::new()?.decompress_to_buffer(chunk, &mut out)?;
    Ok(Cow::Owned(out))
}

#[cfg(not(feature = "zstd-compression"))]
fn decompress_chunk(chunk: &[u8], is_zstd: bool) -> io::Result<Cow<'_, [u8]>> {
    if is_zstd {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "zstd-compression feature is not enabled",
        ));
    }
    Ok(Cow::Borrowed(chunk))
}

fn read_vint(data: &mut &[u8]) -> u64 {
    let (consumed, value) = vint::deserialize_read(data);
    *data = &data[consumed..];
    value
}

pub(crate) fn contains_trigram(substring: &[u8]) -> bool {
    substring
        .windows(3)
        .any(|w| trigram_to_id([w[0], w[1], w[2]]).is_some())
}

/// Maps stored trigrams to the SSTable block IDs containing them.
///
/// Each stored trigram lists every SSTable block containing it. Trigrams omitted from the
/// table are ignored when filtering blocks.
#[derive(Debug)]
pub(crate) struct TrigramBlockIndex<'a> {
    chunks: &'a [u8],
    is_zstd: bool,
    chunk_offsets: Vec<u32>,
    trigram_to_chunk: Vec<u8>,
}

impl<'a> TrigramBlockIndex<'a> {
    pub(crate) fn open(bytes: &'a [u8]) -> io::Result<Self> {
        let (body, footer) = bytes.split_at(bytes.len() - 5);
        let chunk_table_len = u32::deserialize(&mut &footer[..4])? as usize;
        let is_zstd = match footer[4] {
            0 => false,
            1 => true,
            tag => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown compression tag: {tag}"),
                ));
            }
        };
        let (chunks, compressed_chunk_table) = body.split_at(body.len() - chunk_table_len);

        let chunk_table_bytes = decompress_chunk(compressed_chunk_table, is_zstd)?;
        let mut cursor = chunk_table_bytes.as_ref();
        Ok(Self {
            chunks,
            is_zstd,
            chunk_offsets: Vec::<u32>::deserialize(&mut cursor)?,
            trigram_to_chunk: Vec::<u8>::deserialize(&mut cursor)?,
        })
    }

    /// Returns the sorted SSTable block IDs that contain every stored trigram of `substring`,
    /// or `None` when none of `substring`'s trigrams are stored.
    pub(crate) fn candidate_block_ids(&self, substring: &[u8]) -> io::Result<Option<Vec<u32>>> {
        let mut trigrams_by_chunk: Vec<(u8, u16)> = substring
            .windows(3)
            .filter_map(|w| trigram_to_id([w[0], w[1], w[2]]))
            .filter_map(|trigram_id| {
                let chunk_idx = self.trigram_to_chunk[trigram_id as usize];
                (chunk_idx != NO_CHUNK).then_some((chunk_idx, trigram_id))
            })
            .collect();
        trigrams_by_chunk.sort_unstable();
        trigrams_by_chunk.dedup();

        let mut chunk_groups = trigrams_by_chunk.chunk_by(|a, b| a.0 == b.0);
        let Some(first_chunk_trigrams) = chunk_groups.next() else {
            return Ok(None);
        };
        let mut candidates = self.candidate_block_ids_in_chunk(first_chunk_trigrams)?;
        for chunk_trigrams in chunk_groups {
            if candidates.is_empty() {
                break;
            }
            intersect_sorted(
                &mut candidates,
                &self.candidate_block_ids_in_chunk(chunk_trigrams)?,
            );
        }
        Ok(Some(candidates))
    }

    fn candidate_block_ids_in_chunk(&self, wanted_trigrams: &[(u8, u16)]) -> io::Result<Vec<u32>> {
        let chunk_idx = wanted_trigrams[0].0 as usize;
        let start = self.chunk_offsets[chunk_idx] as usize;
        let end = self.chunk_offsets[chunk_idx + 1] as usize;
        let chunk_bytes = decompress_chunk(&self.chunks[start..end], self.is_zstd)?;
        let mut block_id_lists = chunk_trigrams(&chunk_bytes)
            .filter(|(id, _)| wanted_trigrams.iter().any(|&(_, wanted)| wanted == *id))
            .map(|(_, encoded_block_ids)| decode_block_ids(encoded_block_ids));
        let mut candidates = block_id_lists.next().unwrap_or_default();
        for block_ids in block_id_lists {
            intersect_sorted(&mut candidates, &block_ids);
            if candidates.is_empty() {
                break;
            }
        }
        Ok(candidates)
    }
}

fn chunk_trigrams(mut chunk_bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if chunk_bytes.is_empty() {
            return None;
        }
        let trigram_id = u16::from_le_bytes([chunk_bytes[0], chunk_bytes[1]]);
        chunk_bytes = &chunk_bytes[2..];
        let encoded_len = read_vint(&mut chunk_bytes) as usize;
        let (encoded_block_ids, rest) = chunk_bytes.split_at(encoded_len);
        chunk_bytes = rest;
        Some((trigram_id, encoded_block_ids))
    })
}

fn decode_block_ids(mut encoded_block_ids: &[u8]) -> Vec<u32> {
    let mut block_ids = Vec::new();
    let mut prev = 0u32;
    while !encoded_block_ids.is_empty() {
        prev += read_vint(&mut encoded_block_ids) as u32;
        block_ids.push(prev);
    }
    block_ids
}

fn intersect_sorted(left: &mut Vec<u32>, right: &[u32]) {
    let mut right_idx = 0;
    left.retain(|&block_id| {
        while right_idx < right.len() && right[right_idx] < block_id {
            right_idx += 1;
        }
        right.get(right_idx) == Some(&block_id)
    });
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::future::Future;
    use std::ops::Range;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use common::file_slice::{FileHandle, FileSlice};
    use common::{HasLen, OwnedBytes};
    use futures_util::FutureExt;
    use tantivy_fst::Automaton;
    use tantivy_fst::automaton::Subsequence;

    use super::*;
    use crate::{Dictionary, MonotonicU64SSTable, SSTable, Streamer};

    #[derive(Debug)]
    struct CountingHandle {
        bytes: OwnedBytes,
        bytes_read: AtomicUsize,
    }

    impl HasLen for CountingHandle {
        fn len(&self) -> usize {
            self.bytes.len()
        }
    }

    impl FileHandle for CountingHandle {
        fn read_bytes(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
            self.bytes_read.fetch_add(range.len(), Ordering::Relaxed);
            Ok(self.bytes.slice(range))
        }

        fn read_bytes_async<'life0, 'async_trait>(
            &'life0 self,
            range: Range<usize>,
        ) -> Pin<Box<dyn Future<Output = io::Result<OwnedBytes>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move { self.read_bytes(range) })
        }
    }

    fn build_test_sstable(options: Option<TrigramIndexOptions>) -> Vec<u8> {
        let mut keys = Vec::new();
        for group in 0..40usize {
            for item in 0..20usize {
                let mut key = format!("grp{group:02}_{item:03}");
                if group % 2 == 0 && item == 0 {
                    key.push_str("_common");
                }
                if (group == 3 && item == 5) || (group == 27 && item == 11) {
                    key.push_str("_datadog");
                }
                if group == 12 && item == 7 {
                    key.push_str("_alpha_98765");
                }
                if group == 18 && item == 3 {
                    key.push_str("_beta");
                }
                if group == 31 && item == 9 {
                    key.push_str("_gamma");
                }
                keys.push(key);
            }
        }
        keys.sort();

        let mut bytes = Vec::new();
        let mut writer = MonotonicU64SSTable::writer(&mut bytes);
        writer.set_block_len(256);
        if let Some(options) = options {
            let mut trigram_scores = vec![100u32; NUM_TRIGRAMS];
            for (trigram, score) in [
                (*b"dat", 10_000),
                (*b"dog", 10_000),
                (*b"987", 10_000),
                (*b"alp", 5_000),
                (*b"bet", 5_000),
                (*b"gam", 5_000),
            ] {
                trigram_scores[trigram_to_id(trigram).unwrap() as usize] = score;
            }
            writer.enable_trigram_index(options, trigram_scores);
        }
        for (i, key) in keys.iter().enumerate() {
            writer.insert_key(key.as_bytes()).unwrap();
            writer.insert_value(&(i as u64)).unwrap();
        }
        writer.finish().unwrap();
        bytes
    }

    fn collect<A: Automaton>(
        mut stream: Streamer<'_, MonotonicU64SSTable, A>,
    ) -> Vec<(Vec<u8>, u64, u64)>
    where
        A::State: Clone,
    {
        let mut hits = Vec::new();
        while stream.advance() {
            hits.push((stream.key().to_vec(), *stream.value(), stream.term_ord()));
        }
        hits
    }

    #[test]
    fn test_trigram_to_id() {
        let mut seen = HashSet::with_capacity(NUM_TRIGRAMS);
        for a in b'a'..=b'z' {
            for b in b'a'..=b'z' {
                for c in b'a'..=b'z' {
                    let id = trigram_to_id([a, b, c]).unwrap();
                    assert!((id as usize) < NUM_TRIGRAMS);
                    assert!(seen.insert(id));
                }
            }
        }
        for a in b'0'..=b'9' {
            for b in b'0'..=b'9' {
                for c in b'0'..=b'9' {
                    let id = trigram_to_id([a, b, c]).unwrap();
                    assert!((id as usize) < NUM_TRIGRAMS);
                    assert!(seen.insert(id));
                }
            }
        }
        assert_eq!(seen.len(), NUM_TRIGRAMS);
        for invalid in [*b"a1b", *b"a b", *b"FOO", *b"a_b"] {
            assert_eq!(trigram_to_id(invalid), None);
        }
    }

    #[test]
    fn test_trigram_index_sync_async_bounds_and_without_keys() {
        let bytes = build_test_sstable(Some(TrigramIndexOptions {
            max_bytes: 64_000,
            max_occurrence_percent: 25.0,
        }));
        let handle = Arc::new(CountingHandle {
            bytes: OwnedBytes::new(bytes),
            bytes_read: AtomicUsize::new(0),
        });
        let dict = Dictionary::<MonotonicU64SSTable>::open(FileSlice::new(handle.clone())).unwrap();
        let trigram_index_len = dict
            .trigram_index_slice
            .as_ref()
            .expect("trigram index slice should be present")
            .num_bytes()
            .get_bytes() as usize;

        for substring in [
            "datadog",
            "alpha",
            "98765",
            "common",  // > 25% of blocks -> dropped
            "da",      // < 3 bytes -> no trigrams
            "a1_b2",   // unsupported characters -> no trigrams
            "dat_gam", // disjoint trigrams -> empty intersection
            "nonexistent",
        ] {
            handle.bytes_read.store(0, Ordering::Relaxed);
            let expected = collect(
                dict.search(Subsequence::new(substring))
                    .into_stream()
                    .unwrap(),
            );
            let unpruned_bytes = handle.bytes_read.swap(0, Ordering::Relaxed);

            let sync_hits = collect(
                dict.search(Subsequence::new(substring))
                    .filter_blocks_by_substring(substring)
                    .into_stream()
                    .unwrap(),
            );
            let pruned_bytes = handle.bytes_read.swap(0, Ordering::Relaxed);
            assert_eq!(sync_hits, expected);
            if substring == "datadog" {
                assert_eq!(sync_hits.len(), 2);
                let data_bytes = pruned_bytes - trigram_index_len;
                assert!(data_bytes < unpruned_bytes / 3);
            }
            if matches!(substring, "da" | "a1_b2") {
                assert_eq!(pruned_bytes, unpruned_bytes);
            }

            let async_hits = collect(
                dict.search(Subsequence::new(substring))
                    .filter_blocks_by_substring(substring)
                    .into_stream_async()
                    .now_or_never()
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(async_hits, expected);
            if substring == "dat_gam" {
                assert!(async_hits.is_empty());
            }
        }

        let bounded_hits = collect(
            dict.search(Subsequence::new("datadog"))
                .ge(b"grp10")
                .lt(b"grp30")
                .filter_blocks_by_substring("datadog")
                .into_stream()
                .unwrap(),
        );
        assert_eq!(bounded_hits.len(), 1);
        assert_eq!(bounded_hits[0].1, bounded_hits[0].2);

        let range_hits = collect(
            dict.range()
                .filter_blocks_by_substring("datadog")
                .into_stream()
                .unwrap(),
        );
        assert!(range_hits.len() < dict.num_terms() / 4);
        assert!(range_hits.iter().all(|(_, val, ord)| val == ord));

        let mut without_keys_stream = dict
            .search(Subsequence::new("datadog"))
            .filter_blocks_by_substring("datadog")
            .without_keys()
            .into_stream()
            .unwrap();
        let mut count = 0;
        while without_keys_stream.advance() {
            assert_eq!(*without_keys_stream.value(), without_keys_stream.term_ord());
            count += 1;
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn test_trigram_index_max_bytes_multi_chunk_and_v3_fallback() {
        // Multi-chunk build stops once compressed chunks reach max_bytes.
        let mut builder = TrigramBlockIndexBuilder::new(
            TrigramIndexOptions {
                max_bytes: 20_000,
                max_occurrence_percent: 50.0,
            },
            vec![1; NUM_TRIGRAMS],
        );
        for block_id in 0..6_000u32 {
            for offset in 0..20u32 {
                let id = (block_id.wrapping_mul(2_654_435_761)
                    ^ offset.wrapping_mul(2_246_822_519))
                    % 2_000;
                let a = b'a' + (id % 26) as u8;
                let b = b'a' + ((id / 26) % 26) as u8;
                let c = b'a' + ((id / 676) % 26) as u8;
                builder.add_key(&[a, b, c]);
            }
            builder.finish_block();
        }
        let multi_chunk = builder.finish().unwrap().expect("trigrams should fit");
        let index = TrigramBlockIndex::open(&multi_chunk).unwrap();
        let stored_trigrams = index
            .trigram_to_chunk
            .iter()
            .filter(|&&chunk_idx| chunk_idx != NO_CHUNK)
            .count();
        assert!(index.chunk_offsets.len() > 2, "expected multiple chunks");
        assert!(stored_trigrams < 2_000, "should stop near max_bytes");
        assert!(index.candidate_block_ids(b"aaa").unwrap().is_some());

        // Tight max_bytes still stores at least 1 trigram.
        let tiny_budget = build_test_sstable(Some(TrigramIndexOptions {
            max_bytes: 0,
            max_occurrence_percent: 25.0,
        }));
        let tiny_dict =
            Dictionary::<MonotonicU64SSTable>::from_bytes(OwnedBytes::new(tiny_budget)).unwrap();
        let tiny_bytes = tiny_dict
            .trigram_index_slice
            .as_ref()
            .unwrap()
            .read_bytes()
            .unwrap();
        let tiny_stored = TrigramBlockIndex::open(&tiny_bytes)
            .unwrap()
            .trigram_to_chunk
            .iter()
            .filter(|&&chunk_idx| chunk_idx != NO_CHUNK)
            .count();
        assert_eq!(tiny_stored, 1);

        // Disabled or 0 eligible trigrams fall back to v3.
        for options in [
            None,
            Some(TrigramIndexOptions {
                max_bytes: 64_000,
                max_occurrence_percent: 0.0,
            }),
        ] {
            let bytes = build_test_sstable(options);
            let version = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap());
            assert_eq!(version, 3);
            let dict =
                Dictionary::<MonotonicU64SSTable>::from_bytes(OwnedBytes::new(bytes)).unwrap();
            assert!(dict.trigram_index_slice.is_none());
        }
    }
}
