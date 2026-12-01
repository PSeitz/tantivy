use std::hash::{Hash, Hasher};
use std::io;
use std::ops::Range;

use common::{BinarySerializable, VInt};
use rustc_hash::FxHasher;
use smallvec::SmallVec;

use super::{encode_path_segment, encode_u32_lanes, write_bytes_with_len, write_compressed_blob};
use crate::schema::document::{
    type_codes, BinaryValueSerializer, Document, OwnedValue, PathItem, ReferenceValue,
    ReferenceValueLeaf, Value,
};
use crate::schema::Schema;

const EMPTY_BUCKET: u32 = u32::MAX;
const UNMAPPED_PATH: u32 = u32::MAX;
/// Minimum unique values in a column before checking whether uniqueness exceeds 3/4 and disabling
/// dictionary deduplication.
const DEDUP_CHECK_MIN_UNIQUE: usize = 64;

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

/// Accumulates dictionary values, value IDs, and multi-value counts for one column of a shape.
#[derive(Default)]
struct ColumnBuilder {
    dict_bytes: Vec<u8>,
    dict_offsets: Vec<u32>,
    dict_lookup: IdHashTable,
    dedup_enabled: bool,
    value_ids: Vec<u32>,
    /// Encoded count per row: `0` for a scalar value, `>= 1` for a multi-value field or JSON
    /// array.
    multi_value_counts: Vec<u32>,
    has_multi_values: bool,
}

impl ColumnBuilder {
    fn new() -> Self {
        Self {
            dedup_enabled: true,
            ..Default::default()
        }
    }

    #[inline]
    fn push_value(&mut self, value_bytes: &[u8]) {
        let hash = if self.dedup_enabled {
            let hash = IdHashTable::hash(value_bytes);
            if let Some(existing_id) = self.dict_lookup.find(hash, value_bytes, |id| {
                dict_value_bytes(&self.dict_bytes, &self.dict_offsets, id)
            }) {
                self.value_ids.push(existing_id);
                return;
            }
            hash
        } else {
            0
        };

        let value_id = self.dict_offsets.len() as u32;
        self.dict_offsets.push(self.dict_bytes.len() as u32);
        self.dict_bytes.extend_from_slice(value_bytes);
        self.value_ids.push(value_id);

        if self.dedup_enabled {
            let num_unique = self.dict_offsets.len();
            let num_values = self.value_ids.len();
            if num_unique >= DEDUP_CHECK_MIN_UNIQUE && num_unique * 4 > num_values * 3 {
                // High-cardinality column (e.g. Body, TraceId, SpanId): stop hashing.
                self.dedup_enabled = false;
                self.dict_lookup = IdHashTable::default();
            } else {
                let offsets = &self.dict_offsets;
                let bytes = &self.dict_bytes;
                self.dict_lookup.insert(hash, value_id, |id| {
                    IdHashTable::hash(dict_value_bytes(bytes, offsets, id))
                });
            }
        }
    }

    /// Serializes one value into `dict_bytes` when deduplication is disabled, or into `value_buf`
    /// for lookup otherwise. Returns the serialized byte length.
    #[inline]
    fn push_serialized_value(
        &mut self,
        value_buf: &mut Vec<u8>,
        write_value: impl FnOnce(&mut Vec<u8>),
    ) -> usize {
        if !self.dedup_enabled {
            let start = self.dict_bytes.len();
            write_value(&mut self.dict_bytes);
            let value_id = self.dict_offsets.len() as u32;
            self.dict_offsets.push(start as u32);
            self.value_ids.push(value_id);
            return self.dict_bytes.len() - start;
        }
        value_buf.clear();
        write_value(value_buf);
        self.push_value(value_buf);
        value_buf.len()
    }

    #[inline]
    fn push_multi_value_count(&mut self, multi_value_count: u32) {
        if multi_value_count != 0 {
            self.has_multi_values = true;
        }
        self.multi_value_counts.push(multi_value_count);
    }

    fn allocated_bytes(&self) -> usize {
        self.dict_bytes.capacity()
            + self.dict_offsets.capacity() * 4
            + self.dict_lookup.buckets.capacity() * 4
            + self.value_ids.capacity() * 4
            + self.multi_value_counts.capacity() * 4
    }
}

struct ShapeColumns {
    path_ids: Vec<u32>,
    columns: Vec<ColumnBuilder>,
}

impl ShapeColumns {
    fn new(path_ids: Vec<u32>) -> Self {
        let columns = (0..path_ids.len()).map(|_| ColumnBuilder::new()).collect();
        Self { path_ids, columns }
    }

