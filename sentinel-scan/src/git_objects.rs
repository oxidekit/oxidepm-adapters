//! Read Git objects through the repository's confined reader.

use std::cell::{Cell, OnceCell};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use flate2::read::ZlibDecoder;
use gix_hash::oid;
use gix_object::{Data, Kind};
use gix_pack::{data, index};

use crate::confine::Opener;
use crate::git::Metadata;

const MAX_METADATA_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DELTA_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct Budget<'a> {
    stopping: &'a AtomicBool,
    start: Instant,
    deadline: Duration,
    remaining: Cell<u64>,
    truncated: Cell<bool>,
}

impl<'a> Budget<'a> {
    pub fn new(deadline: Duration, bytes: u64, stopping: &'a AtomicBool) -> Self {
        Self {
            stopping,
            start: Instant::now(),
            deadline,
            remaining: Cell::new(bytes),
            truncated: Cell::new(false),
        }
    }

    pub fn check(&self) -> io::Result<()> {
        crate::check_running(self.stopping)?;
        if self.truncated.get() || self.start.elapsed() >= self.deadline {
            return self.stop();
        }
        Ok(())
    }

    pub fn charge(&self, size: u64) -> io::Result<()> {
        self.check()?;
        let Some(remaining) = self.remaining.get().checked_sub(size) else {
            return self.stop();
        };
        self.remaining.set(remaining);
        Ok(())
    }

    pub fn truncated(&self) -> bool {
        self.truncated.get()
    }

    fn stop(&self) -> io::Result<()> {
        self.truncated.set(true);
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "scan budget exhausted",
        ))
    }

    fn read_file(&self, mut file: File) -> io::Result<Vec<u8>> {
        let size = file.metadata()?.len();
        self.charge(size)?;
        let mut bytes = vec![0; size as usize];
        for chunk in bytes.chunks_mut(64 * 1024) {
            self.check()?;
            file.read_exact(chunk)?;
        }
        if file.read(&mut [0])? != 0 {
            return Err(invalid());
        }
        self.check()?;
        Ok(bytes)
    }
}

pub(crate) struct Objects<'a, 'repo, O> {
    metadata: &'a Metadata<'repo, O>,
    budget: &'a Budget<'a>,
    packs: OnceCell<Vec<Pack>>,
    tree_error: Cell<Option<io::ErrorKind>>,
}

struct Pack {
    path: PathBuf,
    index: index::File<Vec<u8>>,
    data: OnceCell<data::File<Vec<u8>>>,
}

pub(crate) enum Blob {
    Text(Vec<u8>),
    Skipped,
}

impl<'a, 'repo, O: Opener> Objects<'a, 'repo, O> {
    pub fn new(metadata: &'a Metadata<'repo, O>, budget: &'a Budget<'a>) -> Self {
        Self {
            metadata,
            budget,
            packs: OnceCell::new(),
            tree_error: Cell::new(None),
        }
    }

    pub fn get(
        &self,
        id: &oid,
        expected: Kind,
        limit: u64,
        bytes: &mut Vec<u8>,
    ) -> io::Result<bool> {
        self.budget.check()?;
        bytes.clear();
        let hex = id.to_hex().to_string();
        let (prefix, name) = hex.split_at(2);
        let path = Path::new(prefix).join(name);
        let found = match self.metadata.object_file(&path) {
            Ok(file) => self.loose(file, expected, limit, bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.packed(id, expected, limit, bytes)?
            }
            Err(error) => return Err(error),
        };
        self.budget.check()?;
        if found
            && gix_object::compute_hash(id.kind(), expected, bytes).map_err(|_| invalid())? != id
        {
            return Err(invalid());
        }
        Ok(found)
    }

    pub fn metadata_object(&self, id: &oid, kind: Kind, bytes: &mut Vec<u8>) -> io::Result<()> {
        if self.get(id, kind, MAX_METADATA_BYTES, bytes)? {
            Ok(())
        } else {
            Err(invalid())
        }
    }

    pub fn blob(&self, id: &oid, limit: u64) -> io::Result<Blob> {
        let mut bytes = Vec::new();
        if !self.get(id, Kind::Blob, limit, &mut bytes)?
            || bytes.iter().take(8192).any(|&byte| byte == 0)
        {
            return Ok(Blob::Skipped);
        }
        Ok(Blob::Text(bytes))
    }

    pub fn take_tree_error(&self) -> Option<io::ErrorKind> {
        self.tree_error.take()
    }

