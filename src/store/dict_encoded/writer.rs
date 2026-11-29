use std::hash::{Hash, Hasher};
use std::io;
use std::ops::Range;

use common::{BinarySerializable, VInt};
use rustc_hash::FxHasher;
use smallvec::SmallVec;

use super::{encode_path_segment, encode_u32_stream, write_bytes_with_len, write_compressed_blob};
use crate::schema::document::{
    type_codes, BinaryValueSerializer, Document, OwnedValue, PathItem, ReferenceValue,
    ReferenceValueLeaf, Value,
};
use crate::schema::{Field, Schema};

const EMPTY_SLOT: u32 = u32::MAX;
const HIGH_CARD_CHECK_THRESHOLD: usize = 64;

/// Compact open-addressed hash table storing `u32` IDs backed by an external slice arena.
#[derive(Default)]
struct SliceTable {
    slots: Vec<u32>,
    len: usize,
}

impl SliceTable {
    #[inline]
    fn clear(&mut self) {
        self.slots.fill(EMPTY_SLOT);
        self.len = 0;
    }

    #[inline]
    fn hash_bytes(bytes: &[u8]) -> u64 {
        let mut hasher = FxHasher::default();
        bytes.hash(&mut hasher);
        hasher.finish()
    }

    #[inline]
    fn hash_u32s(slice: &[u32]) -> u64 {
        let mut hasher = FxHasher::default();
        slice.hash(&mut hasher);
        hasher.finish()
    }

    #[inline]
    fn find<'a, K: PartialEq + ?Sized + 'a>(
        &self,
        hash: u64,
        key: &K,
        get: impl Fn(u32) -> &'a K,
    ) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let entry = self.slots[idx];
            if entry == EMPTY_SLOT {
                return None;
            }
            if get(entry) == key {
                return Some(entry);
            }
            idx = (idx + 1) & mask;
        }
    }

    fn insert(&mut self, hash: u64, id: u32, hash_of: impl Fn(u32) -> u64) {
        if (self.len + 1) * 4 >= self.slots.len() * 3 {
            let new_cap = (self.slots.len() * 2).max(16);
            self.rehash(new_cap, hash_of);
        }
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        while self.slots[idx] != EMPTY_SLOT {
            idx = (idx + 1) & mask;
        }
        self.slots[idx] = id;
        self.len += 1;
    }

    fn rehash(&mut self, new_cap: usize, hash_of: impl Fn(u32) -> u64) {
        let mut new_slots = vec![EMPTY_SLOT; new_cap];
        let mask = new_cap - 1;
        for &entry in &self.slots {
            if entry == EMPTY_SLOT {
                continue;
            }
            let mut idx = (hash_of(entry) as usize) & mask;
            while new_slots[idx] != EMPTY_SLOT {
                idx = (idx + 1) & mask;
            }
            new_slots[idx] = entry;
        }
        self.slots = new_slots;
    }
}

/// Per-column accumulator inside one shape.
#[derive(Default)]
struct ColumnBuffer {
    dict_bytes: Vec<u8>,
    /// Start offset of each unique entry in `dict_bytes`, plus a sentinel end offset at flush.
    dict_offsets: Vec<u32>,
    dict_lookup: SliceTable,
    dedup_enabled: bool,
    doc_vals: Vec<u32>,
    /// `0` == single value, `>= 1` == multi-value / JSON array element count.
    doc_multi_value_counts: Vec<u32>,
    has_multi_values: bool,
}

impl ColumnBuffer {
    fn new() -> Self {
        Self {
            dedup_enabled: true,
            ..Default::default()
        }
    }

    #[inline]
    fn get_dict_entry(&self, val_id: u32) -> &[u8] {
        let idx = val_id as usize;
        let start = self.dict_offsets[idx] as usize;
        let end = self
            .dict_offsets
            .get(idx + 1)
            .map(|&off| off as usize)
            .unwrap_or(self.dict_bytes.len());
        &self.dict_bytes[start..end]
    }

