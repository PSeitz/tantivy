//! Dictionary-encoded, shape-grouped columnar document store (`DocStoreVersion::DictEncoded`).
//!
//! Each block is self-contained and preserves exact document ID order:
//! 1. `paths`: flat length-prefixed UTF-8 segment sequences (first segment = top-level field
//!    name, remaining segments = nested JSON keys).
//! 2. `shapes`: each shape is a `Vec<u32>` of `col_id`s present in matching documents.
//! 3. `doc_shape_ids`: `[u32]` mapping each doc in the block to its shape (4-lane + ZSTD).
//! 4. `dict`: one ZSTD-compressed blob of Tantivy-tagged unique values grouped by column.
//! 5. `doc_vals`: per shape & column, optional `doc_multi_value_counts` (`0` = single value,
//!    `>= 1` = multi-value count) and `doc_vals` local value IDs (each 4-lane + ZSTD).

mod reader;
mod writer;

use std::io::{self, Write};

use common::{BinarySerializable, VInt};

pub(crate) use self::reader::{decode_dict_block, DecodedDictBlock};
pub(crate) use self::writer::{compress_dict_block, DictEncodedBlockBuilder, RawDictBlock};

const LANE_ALL_ZERO: u8 = 0;
const LANE_RAW: u8 = 1;
const LANE_ZSTD: u8 = 2;

const BLOB_RAW: u8 = 0;
const BLOB_ZSTD: u8 = 1;

/// Appends one length-prefixed UTF-8 segment to a flattened path byte buffer.
#[inline]
pub fn encode_path_segment(out: &mut Vec<u8>, segment: &str) {
    VInt(segment.len() as u64)
        .serialize(out)
        .expect("writing to Vec cannot fail");
    out.extend_from_slice(segment.as_bytes());
}

/// Decodes a flattened path byte slice into its UTF-8 segment list.
pub fn decode_path_segments(mut bytes: &[u8]) -> io::Result<Vec<String>> {
    let mut segments = Vec::new();
    while !bytes.is_empty() {
        let len = VInt::deserialize(&mut bytes)?.0 as usize;
        if bytes.len() < len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated path segment in DictEncoded block",
            ));
        }
        let seg = std::str::from_utf8(&bytes[..len]).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid UTF-8 in DictEncoded path segment: {err}"),
            )
        })?;
        segments.push(seg.to_string());
        bytes = &bytes[len..];
    }
    Ok(segments)
}

/// Compresses a raw byte blob with ZSTD (when `zstd-compression` is enabled and non-empty),
/// prefixed with a 1-byte codec tag and compressed length.
pub(crate) fn write_compressed_blob(
    data: &[u8],
    compression_level: Option<i32>,
    scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    #[cfg(feature = "zstd-compression")]
    {
        if data.len() >= 16 {
            super::compression_zstd_block::compress(data, scratch, compression_level)?;
            if scratch.len() < data.len() {
                out.push(BLOB_ZSTD);
                VInt(scratch.len() as u64).serialize(out)?;
                out.extend_from_slice(scratch);
                return Ok(());
            }
        }
    }
    #[cfg(not(feature = "zstd-compression"))]
    let _ = (compression_level, scratch);

    out.push(BLOB_RAW);
    VInt(data.len() as u64).serialize(out)?;
    out.extend_from_slice(data);
    Ok(())
}

/// Reads a blob written by [`write_compressed_blob`].
pub(crate) fn read_compressed_blob(input: &mut &[u8], out: &mut Vec<u8>) -> io::Result<()> {
    let tag = u8::deserialize(input)?;
    let len = VInt::deserialize(input)?.0 as usize;
    if input.len() < len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated blob in DictEncoded block",
        ));
    }
    let payload = &input[..len];
    *input = &input[len..];
    match tag {
        BLOB_RAW => {
            out.clear();
            out.extend_from_slice(payload);
            Ok(())
        }
        BLOB_ZSTD => {
            #[cfg(feature = "zstd-compression")]
            {
                super::compression_zstd_block::decompress(payload, out)
            }
            #[cfg(not(feature = "zstd-compression"))]
            {
                let _ = (payload, out);
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "zstd-compression feature is required to read ZSTD-compressed DictEncoded \
                     blocks",
                ))
            }
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid blob tag {other} in DictEncoded block"),
        )),
    }
}