    fn allocated_bytes(&self) -> usize {
        self.path_ids.capacity() * 4
            + self
                .columns
                .iter()
                .map(ColumnBuilder::allocated_bytes)
                .sum::<usize>()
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
    shapes: Vec<ShapeColumns>,
    doc_shape_ids: Vec<u32>,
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

    shapes: Vec<ShapeColumns>,
    shape_lookup: IdHashTable,
    last_shape_id: Option<u32>,
    doc_shape_ids: Vec<u32>,

    /// Reused per-document staging buffers.
    staged_columns: Vec<StagedColumn>,
    staged_path_ids: Vec<u32>,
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
        self.path_bytes.capacity()
            + self.path_ranges.capacity() * std::mem::size_of::<Range<usize>>()
            + self.path_lookup.buckets.capacity() * 4
            + self.doc_path_to_block_path.capacity() * 4
            + self.doc_shape_ids.capacity() * 4
            + self
                .shapes
                .iter()
                .map(ShapeColumns::allocated_bytes)
                .sum::<usize>()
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
        let block = UncompressedDictBlock {
            path_ranges: std::mem::take(&mut self.path_ranges),
            path_bytes: std::mem::take(&mut self.path_bytes),
            shapes: std::mem::take(&mut self.shapes),
            doc_shape_ids: std::mem::take(&mut self.doc_shape_ids),
        };
        self.path_lookup.clear();
        self.doc_path_to_block_path.clear();
        self.shape_lookup.clear();
        self.last_shape_id = None;
        self.estimated_uncompressed_bytes = 0;
        block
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
        let path_id = intern_path(
            path_bytes,
            &mut self.path_ranges,
            &mut self.path_bytes,
            &mut self.path_lookup,
        );
        if idx >= self.doc_path_to_block_path.len() {
            self.doc_path_to_block_path.resize(idx + 1, UNMAPPED_PATH);
        }
        self.doc_path_to_block_path[idx] = path_id;
        path_id
    }

