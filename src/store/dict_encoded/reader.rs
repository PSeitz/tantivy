use std::borrow::Cow;
use std::io;

use common::{BinarySerializable, VInt};

use super::{decode_path_segments, decode_u32_stream, read_compressed_blob};
use crate::schema::document::type_codes;
use crate::schema::{Field, Schema};

/// A fully decoded `DocStoreVersion::DictEncoded` block cached in `StoreReader`.
pub(crate) struct DecodedDictBlock {
    paths: Vec<Vec<String>>,
    shapes: Vec<DecodedShape>,
    doc_shape_ids: Vec<u32>,
    /// Row index of each doc within its shape.
    doc_row_in_shape: Vec<u32>,
}

struct DecodedShape {
    col_ids: Vec<u32>,
    columns: Vec<DecodedColumn>,
}

struct DecodedColumn {
    dict_bytes: Vec<u8>,
    /// Length = `num_unique + 1` (last element == `dict_bytes.len()`).
    dict_offsets: Vec<u32>,
    doc_vals: Vec<u32>,
    /// `None` when every row in the shape has a single value (`count_tag == 0`).
    /// When `Some`, `row_val_offsets[row]` gives the starting index in `doc_vals` for `row`.
    doc_multi_value_counts: Option<Vec<u32>>,
    row_val_offsets: Vec<u32>,
}

impl DecodedColumn {
    #[inline]
    fn get_dict_value(&self, val_id: u32) -> io::Result<&[u8]> {
        let idx = val_id as usize;
        if idx + 1 >= self.dict_offsets.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("DictEncoded val_id {val_id} out of range"),
            ));
        }
        let start = self.dict_offsets[idx] as usize;
        let end = self.dict_offsets[idx + 1] as usize;
        Ok(&self.dict_bytes[start..end])
    }

    /// Returns `(count_tag, slice_of_val_ids)` for `row`.
    /// `count_tag == 0` means a single scalar value (`slice.len() == 1`).
    /// `count_tag >= 1` means a multi-value / JSON array of `count_tag` elements.
    #[inline]
    fn row_values(&self, row: usize) -> io::Result<(u32, &[u32])> {
        match &self.doc_multi_value_counts {
            None => {
                if row >= self.doc_vals.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "DictEncoded row index out of range",
                    ));
                }
                Ok((0, &self.doc_vals[row..row + 1]))
            }
            Some(counts) => {
                if row >= counts.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "DictEncoded multi-value row index out of range",
                    ));
                }
                let count_tag = counts[row];
                let num_vals = if count_tag == 0 {
                    1usize
                } else {
                    count_tag as usize
                };
                let start = self.row_val_offsets[row] as usize;
                let end = start + num_vals;
                if end > self.doc_vals.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "DictEncoded multi-value slice out of range",
                    ));
                }
                Ok((count_tag, &self.doc_vals[start..end]))
            }
        }
    }
}

/// Decodes a compressed `DocStoreVersion::DictEncoded` block.
pub(crate) fn decode_dict_block(mut input: &[u8]) -> io::Result<DecodedDictBlock> {
    let num_docs = VInt::deserialize(&mut input)?.0 as usize;

    // 1. paths
    let num_paths = VInt::deserialize(&mut input)?.0 as usize;
    let mut paths = Vec::with_capacity(num_paths);
    for _ in 0..num_paths {
        let len = VInt::deserialize(&mut input)?.0 as usize;
        if input.len() < len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated path table in DictEncoded block",
            ));
        }
        paths.push(decode_path_segments(&input[..len])?);
        input = &input[len..];
    }

    // 2. shapes
    let num_shapes = VInt::deserialize(&mut input)?.0 as usize;
    let mut shape_col_ids = Vec::with_capacity(num_shapes);
    for _ in 0..num_shapes {
        let num_cols = VInt::deserialize(&mut input)?.0 as usize;
        let mut col_ids = Vec::with_capacity(num_cols);
        for _ in 0..num_cols {
            let col_id = VInt::deserialize(&mut input)?.0 as u32;
            if col_id as usize >= num_paths {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("DictEncoded col_id {col_id} out of range"),
                ));
            }
            col_ids.push(col_id);
        }
        shape_col_ids.push(col_ids);
    }

    let mut lane_buf = Vec::new();

    // 3. doc_shape_ids
    let doc_shape_ids = decode_u32_stream(&mut input, &mut lane_buf)?;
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
    let mut dict_raw = Vec::new();
    read_compressed_blob(&mut input, &mut dict_raw)?;
    let mut dict_cursor: &[u8] = &dict_raw;

    let mut shapes = Vec::with_capacity(num_shapes);
    for col_ids in shape_col_ids {
        let mut columns = Vec::with_capacity(col_ids.len());
        for _ in 0..col_ids.len() {
            let num_unique = VInt::deserialize(&mut dict_cursor)?.0 as usize;
            let mut dict_bytes = Vec::new();
            let mut dict_offsets = Vec::with_capacity(num_unique + 1);
            for _ in 0..num_unique {
                let val_len = VInt::deserialize(&mut dict_cursor)?.0 as usize;
                if dict_cursor.len() < val_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated value in DictEncoded dict",
                    ));
                }
                dict_offsets.push(dict_bytes.len() as u32);
                dict_bytes.extend_from_slice(&dict_cursor[..val_len]);
                dict_cursor = &dict_cursor[val_len..];
            }
            dict_offsets.push(dict_bytes.len() as u32);
            columns.push(DecodedColumn {
                dict_bytes,
                dict_offsets,
                doc_vals: Vec::new(),
                doc_multi_value_counts: None,
                row_val_offsets: Vec::new(),
            });
        }
        shapes.push(DecodedShape { col_ids, columns });
    }

    // 5. doc_vals (+ optional doc_multi_value_counts) per shape & column
    for shape in &mut shapes {
        for col in &mut shape.columns {
            let has_multi = u8::deserialize(&mut input)?;
            if has_multi == 1 {
                let counts = decode_u32_stream(&mut input, &mut lane_buf)?;
                let mut offsets = Vec::with_capacity(counts.len());
                let mut running = 0u32;
                for &count_tag in &counts {
                    offsets.push(running);
                    running += if count_tag == 0 { 1 } else { count_tag };
                }
                col.doc_multi_value_counts = Some(counts);
                col.row_val_offsets = offsets;
            } else if has_multi != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid has_multi flag {has_multi} in DictEncoded block"),
                ));
            }
            col.doc_vals = decode_u32_stream(&mut input, &mut lane_buf)?;
        }
    }

    Ok(DecodedDictBlock {
        paths,
        shapes,
        doc_shape_ids,
        doc_row_in_shape,
    })
}