    fn loose(
        &self,
        file: File,
        expected: Kind,
        limit: u64,
        bytes: &mut Vec<u8>,
    ) -> io::Result<bool> {
        let mut decoder = BufReader::with_capacity(128, ZlibDecoder::new(file));
        let mut header = Vec::new();
        decoder
            .by_ref()
            .take(64)
            .read_until(0, &mut header)
            .map_err(|_| invalid())?;
        let (kind, size, consumed) =
            gix_object::decode::loose_header(&header).map_err(|_| invalid())?;
        if kind != expected || consumed != header.len() || header.last() != Some(&0) {
            return Err(invalid());
        }
        self.budget.charge(consumed as u64)?;
        if size > limit {
            return Ok(false);
        }
        self.budget.charge(size)?;
        decoder
            .take(size + 1)
            .read_to_end(bytes)
            .map_err(|_| invalid())?;
        if bytes.len() as u64 != size {
            return Err(invalid());
        }
        Ok(true)
    }

    fn packed(
        &self,
        id: &oid,
        expected: Kind,
        limit: u64,
        bytes: &mut Vec<u8>,
    ) -> io::Result<bool> {
        if self.packs.get().is_none() {
            let mut packs = Vec::new();
            for path in self.metadata.pack_indexes()? {
                let file = self.metadata.object_file(&path)?;
                let index =
                    index::File::from_data(self.budget.read_file(file)?, path.clone(), id.kind())
                        .map_err(|_| invalid())?;
                packs.push(Pack {
                    path,
                    index,
                    data: OnceCell::new(),
                });
            }
            let _ = self.packs.set(packs);
        }
        for pack in self.packs.get().expect("pack index list") {
            let Some(index) = pack.index.lookup(id) else {
                continue;
            };
            if pack.data.get().is_none() {
                let path = pack.path.with_extension("pack");
                let file = self.metadata.object_file(&path)?;
                let data = data::File::from_data(self.budget.read_file(file)?, path, id.kind())
                    .map_err(|_| invalid())?
                    .with_alloc_limit_bytes(Some(MAX_DELTA_BYTES));
                let _ = pack.data.set(data);
            }
            return pack.decode(index, expected, limit, self.budget, bytes);
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Git object missing",
        ))
    }
}

impl Pack {
    fn decode(
        &self,
        index: index::EntryIndex,
        expected: Kind,
        limit: u64,
        budget: &Budget<'_>,
        bytes: &mut Vec<u8>,
    ) -> io::Result<bool> {
        let data = self.data.get().expect("opened pack");
        let entry = data
            .entry(self.index.pack_offset_at_index(index))
            .map_err(|_| invalid())?;
        let find_base = |id: &oid| {
            self.index
                .lookup(id)
                .map(|index| data.entry(self.index.pack_offset_at_index(index)))
                .transpose()
        };
        let mut inflate = gix_zlib::Inflate::default();
        let header = data
            .decode_header(entry.clone(), &mut inflate, &|id| {
                Ok(find_base(id)?.map(data::decode::header::ResolvedBase::InPack))
            })
            .map_err(|_| invalid())?;
        if header.kind != expected {
            return Err(invalid());
        }
        if header.object_size > limit {
            return Ok(false);
        }
        budget.charge(header.object_size)?;
        let decoded = data
            .decode_entry(
                entry,
                bytes,
                &mut inflate,
                &|id, _| Ok(find_base(id)?.map(data::decode::entry::ResolvedBase::InPack)),
                &mut gix_pack::cache::Never,
            )
            .map_err(|_| invalid())?;
        budget.charge(decoded.decompressed_size.saturating_sub(header.object_size))?;
        if decoded.kind != expected || decoded.object_size != header.object_size {
            return Err(invalid());
        }
        Ok(true)
    }
}

impl<O: Opener> gix_object::Find for Objects<'_, '_, O> {
    fn try_find<'a>(
        &self,
        id: &oid,
        bytes: &'a mut Vec<u8>,
    ) -> gix_error::Result<Option<Data<'a>>> {
        match self.metadata_object(id, Kind::Tree, bytes) {
            Ok(()) => Ok(Some(Data {
                kind: Kind::Tree,
                object_hash: id.kind(),
                data: bytes,
            })),
            Err(error) => {
                self.tree_error.set(Some(error.kind()));
                Err(gix_error::Error::from_error(error))
            }
        }
    }
}

pub(crate) fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Git object")
}
