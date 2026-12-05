use crate::DocId;

/// Counts how many distinct documents in the current segment contain each trigram.
#[cfg(feature = "quickwit")]
pub(crate) struct TrigramDocCounter {
    last_doc_and_count: Vec<(u32, u32)>,
}

#[cfg(feature = "quickwit")]
impl TrigramDocCounter {
    pub(crate) fn new() -> Self {
        Self {
            last_doc_and_count: vec![(u32::MAX, 0); sstable::NUM_TRIGRAMS],
        }
    }

    #[inline]
    pub(crate) fn record_token(&mut self, doc_id: DocId, token: &[u8]) {
        for window in token.windows(3) {
            if let Some(trigram_id) = sstable::trigram_to_id([window[0], window[1], window[2]]) {
                let (last_doc_id, count) = &mut self.last_doc_and_count[trigram_id as usize];
                if *last_doc_id != doc_id {
                    *last_doc_id = doc_id;
                    *count += 1;
                }
            }
        }
    }

    pub(crate) fn counts(&self) -> Option<Vec<u32>> {
        Some(
            self.last_doc_and_count
                .iter()
                .map(|&(_, count)| count)
                .collect(),
        )
    }

    pub(crate) fn mem_usage(&self) -> usize {
        self.last_doc_and_count.capacity() * std::mem::size_of::<(u32, u32)>()
    }
}

/// No-op counter used when the SSTable term dictionary feature is disabled.
#[cfg(not(feature = "quickwit"))]
pub(crate) struct TrigramDocCounter;

#[cfg(not(feature = "quickwit"))]
impl TrigramDocCounter {
    pub(crate) fn new() -> Self {
        Self
    }

    #[inline]
    pub(crate) fn record_token(&mut self, _doc_id: DocId, _token: &[u8]) {}

    pub(crate) fn counts(&self) -> Option<Vec<u32>> {
        None
    }

    pub(crate) fn mem_usage(&self) -> usize {
        0
    }
}

#[cfg(all(test, feature = "quickwit"))]
mod tests {
    use tantivy_fst::automaton::Subsequence;

    use crate::indexer::NoMergePolicy;
    use crate::schema::{
        JsonObjectOptions, SSTableTrigramIndexOptions, Schema, TextFieldIndexing, TextOptions, TEXT,
    };
    use crate::{Index, IndexWriter};

    #[test]
    fn test_trigram_counts_dedup_json_and_segment_merge() -> crate::Result<()> {
        let trigram_opts = SSTableTrigramIndexOptions {
            max_size_percent: 100,
            max_occurrence_percent: 25,
        };
        let mut schema_builder = Schema::builder();
        let msg = schema_builder.add_text_field(
            "msg",
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default().set_sstable_trigram_index(trigram_opts),
            ),
        );
        let plain = schema_builder.add_text_field("plain", TEXT);
        let payload = schema_builder.add_json_field(
            "payload",
            JsonObjectOptions::default().set_indexing_options(
                TextFieldIndexing::default().set_sstable_trigram_index(trigram_opts),
            ),
        );
        let schema = schema_builder.build();
        let index = Index::create_in_ram(schema);
        let mut writer: IndexWriter = index.writer_for_tests()?;
        writer.set_merge_policy(Box::new(NoMergePolicy));

        // Segment 1: repeated trigram in one doc counts once; repeated JSON leaf counts once.
        writer.add_document(doc!(
            msg => "datadog datadog datadog",
            plain => "datadog",
            payload => serde_json::json!({ "a": "alpha", "b": "alpha" })
        ))?;
        writer.commit()?;

        // Segments 2..=6: small segments (too few blocks for max_occurrence_percent = 25) so
        // merging verifies counts are preserved from small segments and build an active trigram
        // block index on the larger merged segment.
        for seg_idx in 0..5usize {
            let mut filler = String::new();
            for term_idx in 0..1_000usize {
                filler.push_str(&format!(" t{term_idx:04}seg{seg_idx:02}fillerword"));
            }
            if seg_idx == 1 {
                filler.push_str(" datadog");
            }
            if seg_idx == 3 {
                filler.push_str(" gamma");
            }
            writer.add_document(doc!(
                msg => filler,
                plain => "other",
                payload => serde_json::json!({ "a": format!("seg{seg_idx}") })
            ))?;
            writer.commit()?;
        }

