use std::clone::Clone;
use std::sync::Arc;

use regex_syntax::hir::{Class, Hir, HirKind};
use tantivy_fst::Regex;

use crate::error::TantivyError;
use crate::query::{AutomatonWeight, EnableScoring, Query, Weight};
use crate::schema::Field;

/// Extracts byte runs that every string matching `regex_pattern` must contain
/// (case-insensitively for ASCII letters), suitable for SSTable trigram block filtering.
///
/// Only runs of at least 3 bytes are returned. Returns an empty `Vec` when `regex_pattern`
/// cannot be parsed or has no required substring of length at least 3.
pub fn extract_required_substrings(regex_pattern: &str) -> Vec<Vec<u8>> {
    let Ok(hir) = regex_syntax::Parser::new().parse(regex_pattern) else {
        return Vec::new();
    };
    let mut substrings = Vec::new();
    let mut current = Vec::new();
    collect_required_substrings(&hir, &mut current, &mut substrings);
    flush_run(&mut current, &mut substrings);
    substrings
}

fn flush_run(current: &mut Vec<u8>, substrings: &mut Vec<Vec<u8>>) {
    if current.len() >= 3 {
        substrings.push(std::mem::take(current));
    } else {
        current.clear();
    }
}

fn single_ascii_folded_byte(cls: &Class) -> Option<u8> {
    let mut single = None;
    let mut check = |start: u32, end: u32| -> Option<()> {
        if start != end || start > 0x7f {
            return None;
        }
        let lower = (start as u8).to_ascii_lowercase();
        match single {
            Some(prev) if prev != lower => None,
            _ => {
                single = Some(lower);
                Some(())
            }
        }
    };
    match cls {
        Class::Unicode(u) => u.iter().try_for_each(|r| check(r.start() as u32, r.end() as u32))?,
        Class::Bytes(b) => b.iter().try_for_each(|r| check(r.start() as u32, r.end() as u32))?,
    }
    single
}

fn collect_required_substrings(hir: &Hir, current: &mut Vec<u8>, substrings: &mut Vec<Vec<u8>>) {
    match hir.kind() {
        HirKind::Empty => {}
        HirKind::Literal(lit) => current.extend_from_slice(&lit.0),
        HirKind::Class(cls) => match single_ascii_folded_byte(cls) {
            Some(byte) => current.push(byte),
            None => flush_run(current, substrings),
        },
        HirKind::Capture(cap) => collect_required_substrings(&cap.sub, current, substrings),
        HirKind::Concat(subs) => subs
            .iter()
            .for_each(|sub| collect_required_substrings(sub, current, substrings)),
        HirKind::Repetition(rep) if rep.min == 1 && rep.max == Some(1) => {
            collect_required_substrings(&rep.sub, current, substrings);
        }
        HirKind::Repetition(rep) if rep.min > 0 => {
            flush_run(current, substrings);
            collect_required_substrings(&rep.sub, current, substrings);
            flush_run(current, substrings);
        }
        HirKind::Repetition(_) | HirKind::Look(_) | HirKind::Alternation(_) => {
            flush_run(current, substrings);
        }
    }
}