    /// Adds a document via `for_each_stored_path` by collecting `(path_id, PathItem)` references,
    /// resolving the shape once, and serializing each item into the shape's columns.
    /// Returns `false` when the document requests falling back to `iter_fields_and_values`.
    fn add_from_stored_paths<D: Document>(&mut self, doc: &D, schema: &Schema) -> bool {
        self.staged_columns.clear();
        self.staged_path_ids.clear();

        let mut items: SmallVec<[PathItem<'_>; 32]> = SmallVec::new();
        let mut array_remaining: usize = 0;
        let mut array_col_idx: usize = 0;

        let completed = doc.for_each_stored_path(schema, &mut |doc_path_id, item| {
            let path_id = self.map_doc_path_id(doc, doc_path_id);
            if array_remaining > 0 {
                debug_assert!(matches!(item, PathItem::Leaf(_)));
                let value_idx = items.len() as u32;
                items.push(item);
                self.staged_columns[array_col_idx]
                    .value_indices
                    .push(value_idx);
                array_remaining -= 1;
                return;
            }
            match item {
                PathItem::Array(len) if len > 0 => {
                    array_col_idx = self.staged_columns.len();
                    self.staged_columns.push(StagedColumn {
                        path_id,
                        multi_value_count: len as u32,
                        value_indices: SmallVec::with_capacity(len),
                    });
                    self.staged_path_ids.push(path_id);
                    array_remaining = len;
                }
                other => {
                    let value_idx = items.len() as u32;
                    items.push(other);
                    self.stage_scalar_value(path_id, value_idx, D::FIELDS_SORTED);
                }
            }
        });

        if !completed {
            return false;
        }
        debug_assert_eq!(array_remaining, 0);

        let shape_id = self.push_doc_shape();
        let shape = &mut self.shapes[shape_id as usize];
        let mut doc_bytes = 0;
        for (col_builder, staged) in shape.columns.iter_mut().zip(self.staged_columns.iter()) {
            col_builder.push_multi_value_count(staged.multi_value_count);
            for &value_idx in &staged.value_indices {
                let item = std::mem::replace(&mut items[value_idx as usize], PathItem::EmptyObject);
                doc_bytes += col_builder.push_serialized_value(&mut self.value_buf, |buf| {
                    write_v2_path_item(buf, item);
                });
            }
        }
        self.estimated_uncompressed_bytes += doc_bytes + self.staged_columns.len() * 8;
        true
    }

    fn stage_from_fields<D: Document>(&mut self, doc: &D, schema: &Schema) {
        self.staged_columns.clear();
        self.staged_path_ids.clear();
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
                    self.stage_object::<D::Value<'_>>(obj, D::FIELDS_SORTED);
                }
                other => {
                    let path_id = intern_path(
                        &self.path_buf,
                        &mut self.path_ranges,
                        &mut self.path_bytes,
                        &mut self.path_lookup,
                    );
                    let value_idx = self.stage_value_bytes(|buf| write_v2_value(buf, other));
                    self.stage_scalar_value(path_id, value_idx, D::FIELDS_SORTED);
                }
            }
        }
    }

    fn stage_object<'a, V: Value<'a>>(&mut self, obj: V::ObjectIter, fields_sorted: bool) {
        let base_len = self.path_buf.len();
        for (key, value) in obj {
            self.path_buf.truncate(base_len);
            encode_path_segment(&mut self.path_buf, key);
            match value.as_value() {
                ReferenceValue::Object(child_obj) if child_obj.len() > 0 => {
                    self.stage_object::<V>(child_obj, fields_sorted);
                }
                ReferenceValue::Array(arr) => {
                    self.stage_nested_array::<V>(arr, fields_sorted);
                }
                other => {
                    let path_id = intern_path(
                        &self.path_buf,
                        &mut self.path_ranges,
                        &mut self.path_bytes,
                        &mut self.path_lookup,
                    );
                    let value_idx = self.stage_value_bytes(|buf| {
                        BinaryValueSerializer::new(buf)
                            .serialize_value(other)
                            .unwrap();
                    });
                    self.stage_scalar_value(path_id, value_idx, fields_sorted);
                }
            }
        }
        self.path_buf.truncate(base_len);
    }

    fn stage_nested_array<'a, V: Value<'a>>(&mut self, arr: V::ArrayIter, fields_sorted: bool) {
        let path_id = intern_path(
            &self.path_buf,
            &mut self.path_ranges,
            &mut self.path_bytes,
            &mut self.path_lookup,
        );
        let len = arr.len();
        if len == 0 {
            let value_idx = self.stage_value_bytes(|buf| {
                buf.push(type_codes::ARRAY_CODE);
                VInt(0).serialize(buf).unwrap();
            });
            self.stage_scalar_value(path_id, value_idx, fields_sorted);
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
            self.stage_scalar_value(path_id, value_idx, fields_sorted);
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
    fn stage_scalar_value(&mut self, path_id: u32, value_idx: u32, fields_sorted: bool) {
        // Merge consecutive values for the same multi-value field.
        if let Some(last) = self.staged_columns.last_mut() {
            if last.path_id == path_id {
                last.value_indices.push(value_idx);
                last.multi_value_count = last.value_indices.len() as u32;
                return;
            }
        }
        // When fields may be unsorted, scan earlier staged columns for a matching path_id.
        if !fields_sorted {
            if let Some(existing) = self
                .staged_columns
                .iter_mut()
                .find(|col| col.path_id == path_id)
            {
                existing.value_indices.push(value_idx);
                existing.multi_value_count = existing.value_indices.len() as u32;
                return;
            }
        }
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
        let shape_id = self.push_doc_shape();
        self.estimated_uncompressed_bytes +=
            self.staged_value_bytes.len() + self.staged_columns.len() * 8;

        let shape = &mut self.shapes[shape_id as usize];
        for (col_builder, staged) in shape.columns.iter_mut().zip(self.staged_columns.iter()) {
            col_builder.push_multi_value_count(staged.multi_value_count);
            for &value_idx in &staged.value_indices {
                let (start, end) = self.staged_value_ranges[value_idx as usize];
                col_builder.push_value(&self.staged_value_bytes[start as usize..end as usize]);
            }
        }
    }

    #[inline]
    fn push_doc_shape(&mut self) -> u32 {
        let shape_id = match self.last_shape_id {
            Some(last_id) if self.shapes[last_id as usize].path_ids == self.staged_path_ids => {
                last_id
            }
            _ => {
                let hash = IdHashTable::hash(self.staged_path_ids.as_slice());
                if let Some(id) =
                    self.shape_lookup
                        .find(hash, self.staged_path_ids.as_slice(), |id| {
                            self.shapes[id as usize].path_ids.as_slice()
                        })
                {
                    id
                } else {
                    let id = self.shapes.len() as u32;
                    self.shapes
                        .push(ShapeColumns::new(self.staged_path_ids.clone()));
                    let shapes = &self.shapes;
                    self.shape_lookup.insert(hash, id, |shape_id| {
                        IdHashTable::hash(shapes[shape_id as usize].path_ids.as_slice())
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

    // 1. Header: num_docs, paths, shapes.
    VInt(block.num_docs() as u64).serialize(out).unwrap();

    VInt(block.path_ranges.len() as u64).serialize(out).unwrap();
    for range in &block.path_ranges {
        write_bytes_with_len(&block.path_bytes[range.clone()], out);
    }

    VInt(block.shapes.len() as u64).serialize(out).unwrap();
    for shape in &block.shapes {
        VInt(shape.path_ids.len() as u64).serialize(out).unwrap();
        for &path_id in &shape.path_ids {
            VInt(path_id as u64).serialize(out).unwrap();
        }
    }

    let mut lane_buf = Vec::new();
    let mut compressed_buf = Vec::new();

    // 2. doc_shape_ids (4 byte lanes + ZSTD).
    encode_u32_lanes(
        &block.doc_shape_ids,
        compression_level,
        &mut lane_buf,
        &mut compressed_buf,
        out,
    )?;

    // 3. dict: concatenate all column value dictionaries into one ZSTD-compressed blob.
    let mut dict_blob = Vec::new();
    for shape in &block.shapes {
        for col in &shape.columns {
            let num_unique = col.dict_offsets.len();
            VInt(num_unique as u64).serialize(&mut dict_blob).unwrap();
            for i in 0..num_unique {
                let value_bytes = dict_value_bytes(&col.dict_bytes, &col.dict_offsets, i as u32);
                write_bytes_with_len(value_bytes, &mut dict_blob);
            }
        }
    }
    write_compressed_blob(&dict_blob, compression_level, &mut compressed_buf, out)?;

    // 4. value_ids (+ optional multi_value_counts) per shape and column.
    for shape in &block.shapes {
        for col in &shape.columns {
            if col.has_multi_values {
                out.push(1);
                encode_u32_lanes(
                    &col.multi_value_counts,
                    compression_level,
                    &mut lane_buf,
                    &mut compressed_buf,
                    out,
                )?;
            } else {
                out.push(0);
            }
            encode_u32_lanes(
                &col.value_ids,
                compression_level,
                &mut lane_buf,
                &mut compressed_buf,
                out,
            )?;
        }
    }

    Ok(())
}

#[inline]
fn dict_value_bytes<'a>(dict_bytes: &'a [u8], dict_offsets: &[u32], value_id: u32) -> &'a [u8] {
    let idx = value_id as usize;
    let start = dict_offsets[idx] as usize;
    let end = dict_offsets
        .get(idx + 1)
        .map(|&off| off as usize)
        .unwrap_or(dict_bytes.len());
    &dict_bytes[start..end]
}

#[inline]
fn write_v2_value<'a, V: Value<'a>>(out: &mut Vec<u8>, value: ReferenceValue<'a, V>) {
    let mut ser = BinaryValueSerializer::new(out);
    match value {
        ReferenceValue::Leaf(ReferenceValueLeaf::PreTokStr(pt)) => ser
            .serialize_value(ReferenceValue::Leaf::<&OwnedValue>(
                ReferenceValueLeaf::Str(&pt.text),
            ))
            .unwrap(),
        other => ser.serialize_value(other).unwrap(),
    }
}

#[inline]
fn write_v2_path_item(out: &mut Vec<u8>, item: PathItem<'_>) {
    match item {
        PathItem::Leaf(leaf) => write_v2_value(out, ReferenceValue::Leaf::<&OwnedValue>(leaf)),
        PathItem::EmptyObject => {
            out.push(type_codes::OBJECT_CODE);
            VInt(0).serialize(out).unwrap();
        }
        PathItem::Array(0) => {
            out.push(type_codes::ARRAY_CODE);
            VInt(0).serialize(out).unwrap();
        }
        PathItem::Array(_) => unreachable!("non-empty arrays store leaf items"),
    }
}

#[inline]
fn intern_path(
    bytes: &[u8],
    path_ranges: &mut Vec<Range<usize>>,
    path_bytes: &mut Vec<u8>,
    path_lookup: &mut IdHashTable,
) -> u32 {
    let hash = IdHashTable::hash(bytes);
    if let Some(id) = path_lookup.find(hash, bytes, |id| {
        &path_bytes[path_ranges[id as usize].clone()]
    }) {
        return id;
    }
    let id = path_ranges.len() as u32;
    let start = path_bytes.len();
    path_bytes.extend_from_slice(bytes);
    let end = path_bytes.len();
    path_ranges.push(start..end);
    path_lookup.insert(hash, id, |path_id| {
        IdHashTable::hash(&path_bytes[path_ranges[path_id as usize].clone()])
    });
    id
}