/// Encodes a `&[u32]` stream by splitting into 4 byte lanes and ZSTD-compressing each lane.
/// All-zero lanes emit a single tag byte with zero payload.
pub(crate) fn encode_u32_stream(
    values: &[u32],
    compression_level: Option<i32>,
    lane_buf: &mut Vec<u8>,
    zstd_buf: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    VInt(values.len() as u64).serialize(out)?;
    if values.is_empty() {
        return Ok(());
    }

    for shift in [0u32, 8, 16, 24] {
        lane_buf.clear();
        lane_buf.reserve(values.len());
        let mut any_nonzero = false;
        for &val in values {
            let byte = (val >> shift) as u8;
            any_nonzero |= byte != 0;
            lane_buf.push(byte);
        }
        if !any_nonzero {
            out.push(LANE_ALL_ZERO);
            continue;
        }
        #[cfg(feature = "zstd-compression")]
        {
            if lane_buf.len() >= 16 {
                super::compression_zstd_block::compress(lane_buf, zstd_buf, compression_level)?;
                if zstd_buf.len() < lane_buf.len() {
                    out.push(LANE_ZSTD);
                    VInt(zstd_buf.len() as u64).serialize(out)?;
                    out.extend_from_slice(zstd_buf);
                    continue;
                }
            }
        }
        #[cfg(not(feature = "zstd-compression"))]
        let _ = (compression_level, &zstd_buf);

        out.push(LANE_RAW);
        VInt(lane_buf.len() as u64).serialize(out)?;
        out.extend_from_slice(lane_buf);
    }
    Ok(())
}

/// Decodes a `Vec<u32>` stream encoded by [`encode_u32_stream`].
pub(crate) fn decode_u32_stream(input: &mut &[u8], lane_buf: &mut Vec<u8>) -> io::Result<Vec<u32>> {
    let count = VInt::deserialize(input)?.0 as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut values = vec![0u32; count];
    for shift in [0u32, 8, 16, 24] {
        let tag = u8::deserialize(input)?;
        match tag {
            LANE_ALL_ZERO => continue,
            LANE_RAW => {
                let len = VInt::deserialize(input)?.0 as usize;
                if len != count || input.len() < len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid raw lane length in DictEncoded u32 stream",
                    ));
                }
                for (dst, &byte) in values.iter_mut().zip(&input[..len]) {
                    *dst |= (byte as u32) << shift;
                }
                *input = &input[len..];
            }
            LANE_ZSTD => {
                let len = VInt::deserialize(input)?.0 as usize;
                if input.len() < len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated zstd lane in DictEncoded u32 stream",
                    ));
                }
                let compressed = &input[..len];
                *input = &input[len..];
                #[cfg(feature = "zstd-compression")]
                {
                    super::compression_zstd_block::decompress(compressed, lane_buf)?;
                    if lane_buf.len() != count {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "decompressed lane length mismatch in DictEncoded u32 stream",
                        ));
                    }
                    for (dst, &byte) in values.iter_mut().zip(lane_buf.iter()) {
                        *dst |= (byte as u32) << shift;
                    }
                }
                #[cfg(not(feature = "zstd-compression"))]
                {
                    let _ = (compressed, &lane_buf);
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "zstd-compression feature is required to decode DictEncoded u32 lane",
                    ));
                }
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid lane tag {other} in DictEncoded u32 stream"),
                ));
            }
        }
    }
    Ok(values)
}

