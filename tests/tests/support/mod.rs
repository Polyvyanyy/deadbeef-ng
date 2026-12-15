//! In-memory files for the public decoder factory interfaces.

use ddb_plugin_api::Media;
use std::{
    io::{self, Cursor, Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

pub struct MemoryMedia {
    bytes: Cursor<Vec<u8>>,
    pub seeks: Arc<AtomicUsize>,
}

impl MemoryMedia {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Cursor::new(bytes),
            seeks: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Read for MemoryMedia {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.bytes.read(dst)
    }
}

impl Seek for MemoryMedia {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.seeks.fetch_add(1, Ordering::Relaxed);
        self.bytes.seek(position)
    }
}

impl Media for MemoryMedia {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.bytes.get_ref().len() as u64)
    }
}
