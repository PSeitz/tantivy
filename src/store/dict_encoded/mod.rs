//! Block-global dictionary-encoded, columnar document store (`DocStoreVersion::DictEncoded`).
//!
//! Each block is self-contained and preserves document order:
//! 1. `meta` (ZSTD blob): LCP-coded field paths, delta-coded document shapes, per-document shape
//!    IDs, per-path value counts and multi-value flags, and the unique value count.
//! 2. `dict` (ZSTD blob): self-delimiting Tantivy V2 unique values grouped by their first path ID.
//! 3. `value_ids` (4 byte lanes + ZSTD): column-major dictionary value IDs, continuously
//!    zigzag-delta coded.
//! 4. `multi_value_counts` (4 byte lanes + ZSTD): per-row counts (`0` = scalar, `>= 1` =
//!    multi-value or JSON array element count) for paths that contain multi-values.

mod reader;
mod writer;

use std::io;

use common::{BinarySerializable, VInt};

pub(crate) use self::reader::{decode_dict_block, DecodedDictBlock};
pub(crate) use self::writer::{
    compress_dict_block, DictEncodedBlockBuilder, UncompressedDictBlock,
};

const BLOB_UNCOMPRESSED: u8 = 0;
const BLOB_ZSTD: u8 = 1;
const LANE_ALL_ZERO: u8 = 2;

/// Appends a length-prefixed UTF-8 segment to a path buffer.
#[inline]
pub fn encode_path_segment(out: &mut Vec<u8>, segment: &str) {
    write_bytes_with_len(segment.as_bytes(), out);
}

/// Decodes length-prefixed UTF-8 segments from an encoded path.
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

/// Compresses blobs and 4-lane `u32` arrays using a single reused ZSTD compressor context.
pub(crate) struct BlobCompressor {
    #[cfg(feature = "zstd-compression")]
    zstd: zstd::bulk::Compressor<'static>,
    #[cfg(feature = "zstd-compression")]
    compressed_buf: Vec<u8>,
}

impl BlobCompressor {
    pub(crate) fn new(compression_level: Option<i32>) -> io::Result<Self> {
        #[cfg(not(feature = "zstd-compression"))]
        let _ = compression_level;
        Ok(Self {
            #[cfg(feature = "zstd-compression")]
            zstd: zstd::bulk::Compressor::new(
                compression_level.unwrap_or(zstd::DEFAULT_COMPRESSION_LEVEL),
            )?,
            #[cfg(feature = "zstd-compression")]
            compressed_buf: Vec::new(),
        })
    }

    /// Writes `data` prefixed with a 1-byte codec and length, ZSTD-compressing when enabled and
    /// smaller than uncompressed.
    pub(crate) fn write_blob(&mut self, data: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        #[cfg(feature = "zstd-compression")]
        {
            if data.len() >= 16 {
                self.compressed_buf.clear();
                self.compressed_buf
                    .reserve(zstd::zstd_safe::compress_bound(data.len()));
                self.zstd
                    .compress_to_buffer(data, &mut self.compressed_buf)?;
                if self.compressed_buf.len() < data.len() {
                    out.push(BLOB_ZSTD);
                    VInt(data.len() as u64).serialize(out).unwrap();
                    write_bytes_with_len(&self.compressed_buf, out);
                    return Ok(());
                }
            }
        }

        out.push(BLOB_UNCOMPRESSED);
        write_bytes_with_len(data, out);
        Ok(())
    }

    /// Encodes `values` by splitting into 4 byte lanes and ZSTD-compressing each non-zero lane.
    /// All-zero lanes emit `LANE_ALL_ZERO` with no payload.
    pub(crate) fn write_u32_lanes(
        &mut self,
        values: &[u32],
        lane_buf: &mut Vec<u8>,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        VInt(values.len() as u64).serialize(out).unwrap();
        if values.is_empty() {
            return Ok(());
        }

        let mut or_all = 0u32;
        for &val in values {
            or_all |= val;
        }

        for shift in [0u32, 8, 16, 24] {
            if ((or_all >> shift) & 0xff) == 0 {
                out.push(LANE_ALL_ZERO);
                continue;
            }
            lane_buf.clear();
            lane_buf.reserve(values.len());
            for &val in values {
                lane_buf.push((val >> shift) as u8);
            }
            self.write_blob(lane_buf, out)?;
        }
        Ok(())
    }
}

