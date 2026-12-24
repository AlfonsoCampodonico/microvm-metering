//! Pulling node ledgers into the fleet store.

use std::path::PathBuf;

use mvmeter_store::SqliteLedger;

use crate::{
    host::Host,
    store::FleetStore,
    wire::{IntervalsPage, NodeInfo},
};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Somewhere to pull one node's ledger from: `mvmeter serve` over HTTP(S)
/// in production (implemented in the `mvmeter` binary), or a ledger file.
pub trait Source {
    /// For logs: a URL or a path.
    fn label(&self) -> String;
    /// The node, its capacity and its ledger's ID.
    fn node(&self) -> Result<NodeInfo, BoxError>;
    /// Up to `limit` intervals after `after`.
    fn page(&self, after: i64, limit: u32) -> Result<IntervalsPage, BoxError>;
}

/// What one [`pull_once`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullStats {
    pub node: String,
    pub pages: u32,
    /// Intervals received.
    pub received: usize,
    /// Of those, intervals the fleet store did not have yet.
    pub added: usize,
    /// Cursor after the pull.
    pub cursor: i64,
    /// More rows were waiting when `max_pages` ran out.
    pub behind: bool,
    /// The node's ledger changed ID mid-pull (replaced); the next pull
    /// starts the new one from the top.
    pub ledger_changed: bool,
}

/// Pull everything new from `source` into `store`, at most `max_pages`
/// pages of `limit` intervals. Safe to repeat and to interrupt: each page
/// is stored together with the cursor that follows it, and intervals
/// already stored are skipped by ID.
pub fn pull_once(
    store: &mut FleetStore,
    source: &dyn Source,
    limit: u32,
    max_pages: u32,
    now_ms: u64,
) -> Result<PullStats, BoxError> {
    let info = source.node()?;
    if info.vcpus > 0 {
        store.observe_node(&info, now_ms)?;
    }
    // Read before the ledger pages, so what closes in between is in both and
    // not in neither.
    store.set_open(&info.node, info.open.as_deref())?;
    let mut stats = PullStats {
        node: info.node.clone(),
        ..Default::default()
    };
    let mut after = store.cursor(&info.ledger_id)?;
    stats.cursor = after;
    while stats.pages < max_pages {
        if after >= info.max_seq && stats.pages > 0 {
            break;
        }
        let page = source.page(after, limit)?;
        if page.ledger_id != info.ledger_id {
            stats.ledger_changed = true;
            break;
        }
        stats.pages += 1;
        stats.received += page.intervals.len();
        stats.added += store.ingest(&page, now_ms)?;
        let progressed = page.next > after;
        after = page.next;
        stats.cursor = after;
        if !page.has_more() || !progressed {
            return Ok(stats);
        }
    }
    stats.behind = !stats.ledger_changed && after < info.max_seq;
    Ok(stats)
}

/// A SQLite ledger file on this machine, read directly. Useful for tests,
/// for ledgers shipped by other means (rsync, object storage), and for
/// merging old node ledgers into a fleet store.
pub struct LocalSource {
    pub path: PathBuf,
    /// Node name to report; defaults to the `node` of the newest interval.
    pub node: Option<String>,
    /// Host capacity to record for uptime, if known.
    pub host: Option<Host>,
    pub instance_id: Option<String>,
}

impl LocalSource {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        LocalSource {
            path: path.into(),
            node: None,
            host: None,
            instance_id: None,
        }
    }

    fn open(&self) -> Result<SqliteLedger, BoxError> {
        Ok(SqliteLedger::open_existing(&self.path)?)
    }

    fn node_name(&self, db: &SqliteLedger) -> Result<String, BoxError> {
        if let Some(n) = &self.node {
            return Ok(n.clone());
        }
        let p = db.read_page(0, 1)?;
        Ok(p.intervals
            .first()
            .map(|i| i.node.clone())
            .unwrap_or_else(|| self.path.display().to_string()))
    }
}

impl Source for LocalSource {
    fn label(&self) -> String {
        self.path.display().to_string()
    }

    fn node(&self) -> Result<NodeInfo, BoxError> {
        let db = self.open()?;
        let host = self.host.unwrap_or(Host {
            vcpus: 0,
            mem_bytes: 0,
            boot_ms: 0,
        });
        Ok(NodeInfo {
            node: self.node_name(&db)?,
            ledger_id: db.ledger_id()?,
            vcpus: host.vcpus,
            mem_bytes: host.mem_bytes,
            boot_ms: host.boot_ms,
            instance_id: self.instance_id.clone(),
            max_seq: db.max_seq()?,
            open: None,
        })
    }

    fn page(&self, after: i64, limit: u32) -> Result<IntervalsPage, BoxError> {
        let db = self.open()?;
        let p = db.read_page(after, limit)?;
        Ok(IntervalsPage {
            node: self.node_name(&db)?,
            ledger_id: db.ledger_id()?,
            next: p.next,
            max: p.max,
            intervals: p.intervals,
        })
    }
}