/// A Regex Query matches all of the documents
/// containing a specific term that matches
/// a regex pattern.
///
/// Wildcard queries (e.g. ho*se) can be achieved
/// by converting them to their regex counterparts.
///
/// ```rust
/// use tantivy::collector::Count;
/// use tantivy::query::RegexQuery;
/// use tantivy::schema::{Schema, TEXT};
/// use tantivy::{doc, Index, IndexWriter, Term};
///
/// # fn test() -> tantivy::Result<()> {
/// let mut schema_builder = Schema::builder();
/// let title = schema_builder.add_text_field("title", TEXT);
/// let schema = schema_builder.build();
/// let index = Index::create_in_ram(schema);
/// {
///     let mut index_writer: IndexWriter = index.writer(15_000_000)?;
///     index_writer.add_document(doc!(
///         title => "The Name of the Wind",
///     ))?;
///     index_writer.add_document(doc!(
///         title => "The Diary of Muadib",
///     ))?;
///     index_writer.add_document(doc!(
///         title => "A Dairy Cow",
///     ))?;
///     index_writer.add_document(doc!(
///         title => "The Diary of a Young Girl",
///     ))?;
///     index_writer.commit()?;
/// }
///
/// let reader = index.reader()?;
/// let searcher = reader.searcher();
///
/// let term = Term::from_field_text(title, "Diary");
/// let query = RegexQuery::from_pattern("d[ai]{2}ry", title)?;
/// let count = searcher.search(&query, &Count)?;
/// assert_eq!(count, 3);
/// Ok(())
/// # }
/// # assert!(test().is_ok());
/// ```
#[derive(Debug, Clone)]
pub struct RegexQuery {
    regex: Arc<Regex>,
    field: Field,
    required_substrings: Vec<Vec<u8>>,
}

impl RegexQuery {
    /// Creates a new RegexQuery from a given pattern
    pub fn from_pattern(regex_pattern: &str, field: Field) -> crate::Result<Self> {
        let regex = Regex::new(regex_pattern)
            .map_err(|err| TantivyError::InvalidArgument(format!("RegexQueryError: {err}")))?;
        Ok(RegexQuery {
            regex: Arc::new(regex),
            field,
            required_substrings: extract_required_substrings(regex_pattern),
        })
    }

    /// Creates a new RegexQuery from a fully built Regex
    pub fn from_regex<T: Into<Arc<Regex>>>(regex: T, field: Field) -> Self {
        RegexQuery {
            regex: regex.into(),
            field,
            required_substrings: Vec::new(),
        }
    }

    fn specialized_weight(&self) -> AutomatonWeight<Regex> {
        AutomatonWeight::new(self.field, self.regex.clone())
            .with_required_substrings(self.required_substrings.clone())
    }
}

