use std::{
    fs::File,
    io::{BufRead, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use mvmeter_core::UsageInterval;

use crate::Result;

/// Bad lines reported one by one; past that only their number is.
const REPORTED: usize = 10;

/// Parse a JSON-lines ledger. Lines that do not parse are skipped and
/// reported; returns the intervals and how many lines were skipped.
pub fn parse_jsonl(mut reader: impl BufRead) -> Result<(Vec<UsageInterval>, usize)> {
    let mut out = Vec::new();
    let (mut n, mut skipped) = (0, 0);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        n += 1;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice(&line) {
            Ok(i) => out.push(i),
            Err(e) => {
                skipped += 1;
                if skipped <= REPORTED {
                    eprintln!("mvmeter: skipping line {n}: {e}");
                }
            }
        }
    }
    if skipped > REPORTED {
        eprintln!("mvmeter: skipped {skipped} lines that did not parse");
    }
    Ok((out, skipped))
}

/// How much of the file one poll reads, unless a single line is longer.
const CHUNK: u64 = 8 << 20;

/// Follows a JSON-lines ledger by byte offset, like `tail -f`.
///
/// A line without its trailing newline is left for the next poll, so a
/// half-written append is never parsed. If the file shrinks (truncated or
/// rotated to a new file) the next poll reports it, so the caller can reset.
pub struct JsonlTail {
    path: PathBuf,
    offset: u64,
    line_no: usize,
    #[cfg(unix)]
    inode: Option<u64>,
}

impl JsonlTail {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            offset: 0,
            line_no: 0,
            #[cfg(unix)]
            inode: None,
        }
    }

    /// See [`crate::Follower::poll`].
    pub fn poll(&mut self) -> Result<Option<Vec<UsageInterval>>> {
        let mut f = File::open(&self.path)?;
        let meta = f.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ino = meta.ino();
            if self.inode.is_some_and(|old| old != ino) {
                self.reset(Some(ino));
                return Ok(None);
            }
            self.inode = Some(ino);
        }
        if meta.len() < self.offset {
            self.reset(None);
            return Ok(None);
        }
        let mut out = Vec::new();
        let mut want = CHUNK;
        // Until something parsed, or no whole line is left.
        while out.is_empty() {
            f.seek(SeekFrom::Start(self.offset))?;
            let mut buf = Vec::new();
            let got = (&mut f).take(want).read_to_end(&mut buf)? as u64;
            let Some(end) = buf.iter().rposition(|&b| b == b'\n') else {
                if got < want {
                    break;
                }
                want *= 2;
                continue;
            };
            for line in buf[..=end].split_inclusive(|&b| b == b'\n') {
                self.line_no += 1;
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                match serde_json::from_slice(line) {
                    Ok(i) => out.push(i),
                    Err(e) => eprintln!("mvmeter: skipping line {}: {e}", self.line_no),
                }
            }
            self.offset += end as u64 + 1;
        }
        Ok(Some(out))
    }

    fn reset(&mut self, _inode: Option<u64>) {
        self.offset = 0;
        self.line_no = 0;
        #[cfg(unix)]
        {
            self.inode = _inode;
        }
    }
}
