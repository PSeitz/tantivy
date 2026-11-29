use std::io;

use common::BinarySerializable;

use super::compressors::Compressor;
use super::dict_encoded::DictEncodedBlockBuilder;
use super::{DocStoreVersion, StoreReader, DOC_STORE_VERSION};
use crate::directory::WritePtr;
use crate::schema::document::{BinaryDocumentSerializer, Document};
use crate::schema::Schema;
use crate::store::store_compressor::BlockCompressor;
use crate::DocId;

/// Write tantivy's [`Store`](./index.html)
///
/// Contrary to the other components of `tantivy`,
/// the store is written to disc as document as being added,
/// as opposed to when the segment is getting finalized.
///
/// The skip list index on the other hand, is built in memory.
pub struct StoreWriter {
    compressor: Compressor,
    doc_store_version: DocStoreVersion,
    block_size: usize,
    num_docs_in_current_block: DocId,
    current_block: Vec<u8>,
    doc_pos: Vec<u32>,
    dict_block: Option<DictEncodedBlockBuilder>,
    block_compressor: BlockCompressor,
}

impl StoreWriter {
    /// Create a store writer using the default [`DocStoreVersion::V2`] format.
    ///
    /// The store writer will writes blocks on disc as
    /// document are added.
    pub fn new(
        writer: WritePtr,
        compressor: Compressor,
        block_size: usize,
        dedicated_thread: bool,
    ) -> io::Result<StoreWriter> {
        Self::new_with_version(
            writer,
            compressor,
            block_size,
            dedicated_thread,
            DOC_STORE_VERSION,
        )
    }

    /// Create a store writer with an explicit [`DocStoreVersion`].
    pub fn new_with_version(
        writer: WritePtr,
        compressor: Compressor,
        block_size: usize,
        dedicated_thread: bool,
        doc_store_version: DocStoreVersion,
    ) -> io::Result<StoreWriter> {
        let block_compressor = BlockCompressor::new_with_version(
            compressor,
            writer,
            dedicated_thread,
            doc_store_version,
        )?;
        let dict_block = if doc_store_version == DocStoreVersion::DictEncoded {
            Some(DictEncodedBlockBuilder::default())
        } else {
            None
        };
        Ok(StoreWriter {
            compressor,
            doc_store_version,
            block_size,
            num_docs_in_current_block: 0,
            doc_pos: Vec::new(),
            current_block: Vec::new(),
            dict_block,
            block_compressor,
        })
    }

    pub(crate) fn compressor(&self) -> Compressor {
        self.compressor
    }

    pub(crate) fn doc_store_version(&self) -> DocStoreVersion {
        self.doc_store_version
    }

    /// The memory used (inclusive childs)
    pub fn mem_usage(&self) -> usize {
        if let Some(dict_block) = &self.dict_block {
            dict_block.mem_usage()
        } else {
            self.current_block.capacity() + self.doc_pos.capacity() * std::mem::size_of::<u32>()
        }
    }

    /// Checks if the current block is full, and if so, compresses and flushes it.
    fn check_flush_block(&mut self) -> io::Result<()> {
        if let Some(dict_block) = &self.dict_block {
            if dict_block.approx_uncompressed_bytes() >= self.block_size {
                self.send_current_block_to_compressor()?;
            }
            return Ok(());
        }
        // this does not count the VInt storing the index length itself, but it is negligible in
        // front of everything else.
        let index_len = self.doc_pos.len() * std::mem::size_of::<usize>();
        if self.current_block.len() + index_len > self.block_size {
            self.send_current_block_to_compressor()?;
        }
        Ok(())
    }

    /// Flushes current uncompressed block and sends to compressor.
    fn send_current_block_to_compressor(&mut self) -> io::Result<()> {
        if let Some(dict_block) = &mut self.dict_block {
            if dict_block.is_empty() {
                return Ok(());
            }
            let raw_block = dict_block.take_raw_block();
            self.block_compressor
                .compress_dict_block_and_write(raw_block)?;
            return Ok(());
        }
        // We don't do anything if the current block is empty to begin with.
        if self.current_block.is_empty() {
            return Ok(());
        }

        let size_of_u32 = std::mem::size_of::<u32>();
        self.current_block
            .reserve((self.doc_pos.len() + 1) * size_of_u32);

        for pos in self.doc_pos.iter() {
            pos.serialize(&mut self.current_block)?;
        }
        (self.doc_pos.len() as u32).serialize(&mut self.current_block)?;

        self.block_compressor
            .compress_block_and_write(&self.current_block, self.num_docs_in_current_block)?;
        self.doc_pos.clear();
        self.current_block.clear();
        self.num_docs_in_current_block = 0;
        Ok(())
    }

    /// Store a new document.
    ///
    /// The document id is implicitly the current number
    /// of documents.
    pub fn store<D: Document>(&mut self, document: &D, schema: &Schema) -> io::Result<()> {
        if let Some(dict_block) = &mut self.dict_block {
            dict_block.add_document(document, schema)?;
            self.check_flush_block()?;
            return Ok(());
        }
        self.doc_pos.push(self.current_block.len() as u32);

        let mut serializer = BinaryDocumentSerializer::new(&mut self.current_block, schema);
        serializer.serialize_doc(document)?;

        self.num_docs_in_current_block += 1;
        self.check_flush_block()?;
        Ok(())
    }

    /// Store bytes of a serialized document.
    ///
    /// The document id is implicitly the current number
    /// of documents.
    pub fn store_bytes(&mut self, serialized_document: &[u8]) -> io::Result<()> {
        if self.dict_block.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "store_bytes is not supported for DocStoreVersion::DictEncoded; use store()",
            ));
        }
        self.doc_pos.push(self.current_block.len() as u32);
        self.current_block.extend_from_slice(serialized_document);
        self.num_docs_in_current_block += 1;
        self.check_flush_block()?;
        Ok(())
    }

    /// Stacks a store reader on top of the documents written so far.
    /// This method is an optimization compared to iterating over the documents
    /// in the store and adding them one by one, as the store's data will
    /// not be decompressed and then recompressed.
    pub fn stack(&mut self, store_reader: StoreReader) -> io::Result<()> {
        // We flush the current block first before stacking
        self.send_current_block_to_compressor()?;
        self.block_compressor.stack_reader(store_reader)?;
        Ok(())
    }

    /// Finalized the store writer.
    ///
    /// Compress the last unfinished block if any,
    /// and serializes the skip list index on disc.
    pub fn close(mut self) -> io::Result<()> {
        self.send_current_block_to_compressor()?;
        self.block_compressor.close()?;
        Ok(())
    }
}