impl Query for RegexQuery {
    fn weight(&self, _enabled_scoring: EnableScoring<'_>) -> crate::Result<Box<dyn Weight>> {
        Ok(Box::new(self.specialized_weight()))
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use tantivy_fst::Regex;

    use super::RegexQuery;
    use crate::collector::TopDocs;
    use crate::schema::{Field, Schema, TEXT};
    use crate::{assert_nearly_equals, Index, IndexReader, IndexWriter};

    fn build_test_index() -> crate::Result<(IndexReader, Field)> {
        let mut schema_builder = Schema::builder();
        let country_field = schema_builder.add_text_field("country", TEXT);
        let schema = schema_builder.build();
        let index = Index::create_in_ram(schema);
        {
            let mut index_writer: IndexWriter = index.writer_for_tests().unwrap();
            index_writer.add_document(doc!(
                country_field => "japan",
            ))?;
            index_writer.add_document(doc!(
                country_field => "korea",
            ))?;
            index_writer.commit()?;
        }
        let reader = index.reader()?;

        Ok((reader, country_field))
    }

    fn verify_regex_query(
        query_matching_one: RegexQuery,
        query_matching_zero: RegexQuery,
        reader: IndexReader,
    ) {
        let searcher = reader.searcher();
        {
            let scored_docs = searcher
                .search(
                    &query_matching_one,
                    &TopDocs::with_limit(2).order_by_score(),
                )
                .unwrap();
            assert_eq!(scored_docs.len(), 1, "Expected only 1 document");
            let (score, _) = scored_docs[0];
            assert_nearly_equals!(1.0, score);
        }
        let top_docs = searcher
            .search(
                &query_matching_zero,
                &TopDocs::with_limit(2).order_by_score(),
            )
            .unwrap();
        assert!(top_docs.is_empty(), "Expected ZERO document");
    }

    #[test]
    pub fn test_regex_query() -> crate::Result<()> {
        let (reader, field) = build_test_index()?;

        let matching_one = RegexQuery::from_pattern("jap[ao]n", field)?;
        let matching_zero = RegexQuery::from_pattern("jap[A-Z]n", field)?;
        verify_regex_query(matching_one, matching_zero, reader);
        Ok(())
    }

    #[test]
    pub fn test_construct_from_regex() -> crate::Result<()> {
        let (reader, field) = build_test_index()?;

        let matching_one = RegexQuery::from_regex(Regex::new("jap[ao]n").unwrap(), field);
        let matching_zero = RegexQuery::from_regex(Regex::new("jap[A-Z]n").unwrap(), field);

        verify_regex_query(matching_one, matching_zero, reader);
        Ok(())
    }

    #[test]
    pub fn test_construct_from_reused_regex() -> crate::Result<()> {
        let r1 = Arc::new(Regex::new("jap[ao]n").unwrap());
        let r2 = Arc::new(Regex::new("jap[A-Z]n").unwrap());

        let (reader, field) = build_test_index()?;

        let matching_one = RegexQuery::from_regex(r1.clone(), field);
        let matching_zero = RegexQuery::from_regex(r2.clone(), field);

        verify_regex_query(matching_one, matching_zero, reader.clone());

        let matching_one = RegexQuery::from_regex(r1, field);
        let matching_zero = RegexQuery::from_regex(r2, field);

        verify_regex_query(matching_one, matching_zero, reader);
        Ok(())
    }

    #[test]
    pub fn test_pattern_error() {
        let (_reader, field) = build_test_index().unwrap();

        match RegexQuery::from_pattern(r"(foo", field) {
            Err(crate::TantivyError::InvalidArgument(msg)) => {
                assert!(msg.contains("error: unclosed group"))
            }
            res => panic!("unexpected result: {res:?}"),
        }
    }

    #[test]
    fn test_extract_required_substrings() {
        let cases: &[(&str, &[&[u8]])] = &[
            (".*datadog.*", &[b"datadog"]),
            (".*error.*timeout.*", &[b"error", b"timeout"]),
            // Unicode (?i) splits at 's' because 's' also matches U+017F (long s).
            ("(?i).*ECONNREFUSED.*", &[b"econnrefu"]),
            (".*(?i-u:service).*", &[b"service"]),
            (".*(data)dog.*", &[b"datadog"]),
            ("jap[ao]n", &[b"jap"]),
            ("[dD][aA][tT]", &[b"dat"]),
            (".*(err|warn).*timeout.*", &[b"timeout"]),
            (".*(timeout)+.*", &[b"timeout"]),
            ("foo|bar", &[]),
            ("(timeout)?", &[]),
            (".*ab.*", &[]),
            ("(foo", &[]),
        ];
        for &(pattern, expected) in cases {
            let expected: Vec<Vec<u8>> = expected.iter().map(|s| s.to_vec()).collect();
            assert_eq!(super::extract_required_substrings(pattern), expected, "{pattern}");
        }
    }

    #[cfg(feature = "quickwit")]
    #[test]
    fn test_trigram_pruning_regex_phrase_and_async_paths() -> crate::Result<()> {
        use super::extract_required_substrings;
        use crate::collector::Count;
        use crate::query::RegexPhraseQuery;
        use crate::schema::{
            IndexRecordOption, SSTableTrigramIndexOptions, TextFieldIndexing, TextOptions,
        };

        let trigram_opts = SSTableTrigramIndexOptions {
            max_size_percent: 100,
            max_occurrence_percent: 25,
        };
        let mut schema_builder = Schema::builder();
        let msg = schema_builder.add_text_field(
            "msg",
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_index_option(IndexRecordOption::WithFreqsAndPositions)
                    .set_sstable_trigram_index(trigram_opts),
            ),
        );
        let raw = schema_builder.add_text_field(
            "raw",
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer("raw")
                    .set_sstable_trigram_index(trigram_opts),
            ),
        );
        let index = Index::create_in_ram(schema_builder.build());
        let mut writer: IndexWriter = index.writer_for_tests()?;

