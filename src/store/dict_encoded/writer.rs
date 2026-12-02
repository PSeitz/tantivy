use std::hash::{Hash, Hasher};
use std::io;
use std::ops::Range;

use columnar::MonotonicallyMappableToU128;
use common::{f64_to_u64, BinarySerializable, VInt};
use rustc_hash::FxHasher;
use smallvec::SmallVec;

use super::{encode_path_segment, zigzag_encode, BlobCompressor};
use crate::schema::document::{
    type_codes, BinaryValueSerializer, Document, OwnedValue, PathItem, ReferenceValue,
    ReferenceValueLeaf, Value,
};
use crate::schema::Schema;

const EMPTY_BUCKET: u32 = u32::MAX;
const UNMAPPED_PATH: u32 = u32::MAX;

/// 2,048 sets x 2 ways = 4,096 cached values (32 KB, L1d-resident).
const DICT_SET_BITS: u32 = 11;
const DICT_SET_COUNT: usize = 1usize << DICT_SET_BITS;
const DICT_SET_MASK: usize = DICT_SET_COUNT - 1;
const MAX_DICT_CACHE_VALUE_LEN: usize = 256;

/// Open-addressed hash table of `u32` IDs whose keys live in external slices.
#[derive(Default)]
struct IdHashTable {
    buckets: Vec<u32>,
    len: usize,
}

impl IdHashTable {
    #[inline]
    fn clear(&mut self) {
        self.buckets.fill(EMPTY_BUCKET);
        self.len = 0;
    }

    #[inline]
    fn hash<K: Hash + ?Sized>(key: &K) -> u64 {
        let mut hasher = FxHasher::default();
        key.hash(&mut hasher);
        hasher.finish()
    }

    #[inline]
    fn find<'a, K: PartialEq + ?Sized + 'a>(
        &self,
        hash: u64,
        key: &K,
        key_for_id: impl Fn(u32) -> &'a K,
    ) -> Option<u32> {
        if self.buckets.is_empty() {
            return None;
        }
        let mask = self.buckets.len() - 1;
        let mut bucket = (hash as usize) & mask;
        loop {
            let id = self.buckets[bucket];
            if id == EMPTY_BUCKET {
                return None;
            }
            if key_for_id(id) == key {
                return Some(id);
            }
            bucket = (bucket + 1) & mask;
        }
    }

    fn insert(&mut self, hash: u64, id: u32, hash_for_id: impl Fn(u32) -> u64) {
        if (self.len + 1) * 4 >= self.buckets.len() * 3 {
            let new_cap = (self.buckets.len() * 2).max(16);
            self.rehash(new_cap, hash_for_id);
        }
        let mask = self.buckets.len() - 1;
        let mut bucket = (hash as usize) & mask;
        while self.buckets[bucket] != EMPTY_BUCKET {
            bucket = (bucket + 1) & mask;
        }
        self.buckets[bucket] = id;
        self.len += 1;
    }

    fn rehash(&mut self, new_cap: usize, hash_for_id: impl Fn(u32) -> u64) {
        let mut new_buckets = vec![EMPTY_BUCKET; new_cap];
        let mask = new_cap - 1;
        for &id in &self.buckets {
            if id == EMPTY_BUCKET {
                continue;
            }
            let mut bucket = (hash_for_id(id) as usize) & mask;
            while new_buckets[bucket] != EMPTY_BUCKET {
                bucket = (bucket + 1) & mask;
            }
            new_buckets[bucket] = id;
        }
        self.buckets = new_buckets;
    }
}

#[derive(Clone, Copy)]
struct DictValueSpan {
    start: u32,
    end: u32,
    first_path_id: u32,
}

/// Block-global value dictionary using a fixed-size 2-way set-associative cache.
///
/// Each 64-bit cache word packs `(generation << 48) | (hash_tag << 32) | value_id`.
/// Collisions evict in place and append a duplicate value rather than probing or resizing, so
/// high-cardinality columns avoid table growth while repeated values deduplicate in O(1).
struct ValueDict {
    bytes: Vec<u8>,
    spans: Vec<DictValueSpan>,
    sets: Vec<[u64; 2]>,
    generation: u16,
}

