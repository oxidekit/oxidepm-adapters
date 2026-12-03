//! Stream archive digests and compare the canonical checksum list.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::package::record;
use crate::validate::{self, Archive, Check, Entry, Limit, Report, Status};

pub const NAME: &str = "SHA256SUMS";
const HASH_BYTES: usize = 64;
const BUFFER_BYTES: usize = 128 * 1024;
const MAX_LINE_BYTES: u64 = HASH_BYTES as u64 + 2 + libc::PATH_MAX as u64;

fn hash(
    archive: &Archive<'_>,
    entry: &Entry,
    buffer: &mut [u8],
    limit: Limit<'_>,
) -> io::Result<String> {
    let mut reader = archive.open_file(entry)?.take(entry.size());
    let mut digest = Sha256::new();
    while reader.limit() != 0 {
        limit.poll()?;
        let len = reader.read(buffer)?;
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "archive file became shorter",
            ));
        }
        digest.update(&buffer[..len]);
    }
    entry.matches(reader.get_ref())?;
    Ok(format!("{:x}", digest.finalize()))
}

fn hash_with_path(
    archive: &Archive<'_>,
    entry: &Entry,
    buffer: &mut [u8],
    limit: Limit<'_>,
) -> Result<String, Check> {
    hash(archive, entry, buffer, limit)
        .map_err(|error| Check::io("checksum_read", error).at(&entry.path))
}