enum JsonNode<'a> {
    RawValue(&'a [u8]),
    Array(Vec<&'a [u8]>),
    Object(Vec<(&'a str, JsonNode<'a>)>),
}

impl<'a> JsonNode<'a> {
    fn insert_path(&mut self, segments: &'a [String], leaf: JsonNode<'a>) -> io::Result<()> {
        let Some((first, rest)) = segments.split_first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty nested path in DictEncoded block",
            ));
        };
        let entries = match self {
            JsonNode::Object(entries) => entries,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "conflicting scalar and object path in DictEncoded block",
                ));
            }
        };
        if rest.is_empty() {
            entries.push((first.as_str(), leaf));
            return Ok(());
        }
        if let Some((_, existing)) = entries.iter_mut().find(|(key, _)| *key == first.as_str()) {
            existing.insert_path(rest, leaf)
        } else {
            let mut child = JsonNode::Object(Vec::new());
            child.insert_path(rest, leaf)?;
            entries.push((first.as_str(), child));
            Ok(())
        }
    }

    fn serialize_v2(&self, out: &mut Vec<u8>) -> io::Result<()> {
        match self {
            JsonNode::RawValue(bytes) => {
                out.extend_from_slice(bytes);
                Ok(())
            }
            JsonNode::Array(elements) => {
                out.push(type_codes::ARRAY_CODE);
                VInt(elements.len() as u64).serialize(out)?;
                for elem in elements {
                    out.extend_from_slice(elem);
                }
                Ok(())
            }
            JsonNode::Object(entries) => {
                out.push(type_codes::OBJECT_CODE);
                // Matches BinaryObjectSerializer: length is entries * 2, keys as TEXT_CODE strings.
                VInt((entries.len() * 2) as u64).serialize(out)?;
                for (key, value) in entries {
                    out.push(type_codes::TEXT_CODE);
                    BinarySerializable::serialize(&Cow::Borrowed(*key), out)?;
                    value.serialize_v2(out)?;
                }
                Ok(())
            }
        }
    }
}

enum TopFieldEntry<'a> {
    RawValue(Field, &'a [u8]),
    Object(Field, JsonNode<'a>),
}

impl DecodedDictBlock {
    /// Materializes a single document at `doc_pos` (relative to block start) into Tantivy V2
    /// document binary format so any [`DocumentDeserialize`](crate::schema::document::DocumentDeserialize)
    /// implementation can decode it without format-specific code.
    pub(crate) fn materialize_v2_doc(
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

        let mut top_entries: Vec<TopFieldEntry<'_>> = Vec::with_capacity(shape.col_ids.len());

        for (&col_id, col) in shape.col_ids.iter().zip(&shape.columns) {
            let segments = &self.paths[col_id as usize];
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
            let (count_tag, val_ids) = col.row_values(row)?;

            if segments.len() == 1 {
                for &val_id in val_ids {
                    let bytes = col.get_dict_value(val_id)?;
                    top_entries.push(TopFieldEntry::RawValue(field, bytes));
                }
            } else {
                let leaf = if count_tag == 0 {
                    JsonNode::RawValue(col.get_dict_value(val_ids[0])?)
                } else {
                    let mut elems = Vec::with_capacity(val_ids.len());
                    for &val_id in val_ids {
                        elems.push(col.get_dict_value(val_id)?);
                    }
                    JsonNode::Array(elems)
                };
                if let Some(TopFieldEntry::Object(_, obj)) = top_entries
                    .iter_mut()
                    .find(|entry| matches!(entry, TopFieldEntry::Object(f, _) if *f == field))
                {
                    obj.insert_path(&segments[1..], leaf)?;
                } else {
                    let mut obj = JsonNode::Object(Vec::new());
                    obj.insert_path(&segments[1..], leaf)?;
                    top_entries.push(TopFieldEntry::Object(field, obj));
                }
            }
        }

        out.clear();
        VInt(top_entries.len() as u64).serialize(out)?;
        for entry in top_entries {
            match entry {
                TopFieldEntry::RawValue(field, bytes) => {
                    field.serialize(out)?;
                    out.extend_from_slice(bytes);
                }
                TopFieldEntry::Object(field, obj) => {
                    field.serialize(out)?;
                    obj.serialize_v2(out)?;
                }
            }
        }
        Ok(())
    }
}