        let reader = index.reader()?;
        let seg_readers = reader.searcher().segment_readers().to_vec();
        assert_eq!(seg_readers.len(), 6);

        let dat_id = sstable::trigram_to_id(*b"dat").unwrap() as usize;
        let alp_id = sstable::trigram_to_id(*b"alp").unwrap() as usize;
        let gam_id = sstable::trigram_to_id(*b"gam").unwrap() as usize;

        // First segment: exact per-doc deduplicated counts, and plain field stays without counts.
        let first_seg = seg_readers
            .iter()
            .find(|r| {
                r.inverted_index(msg)
                    .unwrap()
                    .terms()
                    .get("datadog")
                    .unwrap()
                    .is_some()
                    && r.inverted_index(msg).unwrap().terms().num_terms() == 1
            })
            .expect("first segment");
        let first_msg_counts = first_seg
            .inverted_index(msg)?
            .terms()
            .trigram_counts()?
            .unwrap();
        assert_eq!(first_msg_counts[dat_id], 1);
        assert!(first_seg
            .inverted_index(plain)?
            .terms()
            .trigram_counts()?
            .is_none());
        let first_json_counts = first_seg
            .inverted_index(payload)?
            .terms()
            .trigram_counts()?
            .unwrap();
        assert_eq!(first_json_counts[alp_id], 1);

        // Merge all 6 segments into 1 segment.
        let segment_ids: Vec<_> = seg_readers.iter().map(|r| r.segment_id()).collect();
        writer.merge(&segment_ids).wait()?;
        reader.reload()?;

        let merged_readers = reader.searcher().segment_readers().to_vec();
        assert_eq!(merged_readers.len(), 1);
        let merged = &merged_readers[0];

        let merged_msg_index = merged.inverted_index(msg)?;
        let merged_msg_terms = merged_msg_index.terms();
        let merged_counts = merged_msg_terms.trigram_counts()?.unwrap();
        assert_eq!(merged_counts[dat_id], 2);
        assert_eq!(merged_counts[gam_id], 1);
        assert!(merged
            .inverted_index(plain)?
            .terms()
            .trigram_counts()?
            .is_none());

        let merged_json_counts = merged
            .inverted_index(payload)?
            .terms()
            .trigram_counts()?
            .unwrap();
        assert_eq!(merged_json_counts[alp_id], 1);

        // Filtered search on the merged segment matches unfiltered search and skips blocks.
        let collect_keys = |mut stream: crate::termdict::TermStreamer<'_, Subsequence<'_>>| {
            let mut keys = Vec::new();
            while stream.advance() {
                keys.push(stream.key().to_vec());
            }
            keys
        };
        for needle in ["datadog", "gamma", "seg02"] {
            let expected = collect_keys(
                merged_msg_terms
                    .search(Subsequence::new(needle))
                    .into_stream()?,
            );
            let filtered = collect_keys(
                merged_msg_terms
                    .search(Subsequence::new(needle))
                    .filter_blocks_by_substring(needle)
                    .into_stream()?,
            );
            assert_eq!(filtered, expected);
            assert!(!filtered.is_empty());
        }

        let mut filtered_range = merged_msg_terms
            .range()
            .filter_blocks_by_substring("datadog")
            .into_stream()?;
        let mut filtered_range_count = 0;
        while filtered_range.advance() {
            filtered_range_count += 1;
        }
        assert!(
            filtered_range_count < merged_msg_terms.num_terms() / 2,
            "merged segment trigram block index should skip blocks ({filtered_range_count} / {})",
            merged_msg_terms.num_terms()
        );

        Ok(())
    }
}