fn lines(
    archive: &Archive<'_>,
    limit: Limit<'_>,
    mut emit: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<String, Check> {
    let mut buffer = vec![0; BUFFER_BYTES];
    let mut line = Vec::new();
    let mut digest = Sha256::new();
    let write_error = |error| Check::io("checksum_write", error).at(Path::new(NAME));
    for entry in archive
        .files
        .iter()
        .filter(|entry| validate::payload(&entry.path))
    {
        let hash = hash_with_path(archive, entry, &mut buffer, limit)?;
        line.clear();
        line.extend_from_slice(hash.as_bytes());
        line.extend_from_slice(b"  ");
        line.extend_from_slice(entry.path.as_os_str().as_bytes());
        line.push(b'\n');
        emit(&line).map_err(write_error)?;
        digest.update(&line);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn matches_existing(archive: &Archive<'_>, file: File, limit: Limit<'_>) -> Result<String, Check> {
    let conflict = || {
        Check::new(
            Status::Fail,
            "checksum_conflict",
            "existing SHA256SUMS differs from the archive",
        )
        .at(Path::new(NAME))
    };
    let mut reader = BufReader::new(file);
    let mut existing = Vec::new();
    let mut differs = false;
    let result = lines(archive, limit, |line| {
        existing.resize(line.len(), 0);
        differs = match reader.read_exact(&mut existing) {
            Ok(()) => existing != line,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => true,
            Err(error) => return Err(error),
        };
        if differs {
            return Err(io::Error::other("checksum list differs"));
        }
        Ok(())
    });
    if differs {
        return Err(conflict());
    }
    let hash = result?;
    if !reader
        .fill_buf()
        .map_err(|e| Check::io("checksum_read", e))?
        .is_empty()
    {
        return Err(conflict());
    }
    Ok(hash)
}

pub fn write(archive: &Archive<'_>, limit: Limit<'_>) -> Result<String, Check> {
    let read_error = |error| Check::io("checksum_read", error).at(Path::new(NAME));
    match record::open_read(archive.dir, NAME, false) {
        Ok(file) => return matches_existing(archive, file, limit),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(read_error(error)),
    }
    let mut computed = None;
    let written = record::publish_archive_file(archive.dir, NAME, |file| {
        let mut writer = BufWriter::new(file);
        computed = Some(lines(archive, limit, |line| writer.write_all(line)));
        if computed.as_ref().is_some_and(Result::is_err) {
            return Err(io::Error::other("could not compute archive checksums"));
        }
        limit.poll()?;
        writer.flush()
    });
    if let Some(Err(check)) = computed {
        return Err(check);
    }
    match written {
        Ok(()) => computed.expect("publication wrote the checksums"),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let file = record::open_read(archive.dir, NAME, false).map_err(read_error)?;
            matches_existing(archive, file, limit)
        }
        Err(error) => Err(Check::io("checksum_write", error).at(Path::new(NAME))),
    }
}

fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<bool> {
    line.clear();
    Ok(reader.take(MAX_LINE_BYTES).read_until(b'\n', line)? != 0)
}

fn line_parts(line: &[u8]) -> Option<(&[u8], &Path)> {
    let hash = line.get(..HASH_BYTES)?;
    if !hash
        .iter()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return None;
    }
    let path = line
        .get(HASH_BYTES..)?
        .strip_prefix(b"  ")?
        .strip_suffix(b"\n")?;
    if path.split(|&b| b == b'/').any(|part| {
        part.is_empty()
            || part == b"."
            || part == b".."
            || part.contains(&0)
            || validate::unusable(OsStr::from_bytes(part))
    }) {
        return None;
    }
    let path = Path::new(OsStr::from_bytes(path));
    validate::payload(path).then_some((hash, path))
}

fn differences(archive: &Archive<'_>, limit: Limit<'_>, report: &mut Report) -> io::Result<()> {
    let mut saved = BufReader::new(record::open_read(archive.dir, NAME, false)?);
    let mut files = archive
        .files
        .iter()
        .filter(|entry| validate::payload(&entry.path))
        .peekable();
    let mut line = Vec::new();
    let mut previous = Vec::new();
    let mut rows = 0;
    let mut buffer = vec![0; BUFFER_BYTES];
    while read_line(&mut saved, &mut line)? {
        limit.poll()?;
        let Some((expected, path)) = line_parts(&line) else {
            return Err(io::Error::other("invalid SHA256SUMS line"));
        };
        let bytes = path.as_os_str().as_bytes();
        rows += 1;
        if rows > validate::MAX_ENTRIES || previous.as_slice() >= bytes {
            return Err(io::Error::other(
                "checksum paths must be unique and sorted, with at most 200,000 entries",
            ));
        }
        previous.clear();
        previous.extend_from_slice(bytes);

        while let Some(entry) = files.next_if(|entry| entry.path.as_os_str().as_bytes() < bytes) {
            report.add(
                Check::new(Status::Fail, "extra_file", "file is absent from SHA256SUMS")
                    .at(&entry.path),
            );
        }
        match files.next_if(|entry| entry.path == path) {
            Some(entry) => match hash_with_path(archive, entry, &mut buffer, limit) {
                Ok(actual) if actual.as_bytes() != expected => {
                    report.add(
                        Check::new(Status::Fail, "changed_file", "file checksum differs").at(path),
                    );
                }
                Ok(_) => {}
                Err(check) => report.add(check),
            },
            None => report.add(
                Check::new(
                    Status::Fail,
                    "missing_file",
                    "listed file is absent from the archive",
                )
                .at(path),
            ),
        }
    }
    for entry in files {
        report.add(
            Check::new(Status::Fail, "extra_file", "file is absent from SHA256SUMS")
                .at(&entry.path),
        );
    }
    Ok(())
}

pub fn verify(dir: &File, limit: Limit<'_>) -> Report {
    let mut report = Report::default();
    let locked = match validate::lock(dir, false) {
        Ok(lock) => lock,
        Err(check) => {
            report.add(check);
            return report;
        }
    };
    match validate::walk(&locked, limit) {
        Ok(archive) => {
            report.record_walk(&archive);
            if let Err(error) = differences(&archive, limit, &mut report) {
                report.add(Check::io("checksum_read", error).at(Path::new(NAME)));
            }
            if report.verdict() == validate::Verdict::Pass {
                report.add(Check::new(
                    Status::Pass,
                    "checksums",
                    "archive matches SHA256SUMS",
                ));
            }
        }
        Err(check) => report.add(check),
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_lines_require_canonical_relative_payload_paths() {
        let hash = "0".repeat(HASH_BYTES);
        for path in ["x", "space in name", "a/b", "nested/validation.json"] {
            let line = format!("{hash}  {path}\n");
            assert_eq!(
                line_parts(line.as_bytes()),
                Some((hash.as_bytes(), Path::new(path)))
            );
        }
        for path in [
            "",
            "/",
            "x/",
            "../x",
            "x/../a",
            "x//a",
            "a/./x",
            "-x",
            "a/-x",
            "a\\b",
            "a\nb",
            "a\0b",
            "SHA256SUMS",
            "package-manifest.json",
            "validation.json",
        ] {
            let line = format!("{hash}  {path}\n");
            assert!(line_parts(line.as_bytes()).is_none(), "{line:?}");
        }
    }
}
