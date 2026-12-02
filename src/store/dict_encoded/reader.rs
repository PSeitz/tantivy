use std::borrow::Cow;
use std::io;

use common::{BinarySerializable, VInt};

use super::{decode_path_segments, zigzag_decode, BlobDecompressor};
use crate::schema::document::type_codes;
use crate::schema::{Field, Schema};

/// Decoded in-memory representation of a `DocStoreVersion::DictEncoded` block.
///
/// Value IDs and multi-value counts are transposed to document-major order on decode so
/// [`write_v2_doc`](Self::write_v2_doc) reads each document from one contiguous slice.
pub(crate) struct DecodedDictBlock {
    path_segments: Vec<Vec<String>>,
    path_has_multi_values: Vec<bool>,
    shapes: Vec<Vec<u32>>,
    doc_shape_ids: Vec<u32>,
    dict_bytes: Vec<u8>,
    /// Start byte offset in `dict_bytes` for each unique value, plus a sentinel end offset.
    dict_offsets: Vec<u32>,
    doc_value_ids: Vec<u32>,
    doc_value_starts: Vec<u32>,
    doc_multi_value_counts: Vec<u32>,
    doc_multi_value_starts: Vec<u32>,
}

impl DecodedDictBlock {
    #[inline]
    fn dict_value_bytes(&self, value_id: u32) -> &[u8] {
        let idx = value_id as usize;
        let start = self.dict_offsets[idx] as usize;
        let end = self.dict_offsets[idx + 1] as usize;
        &self.dict_bytes[start..end]
    }
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

#[inline]
fn advance_bytes(input: &mut &[u8], len: usize) -> io::Result<()> {
    if input.len() < len {
        return Err(invalid_data("truncated V2 value in DictEncoded dictionary"));
    }
    *input = &input[len..];
    Ok(())
}

/// Advances `input` past one self-delimiting Tantivy V2 binary value.
fn skip_v2_value(input: &mut &[u8]) -> io::Result<()> {
    let code = u8::deserialize(input)?;
    match code {
        type_codes::NULL_CODE => Ok(()),
        type_codes::BOOL_CODE => advance_bytes(input, 1),
        type_codes::U64_CODE
        | type_codes::I64_CODE
        | type_codes::F64_CODE
        | type_codes::DATE_CODE => advance_bytes(input, 8),
        type_codes::IP_CODE => advance_bytes(input, 16),
        type_codes::TEXT_CODE | type_codes::BYTES_CODE | type_codes::HIERARCHICAL_FACET_CODE => {
            let len = VInt::deserialize(input)?.0 as usize;
            advance_bytes(input, len)
        }
        type_codes::ARRAY_CODE | type_codes::OBJECT_CODE => {
            let count = VInt::deserialize(input)?.0 as usize;
            for _ in 0..count {
                skip_v2_value(input)?;
            }
            Ok(())
        }
        type_codes::EXT_CODE => {
            let ext = u8::deserialize(input)?;
            if ext != type_codes::TOK_STR_EXT_CODE {
                return Err(invalid_data(format!(
                    "unknown V2 extended type code {ext} in DictEncoded dictionary"
                )));
            }
            let len = VInt::deserialize(input)?.0 as usize;
            advance_bytes(input, len)
        }
        other => Err(invalid_data(format!(
            "unknown V2 type code {other} in DictEncoded dictionary"
        ))),
    }
}

/// Decodes a compressed `DocStoreVersion::DictEncoded` block.
pub(crate) fn decode_dict_block(mut input: &[u8]) -> io::Result<DecodedDictBlock> {
    let mut decompressor = BlobDecompressor::new()?;

    // 1. Metadata blob
    let mut meta_buf = Vec::new();
    decompressor.read_blob(&mut input, &mut meta_buf)?;
    let mut meta = meta_buf.as_slice();

    let num_paths = VInt::deserialize(&mut meta)?.0 as usize;
    let mut path_segments = Vec::with_capacity(num_paths);
    let mut prev_path_bytes = Vec::new();
    for _ in 0..num_paths {
        let lcp_len = VInt::deserialize(&mut meta)?.0 as usize;
        let suffix_len = VInt::deserialize(&mut meta)?.0 as usize;
        if lcp_len > prev_path_bytes.len() || meta.len() < suffix_len {
            return Err(invalid_data("truncated path in DictEncoded block"));
        }
        prev_path_bytes.truncate(lcp_len);
        prev_path_bytes.extend_from_slice(&meta[..suffix_len]);
        meta = &meta[suffix_len..];
        path_segments.push(decode_path_segments(&prev_path_bytes)?);
    }

    let num_shapes = VInt::deserialize(&mut meta)?.0 as usize;
    let mut shapes = Vec::with_capacity(num_shapes);
    for _ in 0..num_shapes {
        let num_cols = VInt::deserialize(&mut meta)?.0 as usize;
        let mut path_ids = Vec::with_capacity(num_cols);
        let mut prev_path_id = 0u32;
        for _ in 0..num_cols {
            let encoded = u32::try_from(VInt::deserialize(&mut meta)?.0)
                .map_err(|_| invalid_data("path_id delta overflow in DictEncoded shape"))?;
            let path_id = prev_path_id.wrapping_add(zigzag_decode(encoded) as u32);
            if (path_id as usize) >= num_paths {
                return Err(invalid_data("path_id out of range in DictEncoded shape"));
            }
            path_ids.push(path_id);
            prev_path_id = path_id;
        }
        shapes.push(path_ids);
    }

    let num_docs = VInt::deserialize(&mut meta)?.0 as usize;
    let mut doc_shape_ids = Vec::with_capacity(num_docs);
    for _ in 0..num_docs {
        let shape_id = VInt::deserialize(&mut meta)?.0 as u32;
        if (shape_id as usize) >= num_shapes {
            return Err(invalid_data("shape_id out of range in DictEncoded block"));
        }
        doc_shape_ids.push(shape_id);
    }

    let mut path_has_multi_values = Vec::with_capacity(num_paths);
    let mut col_value_counts = Vec::with_capacity(num_paths);
    let mut col_mv_counts = Vec::with_capacity(num_paths);
    let mut total_values = 0usize;
    let mut total_mv = 0usize;
    for _ in 0..num_paths {
        let flag = u8::deserialize(&mut meta)?;
        if flag > 1 {
            return Err(invalid_data(format!(
                "invalid multi-value flag {flag} in DictEncoded block"
            )));
        }
        let has_mv = flag == 1;
        let value_count = VInt::deserialize(&mut meta)?.0 as usize;
        let mv_count = if has_mv {
            VInt::deserialize(&mut meta)?.0 as usize
        } else {
            0
        };
        path_has_multi_values.push(has_mv);
        col_value_counts.push(value_count);
        col_mv_counts.push(mv_count);
        total_values = total_values
            .checked_add(value_count)
            .ok_or_else(|| invalid_data("value count overflow in DictEncoded block"))?;
        total_mv = total_mv
            .checked_add(mv_count)
            .ok_or_else(|| invalid_data("multi-value count overflow in DictEncoded block"))?;
    }

    let num_unique_values = VInt::deserialize(&mut meta)?.0 as usize;
    if !meta.is_empty() {
        return Err(invalid_data("trailing bytes in DictEncoded metadata"));
    }

    // 2. Dictionary blob: scan self-delimiting V2 values to recover offsets.
    let mut dict_bytes = Vec::new();
    decompressor.read_blob(&mut input, &mut dict_bytes)?;
    let mut dict_offsets = Vec::with_capacity(num_unique_values + 1);
    let mut dict_cursor = dict_bytes.as_slice();
    for _ in 0..num_unique_values {
        let offset = dict_bytes.len() - dict_cursor.len();
        dict_offsets.push(offset as u32);
        skip_v2_value(&mut dict_cursor)?;
    }
    if !dict_cursor.is_empty() {
        return Err(invalid_data("trailing bytes in DictEncoded dictionary"));
    }
    dict_offsets.push(dict_bytes.len() as u32);

    // 3. Column-major value IDs (undo continuous zigzag-delta).
    let mut lane_buf = Vec::new();
    let mut column_value_ids = decompressor.read_u32_lanes(&mut input, &mut lane_buf)?;
    if column_value_ids.len() != total_values {
        return Err(invalid_data(
            "value_ids length mismatch in DictEncoded block",
        ));
    }
    let mut prev_id = 0u32;
    for id in &mut column_value_ids {
        prev_id = prev_id.wrapping_add(zigzag_decode(*id) as u32);
        if (prev_id as usize) >= num_unique_values {
            return Err(invalid_data("value_id out of range in DictEncoded block"));
        }
        *id = prev_id;
    }

    // 4. Column-major multi-value counts.
    let column_mv_counts = decompressor.read_u32_lanes(&mut input, &mut lane_buf)?;
    if column_mv_counts.len() != total_mv {
        return Err(invalid_data(
            "multi_value_counts length mismatch in DictEncoded block",
        ));
    }

    // 5. Transpose from column-major to document-major order for fast contiguous reads.
    let mut col_val_pos = Vec::with_capacity(num_paths);
    let mut col_val_end = Vec::with_capacity(num_paths);
    let mut col_mv_pos = Vec::with_capacity(num_paths);
    let mut col_mv_end = Vec::with_capacity(num_paths);
    let mut val_run = 0usize;
    let mut mv_run = 0usize;
    for p in 0..num_paths {
        col_val_pos.push(val_run);
        val_run += col_value_counts[p];
        col_val_end.push(val_run);

        col_mv_pos.push(mv_run);
        mv_run += col_mv_counts[p];
        col_mv_end.push(mv_run);
    }

    let mut doc_value_ids = Vec::with_capacity(total_values);
    let mut doc_value_starts = Vec::with_capacity(num_docs);
    let mut doc_multi_value_counts = Vec::with_capacity(total_mv);
    let mut doc_multi_value_starts = if total_mv > 0 {
        Vec::with_capacity(num_docs)
    } else {
        Vec::new()
    };

    for &shape_id in &doc_shape_ids {
        doc_value_starts.push(doc_value_ids.len() as u32);
        if total_mv > 0 {
            doc_multi_value_starts.push(doc_multi_value_counts.len() as u32);
        }
        for &path_id in &shapes[shape_id as usize] {
            let p = path_id as usize;
            let count = if path_has_multi_values[p] {
                let mv_idx = col_mv_pos[p];
                if mv_idx >= col_mv_end[p] {
                    return Err(invalid_data(
                        "multi-value counts exhausted in DictEncoded block",
                    ));
                }
                col_mv_pos[p] = mv_idx + 1;
                let mv = column_mv_counts[mv_idx];
                doc_multi_value_counts.push(mv);
                if mv == 0 {
                    1usize
                } else {
                    mv as usize
                }
            } else {
                1usize
            };
            let val_idx = col_val_pos[p];
            let val_next = val_idx + count;
            if val_next > col_val_end[p] {
                return Err(invalid_data("column values exhausted in DictEncoded block"));
            }
            col_val_pos[p] = val_next;
            doc_value_ids.extend_from_slice(&column_value_ids[val_idx..val_next]);
        }
    }

    if col_val_pos != col_val_end || col_mv_pos != col_mv_end {
        return Err(invalid_data("unconsumed column data in DictEncoded block"));
    }

    Ok(DecodedDictBlock {
        path_segments,
        path_has_multi_values,
        shapes,
        doc_shape_ids,
        dict_bytes,
        dict_offsets,
        doc_value_ids,
        doc_value_starts,
        doc_multi_value_counts,
        doc_multi_value_starts,
    })
}

enum JsonNode<'a> {
    EncodedValue(&'a [u8]),
    Array(Vec<&'a [u8]>),
    Object(Vec<(&'a str, JsonNode<'a>)>),
}

impl<'a> JsonNode<'a> {
    fn insert_path(&mut self, segments: &'a [String], leaf: JsonNode<'a>) -> io::Result<()> {
        let (first, rest) = (&segments[0], &segments[1..]);
        let JsonNode::Object(fields) = self else {
            return Err(invalid_data(
                "conflicting scalar and object path in DictEncoded block",
            ));
        };
        if rest.is_empty() {
            fields.push((first.as_str(), leaf));
            return Ok(());
        }
        if let Some((_, existing)) = fields.iter_mut().find(|(key, _)| *key == first.as_str()) {
            existing.insert_path(rest, leaf)
        } else {
            let mut child = JsonNode::Object(Vec::new());
            child.insert_path(rest, leaf)?;
            fields.push((first.as_str(), child));
            Ok(())
        }
    }

    fn write_v2(&self, out: &mut Vec<u8>) {
        match self {
            JsonNode::EncodedValue(bytes) => out.extend_from_slice(bytes),
            JsonNode::Array(elements) => {
                out.push(type_codes::ARRAY_CODE);
                VInt(elements.len() as u64).serialize(out).unwrap();
                for elem in elements {
                    out.extend_from_slice(elem);
                }
            }
            JsonNode::Object(fields) => {
                out.push(type_codes::OBJECT_CODE);
                // Matches BinaryObjectSerializer: length is fields * 2, keys as TEXT_CODE strings.
                VInt((fields.len() * 2) as u64).serialize(out).unwrap();
                for (key, value) in fields {
                    out.push(type_codes::TEXT_CODE);
                    BinarySerializable::serialize(&Cow::Borrowed(*key), out).unwrap();
                    value.write_v2(out);
                }
            }
        }
    }
}

enum TopLevelField<'a> {
    EncodedValue(Field, &'a [u8]),
    Object(Field, JsonNode<'a>),
}

impl DecodedDictBlock {
    /// Writes the document at `doc_pos` within this block in Tantivy V2 binary format so any
    /// [`DocumentDeserialize`](crate::schema::document::DocumentDeserialize) implementation can
    /// decode it.
    pub(crate) fn write_v2_doc(
        &self,
        doc_pos: usize,
        schema: &Schema,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        if doc_pos >= self.doc_shape_ids.len() {
            return Err(invalid_data(format!(
                "DictEncoded doc_pos {doc_pos} out of range"
            )));
        }
        let shape = &self.shapes[self.doc_shape_ids[doc_pos] as usize];
        let mut val_cursor = self.doc_value_starts[doc_pos] as usize;
        let mut mv_cursor = self
            .doc_multi_value_starts
            .get(doc_pos)
            .copied()
            .unwrap_or(0) as usize;

        let mut top_fields: Vec<TopLevelField<'_>> = Vec::with_capacity(shape.len());

        for &path_id in shape {
            let p = path_id as usize;
            let segments = &self.path_segments[p];
            let Some(root_name) = segments.first() else {
                return Err(invalid_data("empty path in DictEncoded block"));
            };
            let field = schema.get_field(root_name).map_err(|_| {
                invalid_data(format!(
                    "field {root_name:?} from DictEncoded doc store not found in schema"
                ))
            })?;

            let (multi_value_count, count) = if self.path_has_multi_values[p] {
                let mv = self.doc_multi_value_counts[mv_cursor];
                mv_cursor += 1;
                (mv, if mv == 0 { 1usize } else { mv as usize })
            } else {
                (0, 1)
            };
            let value_ids = &self.doc_value_ids[val_cursor..val_cursor + count];
            val_cursor += count;

            if segments.len() == 1 {
                for &value_id in value_ids {
                    let bytes = self.dict_value_bytes(value_id);
                    top_fields.push(TopLevelField::EncodedValue(field, bytes));
                }
            } else {
                let leaf = if multi_value_count == 0 {
                    JsonNode::EncodedValue(self.dict_value_bytes(value_ids[0]))
                } else {
                    let mut elems = Vec::with_capacity(value_ids.len());
                    for &value_id in value_ids {
                        elems.push(self.dict_value_bytes(value_id));
                    }
                    JsonNode::Array(elems)
                };
                if let Some(TopLevelField::Object(_, obj)) = top_fields.iter_mut().find(
                    |top_field| matches!(top_field, TopLevelField::Object(f, _) if *f == field),
                ) {
                    obj.insert_path(&segments[1..], leaf)?;
                } else {
                    let mut obj = JsonNode::Object(Vec::new());
                    obj.insert_path(&segments[1..], leaf)?;
                    top_fields.push(TopLevelField::Object(field, obj));
                }
            }
        }

        out.clear();
        VInt(top_fields.len() as u64).serialize(out).unwrap();
        for top_field in top_fields {
            match top_field {
                TopLevelField::EncodedValue(field, bytes) => {
                    field.serialize(out).unwrap();
                    out.extend_from_slice(bytes);
                }
                TopLevelField::Object(field, obj) => {
                    field.serialize(out).unwrap();
                    obj.write_v2(out);
                }
            }
        }
        Ok(())
    }
}