/// Decompresses blobs and 4-lane `u32` arrays using a single reused ZSTD decompressor context.
pub(crate) struct BlobDecompressor {
    #[cfg(feature = "zstd-compression")]
    zstd: zstd::bulk::Decompressor<'static>,
}

impl BlobDecompressor {
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            #[cfg(feature = "zstd-compression")]
            zstd: zstd::bulk::Decompressor::new()?,
        })
    }

    /// Reads a blob written by [`BlobCompressor::write_blob`].
    pub(crate) fn read_blob(&mut self, input: &mut &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        let codec = u8::deserialize(input)?;
        match codec {
            BLOB_UNCOMPRESSED => {
                let len = VInt::deserialize(input)?.0 as usize;
                if input.len() < len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated blob in DictEncoded block",
                    ));
                }
                out.clear();
                out.extend_from_slice(&input[..len]);
                *input = &input[len..];
                Ok(())
            }
            BLOB_ZSTD => {
                let uncompressed_len = VInt::deserialize(input)?.0 as usize;
                let compressed_len = VInt::deserialize(input)?.0 as usize;
                if input.len() < compressed_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated ZSTD blob in DictEncoded block",
                    ));
                }
                let payload = &input[..compressed_len];
                *input = &input[compressed_len..];
                #[cfg(feature = "zstd-compression")]
                {
                    out.clear();
                    out.reserve(uncompressed_len);
                    let written = self.zstd.decompress_to_buffer(payload, out)?;
                    if written != uncompressed_len {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "decompressed length mismatch in DictEncoded block",
                        ));
                    }
                    Ok(())
                }
                #[cfg(not(feature = "zstd-compression"))]
                {
                    let _ = (uncompressed_len, payload, out);
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "zstd-compression feature is required to read ZSTD-compressed DictEncoded \
                         blocks",
                    ))
                }
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid blob codec {other} in DictEncoded block"),
            )),
        }
    }

    /// Decodes a `Vec<u32>` encoded by [`BlobCompressor::write_u32_lanes`].
    pub(crate) fn read_u32_lanes(
        &mut self,
        input: &mut &[u8],
        lane_buf: &mut Vec<u8>,
    ) -> io::Result<Vec<u32>> {
        let count = VInt::deserialize(input)?.0 as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut values = vec![0u32; count];
        for shift in [0u32, 8, 16, 24] {
            if input.first() == Some(&LANE_ALL_ZERO) {
                *input = &input[1..];
                continue;
            }
            self.read_blob(input, lane_buf)?;
            if lane_buf.len() != count {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "lane length mismatch in DictEncoded u32 lanes",
                ));
            }
            for (dst, &byte) in values.iter_mut().zip(lane_buf.iter()) {
                *dst |= (byte as u32) << shift;
            }
        }
        Ok(values)
    }
}

#[inline]
pub(crate) fn write_bytes_with_len(bytes: &[u8], out: &mut Vec<u8>) {
    VInt(bytes.len() as u64).serialize(out).unwrap();
    out.extend_from_slice(bytes);
}

#[inline]
pub(crate) fn zigzag_encode(delta: i32) -> u32 {
    ((delta << 1) ^ (delta >> 31)) as u32
}

