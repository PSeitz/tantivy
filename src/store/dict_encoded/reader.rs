use std::borrow::Cow;
use std::io;

use common::{BinarySerializable, VInt};

use super::{decode_path_segments, decode_u32_lanes, read_compressed_blob};
use crate::schema::document::type_codes;
use crate::schema::{Field, Schema};

/// A decoded `DocStoreVersion::DictEncoded` block cached in `StoreReader`.
pub(crate) struct DecodedDictBlock {
    path_segments: Vec<Vec<String>>,
    shapes: Vec<DecodedShape>,
    doc_shape_ids: Vec<u32>,
    /// Row index of each document within its shape.
    doc_row_in_shape: Vec<u32>,
}

struct DecodedShape {
    path_ids: Vec<u32>,
    columns: Vec<DecodedColumn>,
}

struct DecodedColumn {
    dict_bytes: Vec<u8>,
    /// Byte start offsets in `dict_bytes`, with a trailing sentinel equal to `dict_bytes.len()`.
    dict_offsets: Vec<u32>,
    value_ids: Vec<u32>,
    /// `None` when every row in the shape has a single scalar value (`multi_value_count == 0`).
    /// When `Some`, `row_value_offsets[row]` is the starting index in `value_ids` for `row`.
    multi_value_counts: Option<Vec<u32>>,
    row_value_offsets: Vec<u32>,
}

impl DecodedColumn {
    #[inline]
    fn dict_value_bytes(&self, value_id: u32) -> io::Result<&[u8]> {
        let idx = value_id as usize;
        if idx + 1 >= self.dict_offsets.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("DictEncoded value_id {value_id} out of range"),
            ));
        }
        let start = self.dict_offsets[idx] as usize;
        let end = self.dict_offsets[idx + 1] as usize;
        Ok(&self.dict_bytes[start..end])
    }

    /// Returns `(multi_value_count, value_ids)` for `row`.
    /// `multi_value_count == 0` indicates a scalar value (`value_ids.len() == 1`).
    /// `multi_value_count >= 1` indicates a multi-value field or JSON array with that many
    /// elements.
    #[inline]
    fn row_value_ids(&self, row: usize) -> io::Result<(u32, &[u32])> {
        match &self.multi_value_counts {
            None => {
                if row >= self.value_ids.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "DictEncoded row index out of range",
                    ));
                }
                Ok((0, &self.value_ids[row..row + 1]))
            }
            Some(counts) => {
                if row >= counts.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "DictEncoded multi-value row index out of range",
                    ));
                }
                let multi_value_count = counts[row];
                let num_values = if multi_value_count == 0 {
                    1usize
                } else {
                    multi_value_count as usize
                };
                let start = self.row_value_offsets[row] as usize;
                let end = start + num_values;
                if end > self.value_ids.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "DictEncoded multi-value slice out of range",
                    ));
                }
                Ok((multi_value_count, &self.value_ids[start..end]))
            }
        }
    }
}

