use std::{
    fs::File,
    io::{BufRead, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use mvmeter_core::UsageInterval;

use crate::Result;

/// Parse a JSON-lines ledger, skipping (and reporting) lines that do not
/// parse.
pub fn parse_jsonl(reader: impl BufRead) -> Result<Vec<UsageInterval>> {
    let mut out = Vec::new();
    for (n, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str(&line) {
            Ok(i) => out.push(i),
            Err(e) => eprintln!("mvmeter: skipping line {}: {e}", n + 1),
        }
    }
    Ok(out)
}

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
        f.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        let complete = match buf.iter().rposition(|&b| b == b'\n') {
            Some(p) => p + 1,
            None => 0,
        };
        let mut out = Vec::new();
        for line in buf[..complete].split_inclusive(|&b| b == b'\n') {
            self.line_no += 1;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice(line) {
                Ok(i) => out.push(i),
                Err(e) => eprintln!("mvmeter: skipping line {}: {e}", self.line_no),
            }
        }
        self.offset += complete as u64;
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