        // Populate enough distinct tokens so the SSTable spans many blocks.
        for doc_idx in 0..20usize {
            let mut body: String = (0..300)
                .map(|tok| format!(" t{tok:03}d{doc_idx:02}filler"))
                .collect();
            if doc_idx == 2 {
                body.push_str(" prefixdatadogsuffix timeouterr");
            } else if doc_idx == 7 {
                body.push_str(" errmidtimeout");
            }
            let raw_val = match doc_idx {
                3 => "prefix_ECONNREFUSED_suffix".to_string(),
                5 => "prefix_\u{017f}ervice_suffix".to_string(),
                _ => format!("RAW_{doc_idx:04}_FILLER_VALUE"),
            };
            writer.add_document(doc!(msg => body, raw => raw_val))?;
        }
        writer.commit()?;

        let searcher = index.reader()?.searcher();
        for (field, pattern, expected) in [
            (msg, ".*datadog.*", 1),
            (msg, ".*err.*timeout.*", 1),
            (raw, "(?i).*ECONNREFUSED.*", 1),
            (raw, "(?i).*service.*", 1),
            (msg, ".*zzzzzz.*", 0),
        ] {
            assert_eq!(
                searcher.search(&RegexQuery::from_pattern(pattern, field)?, &Count)?,
                expected,
                "{pattern}"
            );
        }

        let phrase = RegexPhraseQuery::new(msg, vec![".*datadog.*".into(), ".*timeout.*".into()]);
        assert_eq!(searcher.search(&phrase, &Count)?, 1);

        #[derive(Clone)]
        struct SharedRegex(Arc<Regex>);
        impl tantivy_fst::Automaton for SharedRegex {
            type State = <Regex as tantivy_fst::Automaton>::State;
            fn start(&self) -> Self::State { self.0.start() }
            fn is_match(&self, state: &Self::State) -> bool { self.0.is_match(state) }
            fn can_match(&self, state: &Self::State) -> bool { self.0.can_match(state) }
            fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
                self.0.accept(state, byte)
            }
        }

        let seg_reader = searcher.segment_reader(0);
        let inv_idx = seg_reader.inverted_index(msg)?;
        let executor =
            |task: Box<dyn FnOnce() -> std::io::Result<()> + Send>| async move { task() };
        let bitset_executor = crate::Executor::single_thread();

        for (pattern, expect_match) in [
            (".*datadog.*", true),
            (".*err.*timeout.*", true),
            (".*zzzzzz.*", false),
        ] {
            let substrings = extract_required_substrings(pattern);
            let shared = SharedRegex(Arc::new(Regex::new(pattern).unwrap()));
            let found = futures::executor::block_on(
                inv_idx.warm_postings_automaton_with_substrings(
                    shared.clone(),
                    &substrings,
                    &executor,
                ),
            )?;
            assert_eq!(found, expect_match, "{pattern}");

            let expected = futures::executor::block_on(inv_idx.create_bitset_for_automaton(
                shared.clone(),
                seg_reader.max_doc(),
                &bitset_executor,
            ))?;
            let pruned = futures::executor::block_on(
                inv_idx.create_bitset_for_automaton_with_substrings(
                    shared,
                    &substrings,
                    seg_reader.max_doc(),
                    &bitset_executor,
                ),
            )?;
            itertools::assert_equal(
                (0..seg_reader.max_doc()).filter(|&d| pruned.contains(d)),
                (0..seg_reader.max_doc()).filter(|&d| expected.contains(d)),
            );
        }

        let datadog_candidates = futures::executor::block_on(
            inv_idx
                .terms()
                .trigram_candidate_block_ids_async(&extract_required_substrings(".*datadog.*")),
        )?;
        assert_eq!(datadog_candidates.as_deref().map(<[u32]>::len), Some(1));
        Ok(())
    }
}