/// Decodes a compressed `DocStoreVersion::DictEncoded` block.
pub(crate) fn decode_dict_block(mut input: &[u8]) -> io::Result<DecodedDictBlock> {
    let num_docs = VInt::deserialize(&mut input)?.0 as usize;

    // 1. paths
    let num_paths = VInt::deserialize(&mut input)?.0 as usize;
    let mut path_segments = Vec::with_capacity(num_paths);
    for _ in 0..num_paths {
        let len = VInt::deserialize(&mut input)?.0 as usize;
        if input.len() < len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated path table in DictEncoded block",
            ));
        }
        path_segments.push(decode_path_segments(&input[..len])?);
        input = &input[len..];
    }

    // 2. shapes
    let num_shapes = VInt::deserialize(&mut input)?.0 as usize;
    let mut shape_path_ids = Vec::with_capacity(num_shapes);
    for _ in 0..num_shapes {
        let num_cols = VInt::deserialize(&mut input)?.0 as usize;
        let mut path_ids = Vec::with_capacity(num_cols);
        for _ in 0..num_cols {
            let path_id = VInt::deserialize(&mut input)?.0 as u32;
            if path_id as usize >= num_paths {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("DictEncoded path_id {path_id} out of range"),
                ));
            }
            path_ids.push(path_id);
        }
        shape_path_ids.push(path_ids);
    }

    let mut lane_buf = Vec::new();

    // 3. doc_shape_ids
    let doc_shape_ids = decode_u32_lanes(&mut input, &mut lane_buf)?;
    if doc_shape_ids.len() != num_docs {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "DictEncoded doc_shape_ids length {} != num_docs {num_docs}",
                doc_shape_ids.len()
            ),
        ));
    }

    let mut shape_row_counters = vec![0u32; num_shapes];
    let mut doc_row_in_shape = Vec::with_capacity(num_docs);
    for &shape_id in &doc_shape_ids {
        let idx = shape_id as usize;
        if idx >= num_shapes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("DictEncoded shape_id {shape_id} out of range"),
            ));
        }
        doc_row_in_shape.push(shape_row_counters[idx]);
        shape_row_counters[idx] += 1;
    }

    // 4. dict blob
    let mut dict_blob = Vec::new();
    read_compressed_blob(&mut input, &mut dict_blob)?;
    let mut dict_input: &[u8] = &dict_blob;

    let mut shapes = Vec::with_capacity(num_shapes);
    for path_ids in shape_path_ids {
        let mut columns = Vec::with_capacity(path_ids.len());
        for _ in 0..path_ids.len() {
            let num_unique = VInt::deserialize(&mut dict_input)?.0 as usize;
            let mut dict_bytes = Vec::new();
            let mut dict_offsets = Vec::with_capacity(num_unique + 1);
            for _ in 0..num_unique {
                let value_len = VInt::deserialize(&mut dict_input)?.0 as usize;
                if dict_input.len() < value_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated value in DictEncoded dict",
                    ));
                }
                dict_offsets.push(dict_bytes.len() as u32);
                dict_bytes.extend_from_slice(&dict_input[..value_len]);
                dict_input = &dict_input[value_len..];
            }
            dict_offsets.push(dict_bytes.len() as u32);
            columns.push(DecodedColumn {
                dict_bytes,
                dict_offsets,
                value_ids: Vec::new(),
                multi_value_counts: None,
                row_value_offsets: Vec::new(),
            });
        }
        shapes.push(DecodedShape { path_ids, columns });
    }

    // 5. value_ids (+ optional multi_value_counts) per shape and column
    for shape in &mut shapes {
        for col in &mut shape.columns {
            let has_multi_values = u8::deserialize(&mut input)?;
            if has_multi_values == 1 {
                let counts = decode_u32_lanes(&mut input, &mut lane_buf)?;
                let mut offsets = Vec::with_capacity(counts.len());
                let mut value_offset = 0u32;
                for &multi_value_count in &counts {
                    offsets.push(value_offset);
                    value_offset += if multi_value_count == 0 {
                        1
                    } else {
                        multi_value_count
                    };
                }
                col.multi_value_counts = Some(counts);
                col.row_value_offsets = offsets;
            } else if has_multi_values != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "invalid has_multi_values flag {has_multi_values} in DictEncoded block"
                    ),
                ));
            }
            col.value_ids = decode_u32_lanes(&mut input, &mut lane_buf)?;
        }
    }

    Ok(DecodedDictBlock {
        path_segments,
        shapes,
        doc_shape_ids,
        doc_row_in_shape,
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
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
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
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("DictEncoded doc_pos {doc_pos} out of range"),
            ));
        }
        let shape_id = self.doc_shape_ids[doc_pos] as usize;
        let row = self.doc_row_in_shape[doc_pos] as usize;
        let shape = &self.shapes[shape_id];

        let mut top_fields: Vec<TopLevelField<'_>> = Vec::with_capacity(shape.path_ids.len());

        for (&path_id, col) in shape.path_ids.iter().zip(&shape.columns) {
            let segments = &self.path_segments[path_id as usize];
            let Some(root_name) = segments.first() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty path in DictEncoded block",
                ));
            };
            let field = schema.get_field(root_name).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("field {root_name:?} from DictEncoded doc store not found in schema"),
                )
            })?;
            let (multi_value_count, value_ids) = col.row_value_ids(row)?;

            if segments.len() == 1 {
                for &value_id in value_ids {
                    let bytes = col.dict_value_bytes(value_id)?;
                    top_fields.push(TopLevelField::EncodedValue(field, bytes));
                }
            } else {
                let leaf = if multi_value_count == 0 {
                    JsonNode::EncodedValue(col.dict_value_bytes(value_ids[0])?)
                } else {
                    let mut elems = Vec::with_capacity(value_ids.len());
                    for &value_id in value_ids {
                        elems.push(col.dict_value_bytes(value_id)?);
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
