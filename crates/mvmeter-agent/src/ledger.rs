//! Append-only interval ledger: one JSON object per line.

use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
};

use mvmeter_core::UsageInterval;

pub struct Ledger {
    out: Box<dyn Write + Send>,
}

impl Ledger {
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file: File = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            out: Box::new(file),
        })
    }

    pub fn stdout() -> Self {
        Self {
            out: Box::new(io::stdout()),
        }
    }

    /// Append one interval and flush, so a crash loses at most the open ones.
    pub fn append(&mut self, interval: &UsageInterval) -> io::Result<()> {
        serde_json::to_writer(&mut self.out, interval)?;
        self.out.write_all(b"\n")?;
        self.out.flush()
    }
}