impl Default for ValueDict {
    fn default() -> Self {
        Self {
            bytes: Vec::new(),
            spans: Vec::new(),
            sets: vec![[0u64; 2]; DICT_SET_COUNT],
            generation: 1,
        }
    }
}

impl ValueDict {
    #[inline]
    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.sets.fill([0u64; 2]);
            self.generation = 1;
        }
    }

    #[inline]
    fn checkpoint(&self) -> (usize, usize) {
        (self.bytes.len(), self.spans.len())
    }

    fn rollback(&mut self, (bytes_len, spans_len): (usize, usize)) {
        if self.spans.len() != spans_len {
            self.bytes.truncate(bytes_len);
            self.spans.truncate(spans_len);
            self.bump_generation();
        }
    }

    fn take_values(&mut self) -> (Vec<u8>, Vec<DictValueSpan>) {
        let bytes = std::mem::take(&mut self.bytes);
        let spans = std::mem::take(&mut self.spans);
        self.bump_generation();
        (bytes, spans)
    }

    #[inline]
    fn intern(&mut self, path_id: u32, value: &[u8]) -> u32 {
        if value.len() > MAX_DICT_CACHE_VALUE_LEN {
            return self.push_unique(path_id, value);
        }
        let hash = IdHashTable::hash(value);
        let set_idx = (hash as usize) & DICT_SET_MASK;
        let want_upper = ((self.generation as u64) << 48) | (((hash >> 16) & 0xffff) << 32);

        let set = self.sets[set_idx];
        for word in set {
            if (word & 0xffff_ffff_0000_0000) == want_upper {
                let id = word as u32;
                let span = self.spans[id as usize];
                if &self.bytes[span.start as usize..span.end as usize] == value {
                    return id;
                }
            }
        }

        let id = self.push_unique(path_id, value);
        let way = if (set[0] >> 48) as u16 != self.generation {
            0
        } else if (set[1] >> 48) as u16 != self.generation {
            1
        } else {
            ((hash >> 32) & 1) as usize
        };
        self.sets[set_idx][way] = want_upper | (id as u64);
        id
    }

    #[inline]
    fn push_unique(&mut self, path_id: u32, value: &[u8]) -> u32 {
        let start = self.bytes.len() as u32;
        self.bytes.extend_from_slice(value);
        let end = self.bytes.len() as u32;
        let id = self.spans.len() as u32;
        self.spans.push(DictValueSpan {
            start,
            end,
            first_path_id: path_id,
        });
        id
    }

    fn allocated_bytes(&self) -> usize {
        self.bytes.capacity()
            + self.spans.capacity() * std::mem::size_of::<DictValueSpan>()
            + self.sets.capacity() * std::mem::size_of::<[u64; 2]>()
    }
}

struct StagedColumn {
    path_id: u32,
    /// `0` for a scalar value, `>= 1` for a multi-value field or JSON array element count.
    multi_value_count: u32,
    value_indices: SmallVec<[u32; 1]>,
}

/// Completed uncompressed block ready to be compressed.
pub(crate) struct UncompressedDictBlock {
    path_ranges: Vec<Range<usize>>,
    path_bytes: Vec<u8>,
    shapes: Vec<Vec<u32>>,
    doc_shape_ids: Vec<u32>,
    dict_bytes: Vec<u8>,
    dict_spans: Vec<DictValueSpan>,
    col_value_counts: Vec<u32>,
    col_multi_value_counts: Vec<Vec<u32>>,
    value_pairs: Vec<(u32, u32)>,
}

impl UncompressedDictBlock {
    #[inline]
    pub(crate) fn num_docs(&self) -> u32 {
        self.doc_shape_ids.len() as u32
    }
}

/// Accumulates documents into a `DocStoreVersion::DictEncoded` block.
#[derive(Default)]
pub(crate) struct DictEncodedBlockBuilder {
    path_ranges: Vec<Range<usize>>,
    path_bytes: Vec<u8>,
    path_lookup: IdHashTable,

    /// Maps document-local `doc_path_id` to block `path_id` (`UNMAPPED_PATH` when unseen).
    doc_path_to_block_path: Vec<u32>,

    shapes: Vec<Vec<u32>>,
    shape_lookup: IdHashTable,
    last_shape_id: Option<u32>,
    doc_shape_ids: Vec<u32>,