#[inline]
pub(crate) fn zigzag_decode(encoded: u32) -> i32 {
    ((encoded >> 1) as i32) ^ -((encoded & 1) as i32)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::*;
    use crate::directory::{Directory, RamDirectory};
    use crate::schema::document::{Document, PathItem, ReferenceValue, ReferenceValueLeaf};
    use crate::schema::{
        Field, OwnedValue, Schema, TantivyDocument, Value, INDEXED, STORED, STRING, TEXT,
    };
    use crate::store::{Compressor, DocStoreVersion, StoreReader, StoreWriter};
    use crate::{Index, IndexSettings, Term};

    fn stored_json(doc: &TantivyDocument, schema: &Schema) -> String {
        let mut stored = TantivyDocument::default();
        for (field, val) in doc.iter_fields_and_values() {
            if !schema.get_field_entry(field).is_stored() {
                continue;
            }
            if let ReferenceValue::Leaf(ReferenceValueLeaf::PreTokStr(pt)) = val.as_value() {
                stored.add_text(field, &pt.text);
            } else {
                stored.add_field_value(field, val);
            }
        }
        stored.to_json(schema)
    }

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
                assert_eq!(
                    actual.to_json(schema),
                    stored_json(expected, schema),
                    "mismatch at doc_id={doc_id} (dedicated_thread={dedicated_thread})"
                );
            }

            let iter_docs: Vec<TantivyDocument> =
                reader.iter(None).collect::<crate::Result<_>>().unwrap();
            assert_eq!(iter_docs.len(), docs.len());
            for (doc_id, (actual, expected)) in iter_docs.iter().zip(docs.iter()).enumerate() {
                assert_eq!(
                    actual.to_json(schema),
                    stored_json(expected, schema),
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

        // Small block size forces multiple blocks and triggers deduplication cutoff.
        roundtrip_docs(&docs, &schema, 4_096);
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
    fn test_dict_encoded_stored_paths() {
        let mut builder = Schema::builder();
        let f_service = builder.add_text_field("service", STRING | STORED);
        let f_body = builder.add_text_field("body", TEXT | STORED);
        let f_extra = builder.add_text_field("extra", STRING | STORED);
        let f_dyn = builder.add_json_field("_dynamic", STORED);
        let f_empty = builder.add_json_field("empty_json", STORED);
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
            make_path(&["empty_json"]),        // 5
        ];

        enum TestItem {
            Str(String),
            EmptyObj,
            Array(Vec<String>),
        }

        struct StoredPathDoc {
            paths: Vec<Vec<u8>>,
            fields: Vec<(Field, OwnedValue)>,
            items: Vec<(u32, TestItem)>,
            fallback_after: Option<usize>,
        }

        impl Document for StoredPathDoc {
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

            fn for_each_stored_path<'a>(
                &'a self,
                _schema: &Schema,
                emit: &mut impl FnMut(u32, PathItem<'a>),
            ) -> bool {
                for (idx, (path_id, item)) in self.items.iter().enumerate() {
                    if self.fallback_after == Some(idx) {
                        return false;
                    }
                    match item {
                        TestItem::Str(s) => {
                            emit(*path_id, PathItem::Leaf(ReferenceValueLeaf::Str(s)))
                        }
                        TestItem::EmptyObj => emit(*path_id, PathItem::EmptyObject),
                        TestItem::Array(elems) => {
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
        // 150 docs crossing DEDUP_CHECK_MIN_UNIQUE (64) on `body`, exercising shape
        // transitions, empty/single/multi arrays, empty objects, multi-value fields, and fallback.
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
            let mut items = vec![(0, TestItem::Str(service)), (1, TestItem::Str(body))];
            let mut fallback_after = None;

            match i {
                // Shorter shape (no `_dynamic`).
                10 | 80 => {}
                // Longer shape (adds `extra` and root `empty_json`).
                11 | 81 => {
                    exp.add_text(f_extra, "ex");
                    fields.push((f_extra, OwnedValue::Str("ex".into())));
                    items.push((2, TestItem::Str("ex".into())));
                    let dyn_val = OwnedValue::from(json!({ "scope": {} }));
                    let empty_val = OwnedValue::from(json!({}));
                    exp.add_field_value(f_dyn, &dyn_val);
                    exp.add_field_value(f_empty, &empty_val);
                    fields.push((f_dyn, dyn_val));
                    fields.push((f_empty, empty_val));
                    items.push((3, TestItem::EmptyObj));
                    items.push((5, TestItem::EmptyObj));
                }
                // Multi-value duplicate column on `extra`.
                12 | 82 => {
                    exp.add_text(f_extra, "a");
                    exp.add_text(f_extra, "b");
                    fields.push((f_extra, OwnedValue::Str("a".into())));
                    fields.push((f_extra, OwnedValue::Str("b".into())));
                    items.push((2, TestItem::Str("a".into())));
                    items.push((2, TestItem::Str("b".into())));
                }
                // Empty, single-element, and multi-element arrays.
                13 | 15 | 16 | 83 => {
                    let tags: Vec<String> = match i {
                        15 => vec![],
                        16 => vec!["solo".into()],
                        _ => vec!["t1".into(), "t2".into()],
                    };
                    let dyn_val = OwnedValue::from(json!({ "scope": {}, "tags": tags }));
                    exp.add_field_value(f_dyn, &dyn_val);
                    fields.push((f_dyn, dyn_val));
                    items.push((3, TestItem::EmptyObj));
                    items.push((4, TestItem::Array(tags)));
                }
                // Mid-doc fallback after emitting columns 0 and 1.
                14 | 84 => {
                    let dyn_val = OwnedValue::from(json!({ "scope": {} }));
                    exp.add_field_value(f_dyn, &dyn_val);
                    fields.push((f_dyn, dyn_val));
                    items.push((3, TestItem::EmptyObj));
                    fallback_after = Some(2);
                }
                _ => {
                    let dyn_val = OwnedValue::from(json!({ "scope": {} }));
                    exp.add_field_value(f_dyn, &dyn_val);
                    fields.push((f_dyn, dyn_val));
                    items.push((3, TestItem::EmptyObj));
                }
            }
            docs.push(StoredPathDoc {
                paths: paths.clone(),
                fields,
                items,
                fallback_after,
            });
            expected.push(exp);
        }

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
        assert_eq!(store.doc_store_version(), DocStoreVersion::DictEncoded);
        for (doc_id, exp) in expected.iter().enumerate() {
            let actual: TantivyDocument = store.get(doc_id as u32).unwrap();
            assert_eq!(
                actual.to_json(&schema),
                exp.to_json(&schema),
                "doc_id={doc_id}"
            );
        }
    }

    #[test]
    fn test_dict_encoded_all_value_types() {
        use std::net::Ipv6Addr;

        use crate::schema::Facet;
        use crate::tokenizer::PreTokenizedString;
        use crate::DateTime;

        let mut builder = Schema::builder();
        let f_text = builder.add_text_field("text", STORED);
        let f_u64 = builder.add_u64_field("u64", STORED);
        let f_i64 = builder.add_i64_field("i64", STORED);
        let f_f64 = builder.add_f64_field("f64", STORED);
        let f_bool = builder.add_bool_field("bool", STORED);
        let f_date = builder.add_date_field("date", STORED);
        let f_bytes = builder.add_bytes_field("bytes", STORED);
        let f_ip = builder.add_ip_addr_field("ip", STORED);
        let f_facet = builder.add_facet_field("facet", STORED);
        let f_json = builder.add_json_field("json", STORED);
        let schema = builder.build();

        let mut docs = Vec::new();
        for i in 0..8u64 {
            let mut doc = TantivyDocument::default();
            doc.add_pre_tokenized_text(
                f_text,
                PreTokenizedString {
                    text: format!("pretok-{}", i % 3),
                    tokens: Vec::new(),
                },
            );
            doc.add_u64(f_u64, i * 10);
            doc.add_i64(f_i64, -(i as i64) * 7);
            doc.add_f64(f_f64, (i as f64) * 0.25);
            doc.add_bool(f_bool, i % 2 == 0);
            doc.add_date(
                f_date,
                DateTime::from_timestamp_secs(1_700_000_000 + i as i64),
            );
            doc.add_bytes(f_bytes, &[0u8, i as u8, 255u8]);
            doc.add_ip_addr(f_ip, Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, i as u16));
            doc.add_facet(f_facet, Facet::from(&format!("/cat/sub{}", i % 2)));
            doc.add_field_value(
                f_json,
                &OwnedValue::from(json!({
                    "null_val": null,
                    "nested": [{"k": i}, []],
                })),
            );
            docs.push(doc);
        }

        roundtrip_docs(&docs, &schema, 256);
    }
}