    #[inline]
    fn push_value(&mut self, value_bytes: &[u8]) {
        if self.dedup_enabled {
            let hash = SliceTable::hash_bytes(value_bytes);
            if let Some(existing_id) = self
                .dict_lookup
                .find(hash, value_bytes, |id| self.get_dict_entry(id))
            {
                self.doc_vals.push(existing_id);
                return;
            }
            let val_id = self.dict_offsets.len() as u32;
            self.dict_offsets.push(self.dict_bytes.len() as u32);
            self.dict_bytes.extend_from_slice(value_bytes);
            self.doc_vals.push(val_id);

            let num_unique = self.dict_offsets.len();
            let num_vals = self.doc_vals.len();
            if num_unique >= HIGH_CARD_CHECK_THRESHOLD && num_unique * 4 > num_vals * 3 {
                // High-cardinality column (e.g. Body, TraceId, SpanId): stop hashing.
                self.dedup_enabled = false;
                self.dict_lookup.slots = Vec::new();
                self.dict_lookup.len = 0;
            } else {
                let offsets = &self.dict_offsets;
                let bytes = &self.dict_bytes;
                self.dict_lookup.insert(hash, val_id, |id| {
                    let i = id as usize;
                    let start = offsets[i] as usize;
                    let end = offsets
                        .get(i + 1)
                        .map(|&off| off as usize)
                        .unwrap_or(bytes.len());
                    SliceTable::hash_bytes(&bytes[start..end])
                });
            }
        } else {
            let val_id = self.dict_offsets.len() as u32;
            self.dict_offsets.push(self.dict_bytes.len() as u32);
            self.dict_bytes.extend_from_slice(value_bytes);
            self.doc_vals.push(val_id);
        }
    }

    #[inline]
    fn push_count(&mut self, count_tag: u32) {
        if count_tag != 0 {
            self.has_multi_values = true;
        }
        self.doc_multi_value_counts.push(count_tag);
    }

    #[inline]
    fn rollback_direct_push(&mut self) {
        self.doc_vals.pop();
        self.doc_multi_value_counts.pop();
        if !self.dedup_enabled {
            if let Some(prev_off) = self.dict_offsets.pop() {
                self.dict_bytes.truncate(prev_off as usize);
            }
        }
    }

    fn into_raw(self) -> RawColumn {
        RawColumn {
            dict_bytes: self.dict_bytes,
            dict_offsets: self.dict_offsets,
            doc_vals: self.doc_vals,
            doc_multi_value_counts: if self.has_multi_values {
                Some(self.doc_multi_value_counts)
            } else {
                None
            },
        }
    }

    fn mem_usage(&self) -> usize {
        self.dict_bytes.capacity()
            + self.dict_offsets.capacity() * 4
            + self.dict_lookup.slots.capacity() * 4
            + self.doc_vals.capacity() * 4
            + self.doc_multi_value_counts.capacity() * 4
    }
}

struct ShapeBuffer {
    col_ids: Vec<u32>,
    columns: Vec<ColumnBuffer>,
}

impl ShapeBuffer {
    fn new(col_ids: Vec<u32>) -> Self {
        let columns = (0..col_ids.len()).map(|_| ColumnBuffer::new()).collect();
        Self { col_ids, columns }
    }

    fn mem_usage(&self) -> usize {
        self.col_ids.capacity() * 4
            + self
                .columns
                .iter()
                .map(ColumnBuffer::mem_usage)
                .sum::<usize>()
    }
}

struct PendingCol {
    col_id: u32,
    /// `0` == single value, `>= 1` == multi-value or JSON array count.
    count_tag: u32,
    val_indices: SmallVec<[u32; 1]>,
}

enum DirectResult {
    Committed,
    ShapeMismatch,
    FallbackGeneric,
}

/// Completed uncompressed block ready to be compressed (on the main or dedicated thread).
pub(crate) struct RawDictBlock {
    pub(crate) num_docs: u32,
    paths: Vec<Range<usize>>,
    path_bytes: Vec<u8>,
    shapes: Vec<RawShape>,
    doc_shape_ids: Vec<u32>,
}

struct RawShape {
    col_ids: Vec<u32>,
    columns: Vec<RawColumn>,
}

struct RawColumn {
    dict_bytes: Vec<u8>,
    dict_offsets: Vec<u32>,
    doc_vals: Vec<u32>,
    doc_multi_value_counts: Option<Vec<u32>>,
}

/// Accumulates documents into a `DocStoreVersion::DictEncoded` block.
pub(crate) struct DictEncodedBlockBuilder {
    paths: Vec<Range<usize>>,
    path_bytes: Vec<u8>,
    path_lookup: SliceTable,

    /// Maps document-local `path_id` -> `(block_gen, block_col_id)` for O(1) lookup.
    external_path_map: Vec<(u32, u32)>,
    block_gen: u32,