    value_dict: ValueDict,
    col_value_counts: Vec<u32>,
    col_row_counts: Vec<u32>,
    col_multi_value_counts: Vec<Vec<u32>>,
    value_pairs: Vec<(u32, u32)>,

    /// Per-path `(doc_gen << 32) | staged_col_idx` for O(1) duplicate-path merging within a doc.
    path_staged_col: Vec<u64>,
    staged_doc_gen: u32,

    /// Reused per-document staging buffers.
    staged_columns: Vec<StagedColumn>,
    staged_path_ids: Vec<u32>,
    /// Per-staged-path `(value_count, multi_value_count)` for the `for_each_stored_path` fast
    /// path.
    staged_col_counts: Vec<(u32, u32)>,
    staged_value_bytes: Vec<u8>,
    staged_value_ranges: Vec<(u32, u32)>,
    value_buf: Vec<u8>,
    path_buf: Vec<u8>,

    estimated_uncompressed_bytes: usize,
}

impl DictEncodedBlockBuilder {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.doc_shape_ids.is_empty()
    }

    #[inline]
    pub(crate) fn estimated_uncompressed_bytes(&self) -> usize {
        self.estimated_uncompressed_bytes
    }

    pub(crate) fn allocated_bytes(&self) -> usize {
        let shape_bytes: usize = self.shapes.iter().map(|s| s.capacity() * 4).sum();
        let mv_bytes: usize = self
            .col_multi_value_counts
            .iter()
            .map(|v| v.capacity() * 4)
            .sum();
        self.path_bytes.capacity()
            + self.path_ranges.capacity() * std::mem::size_of::<Range<usize>>()
            + self.path_lookup.buckets.capacity() * 4
            + self.doc_path_to_block_path.capacity() * 4
            + self.doc_shape_ids.capacity() * 4
            + shape_bytes
            + self.value_dict.allocated_bytes()
            + self.col_value_counts.capacity() * 4
            + self.col_row_counts.capacity() * 4
            + self.path_staged_col.capacity() * 8
            + mv_bytes
            + self.value_pairs.capacity() * 8
            + self.staged_value_bytes.capacity()
    }

    /// Adds a document to the current block.
    pub(crate) fn add_document<D: Document>(&mut self, doc: &D, schema: &Schema) {
        if self.add_from_stored_paths(doc, schema) {
            return;
        }
        self.stage_from_fields(doc, schema);
        self.append_staged_document();
    }

    /// Takes the accumulated block and clears the builder for the next block.
    pub(crate) fn take_block(&mut self) -> UncompressedDictBlock {
        let (dict_bytes, dict_spans) = self.value_dict.take_values();
        let block = UncompressedDictBlock {
            path_ranges: std::mem::take(&mut self.path_ranges),
            path_bytes: std::mem::take(&mut self.path_bytes),
            shapes: std::mem::take(&mut self.shapes),
            doc_shape_ids: std::mem::take(&mut self.doc_shape_ids),
            dict_bytes,
            dict_spans,
            col_value_counts: std::mem::take(&mut self.col_value_counts),
            col_multi_value_counts: std::mem::take(&mut self.col_multi_value_counts),
            value_pairs: std::mem::take(&mut self.value_pairs),
        };
        self.path_lookup.clear();
        self.doc_path_to_block_path.clear();
        self.shape_lookup.clear();
        self.col_row_counts.clear();
        self.path_staged_col.clear();
        self.last_shape_id = None;
        self.estimated_uncompressed_bytes = 0;
        block
    }

    #[inline]
    fn begin_staging_doc(&mut self) {
        self.staged_columns.clear();
        self.staged_path_ids.clear();
        self.staged_col_counts.clear();
        self.staged_doc_gen = self.staged_doc_gen.wrapping_add(1);
        if self.staged_doc_gen == 0 {
            self.path_staged_col.fill(0);
            self.staged_doc_gen = 1;
        }
    }

    #[inline]
    fn intern_path(&mut self, bytes: &[u8]) -> u32 {
        let hash = IdHashTable::hash(bytes);
        if let Some(id) = self.path_lookup.find(hash, bytes, |id| {
            &self.path_bytes[self.path_ranges[id as usize].clone()]
        }) {
            return id;
        }
        let id = self.path_ranges.len() as u32;
        let start = self.path_bytes.len();
        self.path_bytes.extend_from_slice(bytes);
        let end = self.path_bytes.len();
        self.path_ranges.push(start..end);
        self.col_value_counts.push(0);
        self.col_row_counts.push(0);
        self.col_multi_value_counts.push(Vec::new());
        self.path_staged_col.push(0);
        let path_ranges = &self.path_ranges;
        let path_bytes = &self.path_bytes;
        self.path_lookup.insert(hash, id, |path_id| {
            IdHashTable::hash(&path_bytes[path_ranges[path_id as usize].clone()])
        });
        id
    }

    #[inline]
    fn intern_path_buf(&mut self) -> u32 {
        let path_buf = std::mem::take(&mut self.path_buf);
        let id = self.intern_path(&path_buf);
        self.path_buf = path_buf;
        id
    }

    #[inline]
    fn map_doc_path_id<D: Document>(&mut self, doc: &D, doc_path_id: u32) -> u32 {
        let idx = doc_path_id as usize;
        if let Some(&path_id) = self.doc_path_to_block_path.get(idx) {
            if path_id != UNMAPPED_PATH {
                return path_id;
            }
        }
        let path_bytes = doc
            .resolve_stored_path(doc_path_id)
            .expect("Document::resolve_stored_path must resolve every emitted path_id");
        let path_id = self.intern_path(path_bytes);
        if idx >= self.doc_path_to_block_path.len() {
            self.doc_path_to_block_path.resize(idx + 1, UNMAPPED_PATH);
        }
        self.doc_path_to_block_path[idx] = path_id;
        path_id
    }

    #[inline]
    fn push_col_multi_value_count(&mut self, path_idx: usize, multi_value_count: u32) {
        let counts = &mut self.col_multi_value_counts[path_idx];
        if !counts.is_empty() {
            counts.push(multi_value_count);
        } else if multi_value_count != 0 {
            counts.resize(self.col_row_counts[path_idx] as usize, 0);
            counts.push(multi_value_count);
        }
        self.col_row_counts[path_idx] += 1;
    }

    /// Adds a document via `for_each_stored_path` in a single pass, interning each serialized
    /// value directly into the block dictionary and rolling back on the rare fallback.
    /// Returns `false` when the document requests falling back to `iter_fields_and_values`.
    fn add_from_stored_paths<D: Document>(&mut self, doc: &D, schema: &Schema) -> bool {
        self.begin_staging_doc();

        let saved_value_pairs = self.value_pairs.len();
        let saved_dict = self.value_dict.checkpoint();
        let mut array_remaining: usize = 0;
        let mut doc_bytes: usize = 0;

        let completed = doc.for_each_stored_path(schema, &mut |doc_path_id, item| {
            let path_id = self.map_doc_path_id(doc, doc_path_id);
            if array_remaining > 0 {
                debug_assert!(matches!(item, PathItem::Leaf(_)));
                self.value_buf.clear();
                write_v2_path_item(&mut self.value_buf, item);
                doc_bytes += self.value_buf.len();
                let value_id = self.value_dict.intern(path_id, &self.value_buf);
                self.value_pairs.push((path_id, value_id));
                array_remaining -= 1;
                return;
            }
            if let PathItem::Array(len) = item {
                if len > 0 {
                    let col_idx = self.staged_path_ids.len();
                    self.path_staged_col[path_id as usize] =
                        ((self.staged_doc_gen as u64) << 32) | (col_idx as u64);
                    self.staged_path_ids.push(path_id);
                    self.staged_col_counts.push((len as u32, len as u32));
                    array_remaining = len;
                    return;
                }
            }
            self.value_buf.clear();
            write_v2_path_item(&mut self.value_buf, item);
            doc_bytes += self.value_buf.len();
            let value_id = self.value_dict.intern(path_id, &self.value_buf);
            self.value_pairs.push((path_id, value_id));

            let packed = self.path_staged_col[path_id as usize];
            if (packed >> 32) as u32 == self.staged_doc_gen {
                let entry = &mut self.staged_col_counts[(packed as u32) as usize];
                entry.0 += 1;
                entry.1 = entry.0;
            } else {
                let col_idx = self.staged_path_ids.len();
                self.path_staged_col[path_id as usize] =
                    ((self.staged_doc_gen as u64) << 32) | (col_idx as u64);
                self.staged_path_ids.push(path_id);
                self.staged_col_counts.push((1, 0));
            }
        });

        if !completed {
            self.value_pairs.truncate(saved_value_pairs);
            self.value_dict.rollback(saved_dict);
            return false;
        }
        debug_assert_eq!(array_remaining, 0);

        self.push_doc_shape();
        for idx in 0..self.staged_path_ids.len() {
            let path_idx = self.staged_path_ids[idx] as usize;
            let (val_count, mv_count) = self.staged_col_counts[idx];
            self.col_value_counts[path_idx] += val_count;
            self.push_col_multi_value_count(path_idx, mv_count);
        }
        self.estimated_uncompressed_bytes += doc_bytes + self.staged_path_ids.len() * 8;
        true
    }

    fn stage_from_fields<D: Document>(&mut self, doc: &D, schema: &Schema) {
        self.begin_staging_doc();
        self.staged_value_bytes.clear();
        self.staged_value_ranges.clear();

        for (field, value) in doc.iter_fields_and_values() {
            let field_entry = schema.get_field_entry(field);
            if !field_entry.is_stored() {
                continue;
            }
            self.path_buf.clear();
            encode_path_segment(&mut self.path_buf, field_entry.name());
            match value.as_value() {
                ReferenceValue::Object(obj)
                    if obj.len() > 0
                        && doc
                            .iter_fields_and_values()
                            .filter(|(f, _)| *f == field)
                            .take(2)
                            .count()
                            == 1 =>
                {
                    self.stage_object::<D::Value<'_>>(obj);
                }
                other => {
                    let path_id = self.intern_path_buf();
                    let value_idx = self.stage_value_bytes(|buf| write_v2_value(buf, other));
                    self.stage_scalar_value(path_id, value_idx);
                }
            }
        }
    }

    fn stage_object<'a, V: Value<'a>>(&mut self, obj: V::ObjectIter) {
        let base_len = self.path_buf.len();
        for (key, value) in obj {
            self.path_buf.truncate(base_len);
            encode_path_segment(&mut self.path_buf, key);
            match value.as_value() {
                ReferenceValue::Object(child_obj) if child_obj.len() > 0 => {
                    self.stage_object::<V>(child_obj);
                }
                ReferenceValue::Array(arr) => {
                    self.stage_nested_array::<V>(arr);
                }
                other => {
                    let path_id = self.intern_path_buf();
                    let value_idx = self.stage_value_bytes(|buf| {
                        BinaryValueSerializer::new(buf)
                            .serialize_value(other)
                            .unwrap();
                    });
                    self.stage_scalar_value(path_id, value_idx);
                }
            }
        }
        self.path_buf.truncate(base_len);
    }

    fn stage_nested_array<'a, V: Value<'a>>(&mut self, arr: V::ArrayIter) {
        let path_id = self.intern_path_buf();
        let len = arr.len();
        if len == 0 {
            let value_idx = self.stage_value_bytes(|buf| {
                buf.push(type_codes::ARRAY_CODE);
                VInt(0).serialize(buf).unwrap();
            });
            self.stage_scalar_value(path_id, value_idx);
            return;
        }

        // Flatten leaf-only arrays into separate dictionary values; serialize arrays containing
        // nested objects or arrays as a single Tantivy ARRAY_CODE value.
        let value_bytes_mark = self.staged_value_bytes.len();
        let value_ranges_mark = self.staged_value_ranges.len();
        let mut elem_indices: SmallVec<[u32; 1]> = SmallVec::with_capacity(len);
        let mut all_leaves = true;
        let mut buffered_values: Vec<V> = Vec::new();

        for elem in arr {
            if all_leaves {
                match elem.as_value() {
                    ReferenceValue::Leaf(leaf) => {
                        let idx = self.stage_value_bytes(|buf| {
                            BinaryValueSerializer::new(buf)
                                .serialize_value(ReferenceValue::Leaf::<&OwnedValue>(leaf))
                                .unwrap();
                        });
                        elem_indices.push(idx);
                    }
                    _ => {
                        all_leaves = false;
                        self.staged_value_bytes.truncate(value_bytes_mark);
                        self.staged_value_ranges.truncate(value_ranges_mark);
                    }
                }
            }
            buffered_values.push(elem);
        }

        if all_leaves {
            let col_idx = self.staged_columns.len();
            self.path_staged_col[path_id as usize] =
                ((self.staged_doc_gen as u64) << 32) | (col_idx as u64);
            self.staged_columns.push(StagedColumn {
                path_id,
                multi_value_count: len as u32,
                value_indices: elem_indices,
            });
            self.staged_path_ids.push(path_id);
        } else {
            let value_idx = self.stage_value_bytes(|buf| {
                buf.push(type_codes::ARRAY_CODE);
                VInt(buffered_values.len() as u64).serialize(buf).unwrap();
                for elem in buffered_values {
                    BinaryValueSerializer::new(buf)
                        .serialize_value(elem.as_value())
                        .unwrap();
                }
            });
            self.stage_scalar_value(path_id, value_idx);
        }
    }

    #[inline]
    fn stage_value_bytes(&mut self, write_value: impl FnOnce(&mut Vec<u8>)) -> u32 {
        let start = self.staged_value_bytes.len() as u32;
        write_value(&mut self.staged_value_bytes);
        let end = self.staged_value_bytes.len() as u32;
        let value_idx = self.staged_value_ranges.len() as u32;
        self.staged_value_ranges.push((start, end));
        value_idx
    }

    #[inline]
    fn stage_scalar_value(&mut self, path_id: u32, value_idx: u32) {
        let packed = self.path_staged_col[path_id as usize];
        if (packed >> 32) as u32 == self.staged_doc_gen {
            let existing = &mut self.staged_columns[(packed as u32) as usize];
            existing.value_indices.push(value_idx);
            existing.multi_value_count = existing.value_indices.len() as u32;
            return;
        }
        let col_idx = self.staged_columns.len();
        self.path_staged_col[path_id as usize] =
            ((self.staged_doc_gen as u64) << 32) | (col_idx as u64);
        let mut value_indices = SmallVec::new();
        value_indices.push(value_idx);
        self.staged_columns.push(StagedColumn {
            path_id,
            multi_value_count: 0,
            value_indices,
        });
        self.staged_path_ids.push(path_id);
    }

    fn append_staged_document(&mut self) {
        self.push_doc_shape();
        self.estimated_uncompressed_bytes +=
            self.staged_value_bytes.len() + self.staged_columns.len() * 8;

        for staged_idx in 0..self.staged_columns.len() {
            let path_id = self.staged_columns[staged_idx].path_id;
            let multi_value_count = self.staged_columns[staged_idx].multi_value_count;
            let num_values = self.staged_columns[staged_idx].value_indices.len();
            let path_idx = path_id as usize;
            self.col_value_counts[path_idx] += num_values as u32;
            for i in 0..num_values {
                let value_idx = self.staged_columns[staged_idx].value_indices[i];
                let (start, end) = self.staged_value_ranges[value_idx as usize];
                let value_bytes = &self.staged_value_bytes[start as usize..end as usize];
                let value_id = self.value_dict.intern(path_id, value_bytes);
                self.value_pairs.push((path_id, value_id));
            }
            self.push_col_multi_value_count(path_idx, multi_value_count);
        }
    }

    #[inline]
    fn push_doc_shape(&mut self) -> u32 {
        let shape_id = match self.last_shape_id {
            Some(last_id) if self.shapes[last_id as usize] == self.staged_path_ids => last_id,
            _ => {
                let hash = IdHashTable::hash(self.staged_path_ids.as_slice());
                if let Some(id) =
                    self.shape_lookup
                        .find(hash, self.staged_path_ids.as_slice(), |id| {
                            self.shapes[id as usize].as_slice()
                        })
                {
                    id
                } else {
                    let id = self.shapes.len() as u32;
                    self.shapes.push(self.staged_path_ids.clone());
                    let shapes = &self.shapes;
                    self.shape_lookup.insert(hash, id, |shape_id| {
                        IdHashTable::hash(shapes[shape_id as usize].as_slice())
                    });
                    id
                }
            }
        };
        self.last_shape_id = Some(shape_id);
        self.doc_shape_ids.push(shape_id);
        shape_id
    }
}

