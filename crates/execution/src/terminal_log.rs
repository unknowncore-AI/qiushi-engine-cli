//! Durable terminal output with optional suffix retention and absolute byte cursors. Readers lock the index
//! and segments together so pruning cannot invalidate an in-flight page.
use crate::{storage, Result, TerminalOutputChunk};
use cap_std::fs::OpenOptions;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};

const SEGMENT: u64 = 64 * 1024;
pub(crate) const MAX_PAGE: usize = 1024 * 1024;

/// Produced by the sole output owner. A complete stream can retain its digest
/// incrementally; suffix retention hashes the final retained snapshot instead.
pub(crate) struct CapturedOutput {
    pub eof: bool,
    pub sha256: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Index {
    oldest: u64,
    end: u64,
    // Missing in existing installations, which use segmented storage.
    #[serde(default)]
    storage: OutputStorage,
}

#[derive(Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OutputStorage {
    #[default]
    Segments,
    Stream,
}

#[derive(Clone)]
pub(crate) struct OutputLog {
    index: storage::FileTarget,
    stream: storage::FileTarget,
}

impl OutputLog {
    pub(crate) fn open(stream: storage::FileTarget) -> Result<Self> {
        let index = stream.in_subdir("terminal-output", "index.json")?;
        Ok(Self { index, stream })
    }

    pub(crate) fn create(stream: storage::FileTarget, limit: Option<u64>) -> Result<Self> {
        stream.directory.create_dir_all("terminal-output")?;
        let log = Self::open(stream)?;
        let storage = if limit.is_none() {
            log.stream.directory.create(&log.stream.name)?.sync_all()?;
            OutputStorage::Stream
        } else {
            OutputStorage::Segments
        };
        log.index.write_json(&Index { storage, ..Default::default() })?;
        Ok(log)
    }

    pub(crate) fn append(&self, bytes: &[u8], limit: Option<u64>) -> Result<()> {
        let lock = self.index.sibling("output.lock").open_lock()?;
        FileExt::lock_exclusive(&lock)?;
        let mut index: Index = self.index.read_json()?;
        let previous_oldest = index.oldest;
        let new_end = index
            .end
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| std::io::Error::other("terminal output cursor overflow"))?;
        let new_oldest = limit.map_or(0, |limit| new_end.saturating_sub(limit));
        if index.storage == OutputStorage::Stream {
            let mut file = self.stream.directory.open_with(&self.stream.name, OpenOptions::new().write(true))?;
            file.seek(SeekFrom::Start(index.end))?;
            file.write_all(bytes)?;
            file.sync_all()?;
        } else {
            // Skip bytes already outside the new retained window, even if a single
            // read is larger than the entire configured retention limit.
            let mut cursor = index.end.max(new_oldest);
            while cursor < new_end {
                let segment_offset = cursor % SEGMENT;
                let length = (SEGMENT - segment_offset).min(new_end - cursor) as usize;
                let mut file = self.index.directory.open_with(
                    segment_name(cursor / SEGMENT),
                    OpenOptions::new().create(true).write(true),
                )?;
                file.seek(SeekFrom::Start(segment_offset))?;
                let offset = (cursor - index.end) as usize;
                file.write_all(&bytes[offset..offset + length])?;
                file.sync_all()?;
                cursor += length as u64;
            }
        }
        index.oldest = new_oldest;
        index.end = new_end;
        self.index.write_json(&index)?;
        if index.storage == OutputStorage::Segments {
            for segment in previous_oldest / SEGMENT..new_oldest / SEGMENT {
                match self.index.directory.remove_file(segment_name(segment)) {
                    Ok(()) => (),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }

    pub(crate) fn read(&self, requested: u64, max_bytes: usize) -> Result<TerminalOutputChunk> {
        let lock = self.index.sibling("output.lock").open_lock()?;
        FileExt::lock_shared(&lock)?;
        let index: Index = self.index.read_json()?;
        if requested > index.end {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "terminal cursor is beyond the committed output",
            )
            .into());
        }
        let cursor = requested.max(index.oldest);
        let length = (index.end - cursor).min(max_bytes.min(MAX_PAGE) as u64) as usize;
        let mut data = vec![0; length];
        let mut position = cursor;
        if index.storage == OutputStorage::Stream {
            let mut file = self.stream.open()?;
            file.seek(SeekFrom::Start(cursor))?;
            file.read_exact(&mut data)?;
            position += length as u64;
        } else {
            while position < cursor + length as u64 {
                let segment_offset = position % SEGMENT;
                let count =
                    (SEGMENT - segment_offset).min(cursor + length as u64 - position) as usize;
                let mut file = self.index.directory.open(segment_name(position / SEGMENT))?;
                file.seek(SeekFrom::Start(segment_offset))?;
                let offset = (position - cursor) as usize;
                file.read_exact(&mut data[offset..offset + count])?;
                position += count as u64;
            }
        }
        Ok(TerminalOutputChunk {
            data,
            cursor,
            next_cursor: position,
            oldest_cursor: index.oldest,
            end_cursor: index.end,
            gap: requested < index.oldest,
            eof: false,
        })
    }