    shapes: Vec<ShapeBuffer>,
    shape_lookup: SliceTable,
    last_shape_id: Option<u32>,
    doc_shape_ids: Vec<u32>,

    /// Reusable per-doc staging buffers (zero steady-state allocations).
    pending_cols: Vec<PendingCol>,
    pending_col_ids: Vec<u32>,
    pending_val_bytes: Vec<u8>,
    pending_val_ranges: Vec<(u32, u32)>,
    val_scratch: Vec<u8>,
    path_scratch: Vec<u8>,
    field_counts_scratch: Vec<(Field, u32)>,

    approx_uncompressed_bytes: usize,
}

impl Default for DictEncodedBlockBuilder {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            path_bytes: Vec::new(),
            path_lookup: SliceTable::default(),
            external_path_map: Vec::new(),
            block_gen: 1,
            shapes: Vec::new(),
            shape_lookup: SliceTable::default(),
            last_shape_id: None,
            doc_shape_ids: Vec::new(),
            pending_cols: Vec::new(),
            pending_col_ids: Vec::new(),
            pending_val_bytes: Vec::new(),
            pending_val_ranges: Vec::new(),
            val_scratch: Vec::new(),
            path_scratch: Vec::new(),
            field_counts_scratch: Vec::new(),
            approx_uncompressed_bytes: 0,
        }
    }
}

