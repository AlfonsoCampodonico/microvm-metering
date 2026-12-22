//! Cursor file for `export --events-checkpoint`: how far into which SQLite
//! ledger events have been delivered.

use std::path::Path;

use anyhow::Context;
use serde_json::json;

#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    /// `SqliteLedger::ledger_id` of the ledger the cursor belongs to. A
    /// recreated ledger has a new ID, so the cursor is not reused.
    pub ledger_id: String,
    /// Last `seq` delivered.
    pub seq: i64,
}

/// Read the checkpoint; `None` if the file does not exist yet.
pub fn load(path: &Path) -> anyhow::Result<Option<Checkpoint>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let v: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let (Some(ledger_id), Some(seq)) = (v["ledger_id"].as_str(), v["seq"].as_i64()) else {
        anyhow::bail!("{} is not an events checkpoint", path.display());
    };
    Ok(Some(Checkpoint {
        ledger_id: ledger_id.to_string(),
        seq,
    }))
}

/// Write the checkpoint; see [`write_atomic`].
pub fn save(path: &Path, c: &Checkpoint) -> anyhow::Result<()> {
    let body = json!({ "ledger_id": c.ledger_id, "seq": c.seq });
    write_atomic(path, &body.to_string())
}

/// Replace a file atomically (temp file, fsync, rename), so a crash leaves
/// either the old content or the new one.
pub fn write_atomic(path: &Path, body: &str) -> anyhow::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let mut f =
        std::fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
    writeln!(f, "{body}")?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_reports_missing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/events.json");
        assert_eq!(load(&p).unwrap(), None);
        let c = Checkpoint {
            ledger_id: "abc".into(),
            seq: 42,
        };
        save(&p, &c).unwrap();
        assert_eq!(load(&p).unwrap(), Some(c));
        std::fs::write(&p, "{}").unwrap();
        assert!(load(&p).is_err());
    }
}