/// Serializes and compresses an [`UncompressedDictBlock`] into `out`.
pub(crate) fn compress_dict_block(
    block: &UncompressedDictBlock,
    compression_level: Option<i32>,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    out.clear();

    let num_paths = block.path_ranges.len();
    let num_unique = block.dict_spans.len();

    // 1. Metadata blob: LCP paths, sorted-delta shapes, doc_shape_ids, per-path counts, dict len.
    let mut meta = Vec::new();
    VInt(num_paths as u64).serialize(&mut meta).unwrap();
    let mut prev_path: &[u8] = &[];
    for range in &block.path_ranges {
        let path = &block.path_bytes[range.clone()];
        let lcp_len = prev_path
            .iter()
            .zip(path.iter())
            .take_while(|(a, b)| a == b)
            .count();
        VInt(lcp_len as u64).serialize(&mut meta).unwrap();
        VInt((path.len() - lcp_len) as u64)
            .serialize(&mut meta)
            .unwrap();
        meta.extend_from_slice(&path[lcp_len..]);
        prev_path = path;
    }

    VInt(block.shapes.len() as u64)
        .serialize(&mut meta)
        .unwrap();
    for shape in &block.shapes {
        VInt(shape.len() as u64).serialize(&mut meta).unwrap();
        let mut prev_path_id = 0u32;
        for &path_id in shape {
            let encoded = zigzag_encode(path_id.wrapping_sub(prev_path_id) as i32);
            VInt(encoded as u64).serialize(&mut meta).unwrap();
            prev_path_id = path_id;
        }
    }

    VInt(block.doc_shape_ids.len() as u64)
        .serialize(&mut meta)
        .unwrap();
    for &shape_id in &block.doc_shape_ids {
        VInt(shape_id as u64).serialize(&mut meta).unwrap();
    }

    let mut total_values = 0usize;
    let mut total_mv = 0usize;
    for path_idx in 0..num_paths {
        let mv_len = block.col_multi_value_counts[path_idx].len();
        let has_mv = mv_len > 0;
        meta.push(has_mv as u8);
        let value_count = block.col_value_counts[path_idx];
        VInt(value_count as u64).serialize(&mut meta).unwrap();
        if has_mv {
            VInt(mv_len as u64).serialize(&mut meta).unwrap();
            total_mv += mv_len;
        }
        total_values += value_count as usize;
    }
    VInt(num_unique as u64).serialize(&mut meta).unwrap();

    // 2. Group dictionary values by first_path_id via counting sort.
    let mut dict_col_counts = vec![0u32; num_paths];
    for span in &block.dict_spans {
        dict_col_counts[span.first_path_id as usize] += 1;
    }
    let mut dict_col_offsets = Vec::with_capacity(num_paths);
    let mut run = 0u32;
    for &count in &dict_col_counts {
        dict_col_offsets.push(run);
        run += count;
    }

    let mut remap = vec![0u32; num_unique];
    let mut ordered_old_ids = vec![0u32; num_unique];
    for (old_id, span) in block.dict_spans.iter().enumerate() {
        let pos = &mut dict_col_offsets[span.first_path_id as usize];
        let new_id = *pos;
        *pos += 1;
        remap[old_id] = new_id;
        ordered_old_ids[new_id as usize] = old_id as u32;
    }

    let mut grouped_dict = Vec::with_capacity(block.dict_bytes.len());
    for &old_id in &ordered_old_ids {
        let span = block.dict_spans[old_id as usize];
        grouped_dict.extend_from_slice(&block.dict_bytes[span.start as usize..span.end as usize]);
    }

    // 3. Transpose value_pairs into column-major order while applying dictionary remap.
    let mut col_write_pos = Vec::with_capacity(num_paths);
    let mut value_offset = 0u32;
    for &count in &block.col_value_counts {
        col_write_pos.push(value_offset);
        value_offset += count;
    }
    let mut column_value_ids = vec![0u32; total_values];
    for &(path_id, old_value_id) in &block.value_pairs {
        let pos = &mut col_write_pos[path_id as usize];
        column_value_ids[*pos as usize] = remap[old_value_id as usize];
        *pos += 1;
    }

    // Continuous zigzag-delta across all column value IDs.
    let mut prev_id = 0u32;
    for id in &mut column_value_ids {
        let curr = *id;
        *id = zigzag_encode(curr.wrapping_sub(prev_id) as i32);
        prev_id = curr;
    }

    // 4. Concatenate multi-value counts for columns that contain multi-values.
    let mut all_multi_value_counts = Vec::with_capacity(total_mv);
    for counts in &block.col_multi_value_counts {
        if !counts.is_empty() {
            all_multi_value_counts.extend_from_slice(counts);
        }
    }

    // 5. Write compressed sections: meta, grouped dict, value_ids lanes, multi_value_counts lanes.
    let mut compressor = BlobCompressor::new(compression_level)?;
    let mut lane_buf = Vec::new();
    compressor.write_blob(&meta, out)?;
    compressor.write_blob(&grouped_dict, out)?;
    compressor.write_u32_lanes(&column_value_ids, &mut lane_buf, out)?;
    compressor.write_u32_lanes(&all_multi_value_counts, &mut lane_buf, out)?;

    Ok(())
}