impl DictEncodedBlockBuilder {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.doc_shape_ids.is_empty()
    }

    #[inline]
    pub(crate) fn approx_uncompressed_bytes(&self) -> usize {
        self.approx_uncompressed_bytes
    }

    pub(crate) fn mem_usage(&self) -> usize {
        self.path_bytes.capacity()
            + self.paths.capacity() * std::mem::size_of::<Range<usize>>()
            + self.path_lookup.slots.capacity() * 4
            + self.external_path_map.capacity() * 8
            + self.doc_shape_ids.capacity() * 4
            + self
                .shapes
                .iter()
                .map(ShapeBuffer::mem_usage)
                .sum::<usize>()
            + self.pending_val_bytes.capacity()
    }

    /// Adds a document to the current block.
    pub(crate) fn add_document<D: Document>(&mut self, doc: &D, schema: &Schema) -> io::Result<()> {
        if let Some(shape_id) = self.last_shape_id {
            match self.try_add_same_shape_direct(doc, schema, shape_id)? {
                DirectResult::Committed => return Ok(()),
                DirectResult::ShapeMismatch => {}
                DirectResult::FallbackGeneric => {
                    self.clear_pending();
                    self.collect_generic(doc, schema)?;
                    self.approx_uncompressed_bytes +=
                        self.pending_val_bytes.len() + self.pending_cols.len() * 8;
                    self.commit_pending();
                    return Ok(());
                }
            }
        }

        self.clear_pending();

        let used_fast_path = self.try_collect_fast_path(doc, schema)?;
        if !used_fast_path {
            self.clear_pending();
            self.collect_generic(doc, schema)?;
        }

        self.approx_uncompressed_bytes +=
            self.pending_val_bytes.len() + self.pending_cols.len() * 8;
        self.commit_pending();
        Ok(())
    }

    /// Finishes the current block and resets builder state for the next block.
    pub(crate) fn take_raw_block(&mut self) -> RawDictBlock {
        let num_docs = self.doc_shape_ids.len() as u32;
        let paths = std::mem::take(&mut self.paths);
        let path_bytes = std::mem::take(&mut self.path_bytes);
        let shapes = std::mem::take(&mut self.shapes)
            .into_iter()
            .map(|shape| RawShape {
                col_ids: shape.col_ids,
                columns: shape
                    .columns
                    .into_iter()
                    .map(ColumnBuffer::into_raw)
                    .collect(),
            })
            .collect();
        let doc_shape_ids = std::mem::take(&mut self.doc_shape_ids);

        self.path_lookup.clear();
        self.shape_lookup.clear();
        self.last_shape_id = None;
        self.approx_uncompressed_bytes = 0;
        self.block_gen = self.block_gen.wrapping_add(1);
        if self.block_gen == 0 {
            self.external_path_map.clear();
            self.block_gen = 1;
        }

        RawDictBlock {
            num_docs,
            paths,
            path_bytes,
            shapes,
            doc_shape_ids,
        }
    }

    #[inline]
    fn clear_pending(&mut self) {
        self.pending_cols.clear();
        self.pending_col_ids.clear();
        self.pending_val_bytes.clear();
        self.pending_val_ranges.clear();
    }

    #[inline]
    fn intern_path_bytes(&mut self, bytes: &[u8]) -> u32 {
        intern_path_bytes_into(
            bytes,
            &mut self.paths,
            &mut self.path_bytes,
            &mut self.path_lookup,
        )
    }

    #[inline]
    fn intern_path_scratch(&mut self) -> u32 {
        intern_path_bytes_into(
            &self.path_scratch,
            &mut self.paths,
            &mut self.path_bytes,
            &mut self.path_lookup,
        )
    }

    #[inline]
    fn resolve_external_path<D: Document>(&mut self, doc: &D, doc_path_id: u32) -> io::Result<u32> {
        let idx = doc_path_id as usize;
        if idx < self.external_path_map.len() {
            let (entry_gen, col_id) = self.external_path_map[idx];
            if entry_gen == self.block_gen {
                return Ok(col_id);
            }
        }
        let path_bytes = doc.resolve_stored_path(doc_path_id).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Document::resolve_stored_path returned None for path_id {doc_path_id}"),
            )
        })?;
        let col_id = self.intern_path_bytes(path_bytes);
        if idx >= self.external_path_map.len() {
            self.external_path_map.resize(idx + 1, (0, 0));
        }
        self.external_path_map[idx] = (self.block_gen, col_id);
        Ok(col_id)
    }

    fn try_add_same_shape_direct<D: Document>(
        &mut self,
        doc: &D,
        schema: &Schema,
        shape_id: u32,
    ) -> io::Result<DirectResult> {
        let expected_len = self.shapes[shape_id as usize].col_ids.len();
        let mut col_pos: usize = 0;
        let mut doc_bytes: usize = 0;
        let mut mismatched = false;
        let mut error: Option<io::Error> = None;

        let completed = doc.for_each_stored_path(schema, &mut |doc_path_id, item| {
            if mismatched || error.is_some() {
                return;
            }
            let col_id = match self.resolve_external_path(doc, doc_path_id) {
                Ok(id) => id,
                Err(err) => {
                    error = Some(err);
                    return;
                }
            };
            let shape = &mut self.shapes[shape_id as usize];
            if col_pos >= shape.col_ids.len() || shape.col_ids[col_pos] != col_id {
                mismatched = true;
                return;
            }
            let col_buf = &mut shape.columns[col_pos];
            let res = match item {
                PathItem::Leaf(leaf) => push_leaf_direct(col_buf, &mut self.val_scratch, leaf),
                PathItem::EmptyObject => push_empty_container_direct(
                    col_buf,
                    &mut self.val_scratch,
                    type_codes::OBJECT_CODE,
                ),
                PathItem::Array(0) => push_empty_container_direct(
                    col_buf,
                    &mut self.val_scratch,
                    type_codes::ARRAY_CODE,
                ),
                PathItem::Array(_) => {
                    mismatched = true;
                    return;
                }
            };
            match res {
                Ok(nbytes) => {
                    col_buf.push_count(0);
                    doc_bytes += nbytes;
                    col_pos += 1;
                }
                Err(err) => {
                    error = Some(err);
                }
            }
        });

        if let Some(err) = error {
            let shape = &mut self.shapes[shape_id as usize];
            for col in &mut shape.columns[..col_pos] {
                col.rollback_direct_push();
            }
            return Err(err);
        }
        if !completed {
            let shape = &mut self.shapes[shape_id as usize];
            for col in &mut shape.columns[..col_pos] {
                col.rollback_direct_push();
            }
            return Ok(DirectResult::FallbackGeneric);
        }
        if mismatched || col_pos != expected_len {
            let shape = &mut self.shapes[shape_id as usize];
            for col in &mut shape.columns[..col_pos] {
                col.rollback_direct_push();
            }
            return Ok(DirectResult::ShapeMismatch);
        }
        self.doc_shape_ids.push(shape_id);
        self.approx_uncompressed_bytes += doc_bytes + col_pos * 8;
        Ok(DirectResult::Committed)
    }

    fn try_collect_fast_path<D: Document>(&mut self, doc: &D, schema: &Schema) -> io::Result<bool> {
        let mut array_remaining: usize = 0;
        let mut array_col_idx: usize = 0;
        let mut error: Option<io::Error> = None;

        let completed = doc.for_each_stored_path(schema, &mut |doc_path_id, item| {
            if error.is_some() {
                return;
            }
            let col_id = match self.resolve_external_path(doc, doc_path_id) {
                Ok(id) => id,
                Err(err) => {
                    error = Some(err);
                    return;
                }
            };
            match item {
                PathItem::EmptyObject => {
                    let val_idx = match self.push_empty_object_bytes() {
                        Ok(idx) => idx,
                        Err(err) => {
                            error = Some(err);
                            return;
                        }
                    };
                    self.push_pending_scalar(col_id, val_idx, D::FIELDS_SORTED);
                }
                PathItem::Array(len) => {
                    if len == 0 {
                        // Empty JSON array `[]`: store as single ARRAY_CODE + VInt(0).
                        let val_idx = match self.push_empty_array_bytes() {
                            Ok(idx) => idx,
                            Err(err) => {
                                error = Some(err);
                                return;
                            }
                        };
                        self.push_pending_scalar(col_id, val_idx, D::FIELDS_SORTED);
                    } else {
                        let col_idx = self.pending_cols.len();
                        self.pending_cols.push(PendingCol {
                            col_id,
                            count_tag: len as u32,
                            val_indices: SmallVec::with_capacity(len),
                        });
                        self.pending_col_ids.push(col_id);
                        array_remaining = len;
                        array_col_idx = col_idx;
                    }
                }
                PathItem::Leaf(leaf) => {
                    let val_idx = match self.push_leaf_bytes(leaf, array_remaining == 0) {
                        Ok(idx) => idx,
                        Err(err) => {
                            error = Some(err);
                            return;
                        }
                    };
                    if array_remaining > 0 {
                        self.pending_cols[array_col_idx].val_indices.push(val_idx);
                        array_remaining -= 1;
                    } else {
                        self.push_pending_scalar(col_id, val_idx, D::FIELDS_SORTED);
                    }
                }
            }
        });

        if let Some(err) = error {
            return Err(err);
        }
        Ok(completed)
    }

    fn collect_generic<D: Document>(&mut self, doc: &D, schema: &Schema) -> io::Result<()> {
        // Count how many times each stored field appears so we only flatten top-level JSON
        // objects when that field appears once in the document.
        self.field_counts_scratch.clear();
        for (field, _) in doc.iter_fields_and_values() {
            if !schema.get_field_entry(field).is_stored() {
                continue;
            }
            if let Some((_, count)) = self
                .field_counts_scratch
                .iter_mut()
                .find(|(existing, _)| *existing == field)
            {
                *count += 1;
            } else {
                self.field_counts_scratch.push((field, 1));
            }
        }

        for (field, value) in doc.iter_fields_and_values() {
            let field_entry = schema.get_field_entry(field);
            if !field_entry.is_stored() {
                continue;
            }
            let field_count = self
                .field_counts_scratch
                .iter()
                .find(|(f, _)| *f == field)
                .map(|(_, c)| *c)
                .unwrap_or(1);

            self.path_scratch.clear();
            encode_path_segment(&mut self.path_scratch, field_entry.name());
            let ref_val = value.as_value();
            match ref_val {
                ReferenceValue::Object(obj) if field_count == 1 && obj.len() > 0 => {
                    self.collect_object::<D::Value<'_>>(obj, D::FIELDS_SORTED)?;
                }
                ReferenceValue::Leaf(leaf) => {
                    let col_id = self.intern_path_scratch();
                    let val_idx = self.push_leaf_bytes(leaf, true)?;
                    self.push_pending_scalar(col_id, val_idx, D::FIELDS_SORTED);
                }
                other => {
                    let col_id = self.intern_path_scratch();
                    let val_idx = self.push_ref_value_bytes(other)?;
                    self.push_pending_scalar(col_id, val_idx, D::FIELDS_SORTED);
                }
            }
        }
        Ok(())
    }

    fn collect_object<'a, V: Value<'a>>(
        &mut self,
        obj: V::ObjectIter,
        fields_sorted: bool,
    ) -> io::Result<()> {
        let base_len = self.path_scratch.len();
        for (key, value) in obj {
            self.path_scratch.truncate(base_len);
            encode_path_segment(&mut self.path_scratch, key);
            match value.as_value() {
                ReferenceValue::Object(child_obj) if child_obj.len() > 0 => {
                    self.collect_object::<V>(child_obj, fields_sorted)?;
                }
                ReferenceValue::Array(arr) => {
                    self.collect_nested_array::<V>(arr, fields_sorted)?;
                }
                ReferenceValue::Leaf(leaf) => {
                    let col_id = self.intern_path_scratch();
                    let val_idx = self.push_leaf_bytes(leaf, false)?;
                    self.push_pending_scalar(col_id, val_idx, fields_sorted);
                }
                empty_obj => {
                    let col_id = self.intern_path_scratch();
                    let val_idx = self.push_ref_value_bytes(empty_obj)?;
                    self.push_pending_scalar(col_id, val_idx, fields_sorted);
                }
            }
        }
        self.path_scratch.truncate(base_len);
        Ok(())
    }

    fn collect_nested_array<'a, V: Value<'a>>(
        &mut self,
        arr: V::ArrayIter,
        fields_sorted: bool,
    ) -> io::Result<()> {
        let col_id = self.intern_path_scratch();
        let len = arr.len();
        if len == 0 {
            let val_idx = self.push_empty_array_bytes()?;
            self.push_pending_scalar(col_id, val_idx, fields_sorted);
            return Ok(());
        }

        // Check if every element is a leaf; if any element is a nested Object/Array,
        // serialize the whole array as one Tantivy ARRAY_CODE value.
        let val_bytes_mark = self.pending_val_bytes.len();
        let val_ranges_mark = self.pending_val_ranges.len();
        let mut elem_indices: SmallVec<[u32; 4]> = SmallVec::with_capacity(len);
        let mut all_leaves = true;
        let mut buffered_values: Vec<V> = Vec::new();

        for elem in arr {
            if all_leaves {
                match elem.as_value() {
                    ReferenceValue::Leaf(leaf) => {
                        let idx = self.push_leaf_bytes(leaf, false)?;
                        elem_indices.push(idx);
                    }
                    _ => {
                        all_leaves = false;
                        self.pending_val_bytes.truncate(val_bytes_mark);
                        self.pending_val_ranges.truncate(val_ranges_mark);
                    }
                }
            }
            buffered_values.push(elem);
        }

        if all_leaves {
            self.pending_cols.push(PendingCol {
                col_id,
                count_tag: len as u32,
                val_indices: elem_indices.into_iter().collect(),
            });
            self.pending_col_ids.push(col_id);
        } else {
            let start = self.pending_val_bytes.len() as u32;
            self.pending_val_bytes.push(type_codes::ARRAY_CODE);
            VInt(buffered_values.len() as u64).serialize(&mut self.pending_val_bytes)?;
            for elem in buffered_values {
                let mut ser = BinaryValueSerializer::new(&mut self.pending_val_bytes);
                ser.serialize_value(elem.as_value())?;
            }
            let end = self.pending_val_bytes.len() as u32;
            let val_idx = self.pending_val_ranges.len() as u32;
            self.pending_val_ranges.push((start, end));
            self.push_pending_scalar(col_id, val_idx, fields_sorted);
        }
        Ok(())
    }

    #[inline]
    fn push_empty_array_bytes(&mut self) -> io::Result<u32> {
        let start = self.pending_val_bytes.len() as u32;
        self.pending_val_bytes.push(type_codes::ARRAY_CODE);
        VInt(0).serialize(&mut self.pending_val_bytes)?;
        let end = self.pending_val_bytes.len() as u32;
        let val_idx = self.pending_val_ranges.len() as u32;
        self.pending_val_ranges.push((start, end));
        Ok(val_idx)
    }

    #[inline]
    fn push_empty_object_bytes(&mut self) -> io::Result<u32> {
        let start = self.pending_val_bytes.len() as u32;
        self.pending_val_bytes.push(type_codes::OBJECT_CODE);
        VInt(0).serialize(&mut self.pending_val_bytes)?;
        let end = self.pending_val_bytes.len() as u32;
        let val_idx = self.pending_val_ranges.len() as u32;
        self.pending_val_ranges.push((start, end));
        Ok(val_idx)
    }

    #[inline]
    fn push_leaf_bytes(
        &mut self,
        leaf: ReferenceValueLeaf<'_>,
        normalize_pretok_to_str: bool,
    ) -> io::Result<u32> {
        let start = self.pending_val_bytes.len() as u32;
        serialize_leaf(&mut self.pending_val_bytes, leaf, normalize_pretok_to_str)?;
        let end = self.pending_val_bytes.len() as u32;
        let val_idx = self.pending_val_ranges.len() as u32;
        self.pending_val_ranges.push((start, end));
        Ok(val_idx)
    }

    #[inline]
    fn push_ref_value_bytes<'a, V: Value<'a>>(
        &mut self,
        value: ReferenceValue<'a, V>,
    ) -> io::Result<u32> {
        let start = self.pending_val_bytes.len() as u32;
        let mut ser = BinaryValueSerializer::new(&mut self.pending_val_bytes);
        ser.serialize_value(value)?;
        let end = self.pending_val_bytes.len() as u32;
        let val_idx = self.pending_val_ranges.len() as u32;
        self.pending_val_ranges.push((start, end));
        Ok(val_idx)
    }

    #[inline]
    fn push_pending_scalar(&mut self, col_id: u32, val_idx: u32, fields_sorted: bool) {
        // Fast check for consecutive multi-value field (always true when fields are sorted).
        if let Some(last) = self.pending_cols.last_mut() {
            if last.col_id == col_id {
                last.val_indices.push(val_idx);
                last.count_tag = last.val_indices.len() as u32;
                return;
            }
        }
        // Check non-consecutive duplicate col_id only when fields are not guaranteed sorted.
        if !fields_sorted {
            if let Some(existing) = self
                .pending_cols
                .iter_mut()
                .find(|col| col.col_id == col_id)
            {
                existing.val_indices.push(val_idx);
                existing.count_tag = existing.val_indices.len() as u32;
                return;
            }
        }
        let mut val_indices = SmallVec::new();
        val_indices.push(val_idx);
        self.pending_cols.push(PendingCol {
            col_id,
            count_tag: 0,
            val_indices,
        });
        self.pending_col_ids.push(col_id);
    }

    fn commit_pending(&mut self) {
        let shape_id = self.get_or_create_shape();
        self.last_shape_id = Some(shape_id);
        self.doc_shape_ids.push(shape_id);

        let shape = &mut self.shapes[shape_id as usize];
        for (col_buf, pending) in shape.columns.iter_mut().zip(self.pending_cols.iter()) {
            col_buf.push_count(pending.count_tag);
            for &val_idx in &pending.val_indices {
                let (start, end) = self.pending_val_ranges[val_idx as usize];
                col_buf.push_value(&self.pending_val_bytes[start as usize..end as usize]);
            }
        }
    }

    #[inline]
    fn get_or_create_shape(&mut self) -> u32 {
        if let Some(last_id) = self.last_shape_id {
            if self.shapes[last_id as usize].col_ids == self.pending_col_ids {
                return last_id;
            }
        }
        let hash = SliceTable::hash_u32s(&self.pending_col_ids);
        if let Some(id) = self
            .shape_lookup
            .find(hash, self.pending_col_ids.as_slice(), |id| {
                self.shapes[id as usize].col_ids.as_slice()
            })
        {
            return id;
        }
        let id = self.shapes.len() as u32;
        self.shapes
            .push(ShapeBuffer::new(self.pending_col_ids.clone()));
        let shapes = &self.shapes;
        self.shape_lookup.insert(hash, id, |entry_id| {
            SliceTable::hash_u32s(&shapes[entry_id as usize].col_ids)
        });
        id
    }
}