#[inline]
pub(crate) fn write_bytes_with_len(bytes: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
    VInt(bytes.len() as u64).serialize(out)?;
    out.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::*;
    use crate::directory::{Directory, RamDirectory};
    use crate::schema::document::{Document, PathItem, ReferenceValueLeaf};
    use crate::schema::{
        Field, OwnedValue, Schema, TantivyDocument, Value, INDEXED, STORED, STRING, TEXT,
    };
    use crate::store::{Compressor, DocStoreVersion, StoreReader, StoreWriter};
    use crate::{Index, IndexSettings, Term};

    fn roundtrip_docs(docs: &[TantivyDocument], schema: &Schema, block_size: usize) {
        for dedicated_thread in [false, true] {
            let dir = RamDirectory::create();
            let path = Path::new("store");
            let write = dir.open_write(path).unwrap();
            #[cfg(feature = "zstd-compression")]
            let compressor = Compressor::Zstd(crate::store::ZstdCompressor {
                compression_level: Some(3),
            });
            #[cfg(not(feature = "zstd-compression"))]
            let compressor = Compressor::None;
            let mut writer = StoreWriter::new_with_version(
                write,
                compressor,
                block_size,
                dedicated_thread,
                DocStoreVersion::DictEncoded,
            )
            .unwrap();
            for doc in docs {
                writer.store(doc, schema).unwrap();
            }
            writer.close().unwrap();

            let file = dir.open_read(path).unwrap();
            let reader = StoreReader::open_with_schema(file, 4, Some(schema.clone())).unwrap();
            assert_eq!(reader.doc_store_version(), DocStoreVersion::DictEncoded);

            for (doc_id, expected) in docs.iter().enumerate() {
                let actual: TantivyDocument = reader.get(doc_id as u32).unwrap();
                let mut expected_stored = TantivyDocument::default();
                for (field, val) in expected.iter_fields_and_values() {
                    if schema.get_field_entry(field).is_stored() {
                        expected_stored.add_field_value(field, val);
                    }
                }
                assert_eq!(
                    actual.to_json(schema),
                    expected_stored.to_json(schema),
                    "mismatch at doc_id={doc_id} (dedicated_thread={dedicated_thread})"
                );
            }

            let iter_docs: Vec<TantivyDocument> =
                reader.iter(None).collect::<crate::Result<_>>().unwrap();
            assert_eq!(iter_docs.len(), docs.len());
            for (doc_id, (actual, expected)) in iter_docs.iter().zip(docs.iter()).enumerate() {
                let mut expected_stored = TantivyDocument::default();
                for (field, val) in expected.iter_fields_and_values() {
                    if schema.get_field_entry(field).is_stored() {
                        expected_stored.add_field_value(field, val);
                    }
                }
                assert_eq!(
                    actual.to_json(schema),
                    expected_stored.to_json(schema),
                    "iter mismatch at doc_id={doc_id}"
                );
            }
        }
    }

    #[test]
    fn test_dict_encoded_shapes_multivalues_and_nested_json() {
        let mut builder = Schema::builder();
        let f_service = builder.add_text_field("service", STRING | STORED);
        let f_tags = builder.add_text_field("tags", STRING | STORED);
        let f_count = builder.add_u64_field("count", STORED);
        let f_dynamic = builder.add_json_field("_dynamic", STORED);
        let f_unstored = builder.add_text_field("unstored", TEXT);
        let schema = builder.build();

        let mut docs = Vec::new();
        for i in 0..200u64 {
            let mut doc = TantivyDocument::default();
            doc.add_text(f_unstored, "ignored");
            if i % 50 == 0 {
                // Empty stored doc
                docs.push(doc);
                continue;
            }
            doc.add_text(f_service, if i % 2 == 0 { "checkout" } else { "billing" });
            doc.add_u64(f_count, i);
            // Mix single and multi-value (including non-consecutive)
            doc.add_text(f_tags, "tag-a");
            if i % 3 == 0 {
                doc.add_text(f_tags, "tag-b");
                doc.add_text(f_tags, format!("uniq-{i}"));
            }
            let dynamic_json = match i % 4 {
                0 => json!({
                    "trace_id": format!("trace-{i:032}"),
                    "attrs": {
                        "k8s.pod": format!("pod-{}", i % 5),
                        "env": "prod",
                        "single_arr": ["only-one"],
                        "empty_arr": [],
                        "empty_obj": {},
                        "key\0with\x01ctrl": "ok"
                    }
                }),
                1 => json!({
                    "trace_id": format!("trace-{i:032}"),
                    "attrs": {
                        "k8s.pod": format!("pod-{}", i % 5),
                        "nums": [1, 2, 3],
                        "nested_arr": [{"a": 1}, {"b": "two"}]
                    }
                }),
                2 => json!({
                    "trace_id": format!("trace-{i:032}"),
                    "nullable": null,
                    "flag": true
                }),
                _ => json!({}),
            };
            doc.add_object(
                f_dynamic,
                dynamic_json
                    .as_object()
                    .unwrap()
                    .clone()
                    .into_iter()
                    .map(|(k, v)| (k, OwnedValue::from(v)))
                    .collect(),
            );
            docs.push(doc);
        }

        // Small block size forces multiple blocks + high-cardinality cutoff check.
        roundtrip_docs(&docs, &schema, 4_096);
    }

    #[test]
    fn test_dict_encoded_custom_document_fast_path() {
        let mut builder = Schema::builder();
        let f_service = builder.add_text_field("service", STRING | STORED);
        let f_body = builder.add_text_field("body", TEXT | STORED);
        let f_dynamic = builder.add_json_field("_dynamic", STORED);
        let f_empty = builder.add_json_field("empty_json", STORED);
        let schema = builder.build();

        struct FastDoc {
            paths: Vec<Vec<u8>>,
            fields: Vec<(Field, OwnedValue)>,
            service: String,
            body: String,
            pod: String,
            tags: Vec<String>,
            force_fallback: bool,
        }

        impl Document for FastDoc {
            type Value<'a> = &'a OwnedValue;
            type FieldsValuesIter<'a> = std::iter::Map<
                std::slice::Iter<'a, (Field, OwnedValue)>,
                fn(&'a (Field, OwnedValue)) -> (Field, &'a OwnedValue),
            >;

            const FIELDS_SORTED: bool = true;

            fn iter_fields_and_values(&self) -> Self::FieldsValuesIter<'_> {
                self.fields.iter().map(|(f, v)| (*f, v))
            }

            fn resolve_stored_path(&self, path_id: u32) -> Option<&[u8]> {
                self.paths.get(path_id as usize).map(Vec::as_slice)
            }

            fn for_each_stored_path(
                &self,
                _schema: &Schema,
                f: &mut impl FnMut(u32, PathItem<'_>),
            ) -> bool {
                f(0, PathItem::Leaf(ReferenceValueLeaf::Str(&self.service)));
                if self.force_fallback {
                    // Simulate mid-doc fallback
                    return false;
                }
                f(1, PathItem::Leaf(ReferenceValueLeaf::Str(&self.body)));
                f(4, PathItem::EmptyObject);
                f(2, PathItem::Leaf(ReferenceValueLeaf::Str(&self.pod)));
                f(3, PathItem::Array(self.tags.len()));
                for tag in &self.tags {
                    f(3, PathItem::Leaf(ReferenceValueLeaf::Str(tag)));
                }
                f(5, PathItem::EmptyObject);
                true
            }
        }

        let mut p0 = Vec::new();
        encode_path_segment(&mut p0, "service");
        let mut p1 = Vec::new();
        encode_path_segment(&mut p1, "body");
        let mut p2 = Vec::new();
        encode_path_segment(&mut p2, "_dynamic");
        encode_path_segment(&mut p2, "attrs");
        encode_path_segment(&mut p2, "pod");
        let mut p3 = Vec::new();
        encode_path_segment(&mut p3, "_dynamic");
        encode_path_segment(&mut p3, "tags");
        let mut p4 = Vec::new();
        encode_path_segment(&mut p4, "_dynamic");
        encode_path_segment(&mut p4, "ScopeAttributes");
        let mut p5 = Vec::new();
        encode_path_segment(&mut p5, "empty_json");
        let paths = vec![p0, p1, p2, p3, p4, p5];

        let mut fast_docs = Vec::new();
        let mut expected_docs = Vec::new();
        for i in 0..100 {
            let service = format!("svc-{}", i % 3);
            let body = format!("message number {i}");
            let pod = format!("pod-{}", i % 4);
            let tags = if i % 3 == 0 {
                vec![]
            } else if i % 3 == 1 {
                vec!["solo".to_string()]
            } else {
                vec!["a".to_string(), "b".to_string()]
            };

            let mut expected = TantivyDocument::default();
            expected.add_text(f_service, &service);
            expected.add_text(f_body, &body);
            let dyn_obj = json!({
                "attrs": { "pod": pod },
                "tags": tags,
                "ScopeAttributes": {},
            });
            let dyn_val = OwnedValue::from(dyn_obj);
            let empty_val = OwnedValue::from(json!({}));
            expected.add_field_value(f_dynamic, &dyn_val);
            expected.add_field_value(f_empty, &empty_val);

            let fields = vec![
                (f_service, OwnedValue::Str(service.clone())),
                (f_body, OwnedValue::Str(body.clone())),
                (f_dynamic, dyn_val),
                (f_empty, empty_val),
            ];
            fast_docs.push(FastDoc {
                paths: paths.clone(),
                fields,
                service,
                body,
                pod,
                tags,
                force_fallback: i % 11 == 0,
            });
            expected_docs.push(expected);
        }

        let settings = IndexSettings {
            docstore_version: DocStoreVersion::DictEncoded,
            docstore_blocksize: 4_096,
            ..Default::default()
        };
        let index = Index::builder()
            .schema(schema.clone())
            .settings(settings)
            .create_in_ram()
            .unwrap();
        let mut writer = crate::SingleSegmentIndexWriter::new(index, 15_000_000).unwrap();
        for doc in fast_docs {
            writer.add_document(doc).unwrap();
        }
        let index = writer.finalize().unwrap();

        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.num_docs(), expected_docs.len() as u64);
        for seg_reader in searcher.segment_readers() {
            let store = seg_reader.get_store_reader(4).unwrap();
            assert_eq!(store.doc_store_version(), DocStoreVersion::DictEncoded);
            for (doc_id, expected) in expected_docs.iter().enumerate() {
                let actual: TantivyDocument = store.get(doc_id as u32).unwrap();
                assert_eq!(actual.to_json(&schema), expected.to_json(&schema));
            }
        }
    }

    #[test]
    fn test_dict_encoded_merge_stacking_and_deletes() {
        let mut builder = Schema::builder();
        let f_id = builder.add_u64_field("id", INDEXED | STORED);
        let f_body = builder.add_text_field("body", TEXT | STORED);
        let f_dyn = builder.add_json_field("_dynamic", STORED);
        let schema = builder.build();

        let settings = IndexSettings {
            docstore_version: DocStoreVersion::DictEncoded,
            docstore_blocksize: 1_024,
            ..Default::default()
        };
        let index = Index::builder()
            .schema(schema.clone())
            .settings(settings)
            .create_in_ram()
            .unwrap();
        let mut writer = index.writer_for_tests().unwrap();

        // Write 2 segments with multiple blocks each to test stacking + deletes.
        for seg in 0..2u64 {
            for i in 0..150u64 {
                let id = seg * 150 + i;
                let mut doc = TantivyDocument::default();
                doc.add_u64(f_id, id);
                doc.add_text(f_body, format!("hello world {id}"));
                doc.add_field_value(
                    f_dyn,
                    &OwnedValue::from(json!({"seg": seg, "k": format!("v-{}", id % 7)})),
                );
                writer.add_document(doc).unwrap();
            }
            writer.commit().unwrap();
        }

        // Delete a few docs from the first segment and merge all segments.
        writer.delete_term(Term::from_field_u64(f_id, 5));
        writer.delete_term(Term::from_field_u64(f_id, 42));
        writer.commit().unwrap();

        let seg_ids = index.searchable_segment_ids().unwrap();
        writer.merge(&seg_ids).wait().unwrap();

        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.num_docs(), 298);
        assert_eq!(searcher.segment_readers().len(), 1);
        let seg_reader = &searcher.segment_readers()[0];
        let store = seg_reader.get_store_reader(4).unwrap();
        assert_eq!(store.doc_store_version(), DocStoreVersion::DictEncoded);

        let mut seen_ids = Vec::new();
        for doc_res in store.iter::<TantivyDocument>(seg_reader.alive_bitset()) {
            let doc = doc_res.unwrap();
            let id = doc.get_first(f_id).unwrap().as_u64().unwrap();
            seen_ids.push(id);
        }
        seen_ids.sort();
        assert_eq!(seen_ids.len(), 298);
        assert!(!seen_ids.contains(&5));
        assert!(!seen_ids.contains(&42));
    }

    #[test]
    fn test_dict_encoded_same_shape_direct_and_rollback() {
        let mut builder = Schema::builder();
        let f_service = builder.add_text_field("service", STRING | STORED);
        let f_body = builder.add_text_field("body", TEXT | STORED);
        let f_extra = builder.add_text_field("extra", STRING | STORED);
        let f_dyn = builder.add_json_field("_dynamic", STORED);
        let schema = builder.build();

        let make_path = |segs: &[&str]| {
            let mut out = Vec::new();
            for s in segs {
                encode_path_segment(&mut out, s);
            }
            out
        };
        let paths = vec![
            make_path(&["service"]),           // 0
            make_path(&["body"]),              // 1
            make_path(&["extra"]),             // 2
            make_path(&["_dynamic", "scope"]), // 3
            make_path(&["_dynamic", "tags"]),  // 4
        ];

        struct DirectDoc {
            paths: Vec<Vec<u8>>,
            fields: Vec<(Field, OwnedValue)>,
            items: Vec<(u32, DirectItem)>,
            fallback_after: Option<usize>,
        }

        enum DirectItem {
            Str(String),
            EmptyObj,
            Array(Vec<String>),
        }

        impl Document for DirectDoc {
            type Value<'a> = &'a OwnedValue;
            type FieldsValuesIter<'a> = std::iter::Map<
                std::slice::Iter<'a, (Field, OwnedValue)>,
                fn(&'a (Field, OwnedValue)) -> (Field, &'a OwnedValue),
            >;

            const FIELDS_SORTED: bool = true;

            fn iter_fields_and_values(&self) -> Self::FieldsValuesIter<'_> {
                self.fields.iter().map(|(f, v)| (*f, v))
            }

            fn resolve_stored_path(&self, path_id: u32) -> Option<&[u8]> {
                self.paths.get(path_id as usize).map(Vec::as_slice)
            }

            fn for_each_stored_path(
                &self,
                _schema: &Schema,
                emit: &mut impl FnMut(u32, PathItem<'_>),
            ) -> bool {
                for (idx, (path_id, item)) in self.items.iter().enumerate() {
                    if self.fallback_after == Some(idx) {
                        return false;
                    }
                    match item {
                        DirectItem::Str(s) => {
                            emit(*path_id, PathItem::Leaf(ReferenceValueLeaf::Str(s)))
                        }
                        DirectItem::EmptyObj => emit(*path_id, PathItem::EmptyObject),
                        DirectItem::Array(elems) => {
                            emit(*path_id, PathItem::Array(elems.len()));
                            for elem in elems {
                                emit(*path_id, PathItem::Leaf(ReferenceValueLeaf::Str(elem)));
                            }
                        }
                    }
                }
                true
            }
        }

        let mut docs = Vec::new();
        let mut expected = Vec::new();
        // 150 docs crossing HIGH_CARD_CHECK_THRESHOLD (64) on `body`, with shape transitions
        // (shorter, longer, duplicate multi-value, non-empty array, mid-doc fallback).
        for i in 0..150usize {
            let service = format!("svc-{}", i % 3);
            let body = format!("unique-body-message-{i:04}");
            let mut exp = TantivyDocument::default();
            exp.add_text(f_service, &service);
            exp.add_text(f_body, &body);

            let mut fields = vec![
                (f_service, OwnedValue::Str(service.clone())),
                (f_body, OwnedValue::Str(body.clone())),
            ];
            let mut items = vec![(0, DirectItem::Str(service)), (1, DirectItem::Str(body))];
            let mut fallback_after = None;

            match i {
                // Shorter than previous shape (missing `_dynamic.scope`).
                10 | 80 => {}
                // Longer than previous shape (adds `extra`).
                11 | 81 => {
                    exp.add_text(f_extra, "ex");
                    fields.push((f_extra, OwnedValue::Str("ex".to_string())));
                    items.push((2, DirectItem::Str("ex".to_string())));
                    let dyn_val = OwnedValue::from(json!({ "scope": {} }));
                    exp.add_field_value(f_dyn, &dyn_val);
                    fields.push((f_dyn, dyn_val));
                    items.push((3, DirectItem::EmptyObj));
                }
                // Multi-value duplicate column on `extra`.
                12 | 82 => {
                    exp.add_text(f_extra, "a");
                    exp.add_text(f_extra, "b");
                    fields.push((f_extra, OwnedValue::Str("a".to_string())));
                    fields.push((f_extra, OwnedValue::Str("b".to_string())));
                    items.push((2, DirectItem::Str("a".to_string())));
                    items.push((2, DirectItem::Str("b".to_string())));
                }
                // Non-empty array aborts direct mode after matching prefix.
                13 | 83 => {
                    let dyn_val = OwnedValue::from(json!({ "scope": {}, "tags": ["t1", "t2"] }));
                    exp.add_field_value(f_dyn, &dyn_val);
                    fields.push((f_dyn, dyn_val));
                    items.push((3, DirectItem::EmptyObj));
                    items.push((4, DirectItem::Array(vec!["t1".into(), "t2".into()])));
                }
                // Mid-doc fallback after matching columns 0 and 1 (tests high-card rollback!).
                14 | 84 => {
                    let dyn_val = OwnedValue::from(json!({ "scope": {} }));
                    exp.add_field_value(f_dyn, &dyn_val);
                    fields.push((f_dyn, dyn_val));
                    items.push((3, DirectItem::EmptyObj));
                    fallback_after = Some(2);
                }
                // Default same-shape docs hitting the direct streaming path.
                _ => {
                    let dyn_val = OwnedValue::from(json!({ "scope": {} }));
                    exp.add_field_value(f_dyn, &dyn_val);
                    fields.push((f_dyn, dyn_val));
                    items.push((3, DirectItem::EmptyObj));
                }
            }
            docs.push(DirectDoc {
                paths: paths.clone(),
                fields,
                items,
                fallback_after,
            });
            expected.push(exp);
        }

        // Large block size so all 150 docs stay in ONE block and cross the high-card threshold.
        let settings = IndexSettings {
            docstore_version: DocStoreVersion::DictEncoded,
            docstore_blocksize: 256 * 1024,
            ..Default::default()
        };
        let index = Index::builder()
            .schema(schema.clone())
            .settings(settings)
            .create_in_ram()
            .unwrap();
        let mut writer = crate::SingleSegmentIndexWriter::new(index, 15_000_000).unwrap();
        for doc in docs {
            writer.add_document(doc).unwrap();
        }
        let index = writer.finalize().unwrap();
        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        let seg_reader = &searcher.segment_readers()[0];
        let store = seg_reader.get_store_reader(4).unwrap();
        for (doc_id, exp) in expected.iter().enumerate() {
            let actual: TantivyDocument = store.get(doc_id as u32).unwrap();
            assert_eq!(
                actual.to_json(&schema),
                exp.to_json(&schema),
                "doc_id={doc_id}"
            );
        }
    }
}