    pub(crate) fn snapshot(&self) -> Result<(u64, bool)> {
        let index: Index = self.index.read_json()?;
        if index.storage == OutputStorage::Stream {
            // Live reads and the final asset use one file. Its committed end is
            // published only after the output bytes have been synchronized.
            return Ok((index.end, false));
        }
        let mut file = self.stream.directory.create(&self.stream.name)?;
        let mut cursor = 0;
        let mut size = 0;
        let mut truncated = false;
        loop {
            let page = self.read(cursor, MAX_PAGE)?;
            truncated |= page.gap;
            file.write_all(&page.data)?;
            size += page.data.len() as u64;
            cursor = page.next_cursor;
            if cursor == page.end_cursor {
                break;
            }
        }
        file.sync_all()?;
        Ok((size, truncated))
    }

    pub(crate) fn digest(&self) -> Result<String> {
        storage::reader_sha256(self.stream.open()?)
    }
}

fn segment_name(number: u64) -> String {
    format!("{number:020}.bin")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn legacy_segment_indices_and_single_file_streams_keep_their_recorded_bytes() {
        let root = tempfile::tempdir().unwrap();
        let stream = storage::FileTarget::ambient(&root.path().join("stdout")).unwrap();
        let log = OutputLog::create(stream, Some(16)).unwrap();
        let data = b"abcdefghijklmnopqrstuvwx";
        log.append(data, Some(16)).unwrap();
        let index = root.path().join("terminal-output/index.json");
        let mut legacy: serde_json::Value = storage::read_json(&index).unwrap();
        legacy.as_object_mut().unwrap().remove("storage");
        storage::write_json(&index, &legacy).unwrap();
        let reopened = OutputLog::open(storage::FileTarget::ambient(&root.path().join("stdout")).unwrap()).unwrap();
        assert_eq!(reopened.read(0, 100).unwrap().data, &data[8..]);
        assert_eq!(reopened.snapshot().unwrap(), (16, true));
        assert_eq!(fs::read(root.path().join("stdout")).unwrap(), &data[8..]);

        let root = tempfile::tempdir().unwrap();
        let stream = storage::FileTarget::ambient(&root.path().join("stdout")).unwrap();
        let log = OutputLog::create(stream, None).unwrap();
        log.append(b"initial", None).unwrap();
        let cursor = log.read(0, 100).unwrap().next_cursor;
        log.append(b"-tail", None).unwrap();
        assert_eq!(log.snapshot().unwrap(), (12, false));
        assert_eq!(fs::read(root.path().join("stdout")).unwrap(), b"initial-tail");
        assert_eq!(log.read(cursor, 100).unwrap().data, b"-tail");
        assert!(fs::read_dir(root.path().join("terminal-output")).unwrap()
            .all(|entry| entry.unwrap().path().extension().is_none_or(|ext| ext != "bin")));
    }
}