/// Serializes and compresses a [`RawDictBlock`] into `out`.
pub(crate) fn compress_dict_block(
    block: &RawDictBlock,
    compression_level: Option<i32>,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    out.clear();

    // 1. Header: num_docs, paths, shapes.
    VInt(block.num_docs as u64).serialize(out)?;

    VInt(block.paths.len() as u64).serialize(out)?;
    for range in &block.paths {
        write_bytes_with_len(&block.path_bytes[range.clone()], out)?;
    }

    VInt(block.shapes.len() as u64).serialize(out)?;
    for shape in &block.shapes {
        VInt(shape.col_ids.len() as u64).serialize(out)?;
        for &col_id in &shape.col_ids {
            VInt(col_id as u64).serialize(out)?;
        }
    }

    let mut lane_buf = Vec::new();
    let mut zstd_buf = Vec::new();

    // 2. doc_shape_ids (4-lane split + ZSTD).
    encode_u32_stream(
        &block.doc_shape_ids,
        compression_level,
        &mut lane_buf,
        &mut zstd_buf,
        out,
    )?;

    // 3. dict: concatenate all column value dictionaries into one ZSTD-compressed blob.
    let mut dict_uncompressed = Vec::new();
    for shape in &block.shapes {
        for col in &shape.columns {
            let num_unique = col.dict_offsets.len();
            VInt(num_unique as u64).serialize(&mut dict_uncompressed)?;
            for i in 0..num_unique {
                let start = col.dict_offsets[i] as usize;
                let end = col
                    .dict_offsets
                    .get(i + 1)
                    .map(|&off| off as usize)
                    .unwrap_or(col.dict_bytes.len());
                write_bytes_with_len(&col.dict_bytes[start..end], &mut dict_uncompressed)?;
            }
        }
    }
    write_compressed_blob(&dict_uncompressed, compression_level, &mut zstd_buf, out)?;

    // 4. doc_vals (+ optional doc_multi_value_counts) per shape & column.
    for shape in &block.shapes {
        for col in &shape.columns {
            match &col.doc_multi_value_counts {
                Some(counts) => {
                    out.push(1);
                    encode_u32_stream(
                        counts,
                        compression_level,
                        &mut lane_buf,
                        &mut zstd_buf,
                        out,
                    )?;
                }
                None => {
                    out.push(0);
                }
            }
            encode_u32_stream(
                &col.doc_vals,
                compression_level,
                &mut lane_buf,
                &mut zstd_buf,
                out,
            )?;
        }
    }

    Ok(())
}