#[inline]
fn write_v2_len_bytes(out: &mut Vec<u8>, code: u8, bytes: &[u8]) {
    out.push(code);
    if bytes.len() < 128 {
        out.push((bytes.len() as u8) | 0x80);
    } else {
        VInt(bytes.len() as u64).serialize(out).unwrap();
    }
    out.extend_from_slice(bytes);
}

#[inline]
fn write_v2_leaf(out: &mut Vec<u8>, leaf: ReferenceValueLeaf<'_>) {
    match leaf {
        ReferenceValueLeaf::Null => out.push(type_codes::NULL_CODE),
        ReferenceValueLeaf::Str(val) => {
            write_v2_len_bytes(out, type_codes::TEXT_CODE, val.as_bytes());
        }
        ReferenceValueLeaf::PreTokStr(pt) => {
            write_v2_len_bytes(out, type_codes::TEXT_CODE, pt.text.as_bytes());
        }
        ReferenceValueLeaf::U64(val) => {
            out.push(type_codes::U64_CODE);
            out.extend_from_slice(&val.to_le_bytes());
        }
        ReferenceValueLeaf::I64(val) => {
            out.push(type_codes::I64_CODE);
            out.extend_from_slice(&val.to_le_bytes());
        }
        ReferenceValueLeaf::F64(val) => {
            out.push(type_codes::F64_CODE);
            out.extend_from_slice(&f64_to_u64(val).to_le_bytes());
        }
        ReferenceValueLeaf::Date(val) => {
            out.push(type_codes::DATE_CODE);
            out.extend_from_slice(&val.into_timestamp_nanos().to_le_bytes());
        }
        ReferenceValueLeaf::Bool(val) => {
            out.push(type_codes::BOOL_CODE);
            out.push(u8::from(val));
        }
        ReferenceValueLeaf::Bytes(val) => {
            write_v2_len_bytes(out, type_codes::BYTES_CODE, val);
        }
        ReferenceValueLeaf::IpAddr(val) => {
            out.push(type_codes::IP_CODE);
            out.extend_from_slice(&val.to_u128().to_le_bytes());
        }
        other => {
            BinaryValueSerializer::new(out)
                .serialize_value(ReferenceValue::Leaf::<&OwnedValue>(other))
                .unwrap();
        }
    }
}

#[inline]
fn write_v2_value<'a, V: Value<'a>>(out: &mut Vec<u8>, value: ReferenceValue<'a, V>) {
    match value {
        ReferenceValue::Leaf(leaf) => write_v2_leaf(out, leaf),
        other => BinaryValueSerializer::new(out)
            .serialize_value(other)
            .unwrap(),
    }
}

#[inline]
fn write_v2_path_item(out: &mut Vec<u8>, item: PathItem<'_>) {
    match item {
        PathItem::Leaf(leaf) => write_v2_leaf(out, leaf),
        PathItem::EmptyObject => {
            out.push(type_codes::OBJECT_CODE);
            out.push(0x80);
        }
        PathItem::Array(0) => {
            out.push(type_codes::ARRAY_CODE);
            out.push(0x80);
        }
        PathItem::Array(_) => unreachable!("non-empty arrays store leaf items"),
    }
}