#[inline]
fn serialize_leaf(
    out: &mut Vec<u8>,
    leaf: ReferenceValueLeaf<'_>,
    normalize_pretok_to_str: bool,
) -> io::Result<()> {
    let mut ser = BinaryValueSerializer::new(out);
    match leaf {
        ReferenceValueLeaf::PreTokStr(pt) if normalize_pretok_to_str => ser.serialize_value(
            ReferenceValue::Leaf::<&OwnedValue>(ReferenceValueLeaf::Str(&pt.text)),
        ),
        other => ser.serialize_value(ReferenceValue::Leaf::<&OwnedValue>(other)),
    }
}

#[inline]
fn push_leaf_direct(
    col_buf: &mut ColumnBuffer,
    val_scratch: &mut Vec<u8>,
    leaf: ReferenceValueLeaf<'_>,
) -> io::Result<usize> {
    if !col_buf.dedup_enabled {
        let start = col_buf.dict_bytes.len();
        let val_id = col_buf.dict_offsets.len() as u32;
        col_buf.dict_offsets.push(start as u32);
        if let Err(err) = serialize_leaf(&mut col_buf.dict_bytes, leaf, true) {
            col_buf.dict_bytes.truncate(start);
            col_buf.dict_offsets.pop();
            return Err(err);
        }
        col_buf.doc_vals.push(val_id);
        return Ok(col_buf.dict_bytes.len() - start);
    }
    val_scratch.clear();
    serialize_leaf(val_scratch, leaf, true)?;
    col_buf.push_value(val_scratch);
    Ok(val_scratch.len())
}

#[inline]
fn push_empty_container_direct(
    col_buf: &mut ColumnBuffer,
    val_scratch: &mut Vec<u8>,
    type_code: u8,
) -> io::Result<usize> {
    val_scratch.clear();
    val_scratch.push(type_code);
    VInt(0).serialize(val_scratch)?;
    col_buf.push_value(val_scratch);
    Ok(val_scratch.len())
}

#[inline]
fn intern_path_bytes_into(
    bytes: &[u8],
    paths: &mut Vec<Range<usize>>,
    path_bytes: &mut Vec<u8>,
    path_lookup: &mut SliceTable,
) -> u32 {
    let hash = SliceTable::hash_bytes(bytes);
    if let Some(id) = path_lookup.find(hash, bytes, |id| &path_bytes[paths[id as usize].clone()]) {
        return id;
    }
    let id = paths.len() as u32;
    let start = path_bytes.len();
    path_bytes.extend_from_slice(bytes);
    let end = path_bytes.len();
    paths.push(start..end);
    path_lookup.insert(hash, id, |entry_id| {
        SliceTable::hash_bytes(&path_bytes[paths[entry_id as usize].clone()])
    });
    id
}
