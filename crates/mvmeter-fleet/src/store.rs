//! The fleet ledger: a normal SQLite interval ledger (so `mvmeter cost`,
//! `idle`, `export` and `serve` all work on it) plus tables of its own.
//!
//! - `fleet_cursors`: per source ledger ID, the last `seq` ingested. It is
//!   written in the same transaction as the intervals, so a crash between
//!   the two can't skip or double count anything.
//! - `fleet_nodes`: one row per node boot, with capacity and the last time
//!   the node answered. A node's uptime is `boot_ms ..= last_seen_ms`; it
//!   is what reconciliation prices against the bill.
//! - `fleet_open`: per node, the intervals that were still open when it last
//!   answered. Each answer replaces the one before.

use std::{collections::BTreeMap, path::Path};

use mvmeter_core::UsageInterval;
use mvmeter_store::{
    rusqlite::{params, OptionalExtension},
    Result, SqliteLedger,
};

use crate::wire::{IntervalsPage, NodeInfo};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS fleet_cursors (
    ledger_id  TEXT    PRIMARY KEY,
    node       TEXT    NOT NULL,
    after_seq  INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS fleet_nodes (
    node          TEXT    NOT NULL,
    boot_ms       INTEGER NOT NULL,
    vcpus         INTEGER NOT NULL,
    mem_bytes     INTEGER NOT NULL,
    instance_id   TEXT,
    first_seen_ms INTEGER NOT NULL,
    last_seen_ms  INTEGER NOT NULL,
    PRIMARY KEY (node, boot_ms)
);
CREATE TABLE IF NOT EXISTS fleet_open (
    node      TEXT PRIMARY KEY,
    intervals TEXT NOT NULL
);
";

/// One boot of one node, as observed by the aggregator.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeBoot {
    pub node: String,
    pub boot_ms: u64,
    pub vcpus: u32,
    pub mem_bytes: u64,
    pub instance_id: Option<String>,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
}

impl NodeBoot {
    /// Milliseconds this boot was up inside `[from_ms, to_ms)`.
    pub fn up_ms_in(&self, from_ms: u64, to_ms: u64) -> u64 {
        let start = self.boot_ms.max(from_ms);
        let end = self.last_seen_ms.min(to_ms);
        end.saturating_sub(start)
    }
}

/// The aggregator's store.
pub struct FleetStore {
    ledger: SqliteLedger,
}

impl FleetStore {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(SqliteLedger::open(path)?)
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(SqliteLedger::in_memory()?)
    }

    fn init(ledger: SqliteLedger) -> Result<Self> {
        ledger.connection().execute_batch(SCHEMA)?;
        Ok(Self { ledger })
    }

    /// The fleet ledger itself, for reads.
    pub fn ledger(&self) -> &SqliteLedger {
        &self.ledger
    }

    /// Last `seq` ingested from the ledger with this ID (0 if never seen).
    pub fn cursor(&self, ledger_id: &str) -> Result<i64> {
        Ok(self
            .ledger
            .connection()
            .query_row(
                "SELECT after_seq FROM fleet_cursors WHERE ledger_id = ?1",
                [ledger_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    /// Append a page's intervals and move that ledger's cursor, atomically.
    /// Returns how many intervals were new.
    pub fn ingest(&mut self, page: &IntervalsPage, now_ms: u64) -> Result<usize> {
        let tx = self.ledger.connection_mut().transaction()?;
        let mut added = 0;
        for i in &page.intervals {
            added += mvmeter_store::insert_interval(&tx, i)? as usize;
        }
        tx.execute(
            "INSERT INTO fleet_cursors (ledger_id, node, after_seq, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (ledger_id) DO UPDATE
             SET node = excluded.node,
                 after_seq = MAX(after_seq, excluded.after_seq),
                 updated_ms = excluded.updated_ms",
            params![page.ledger_id, page.node, page.next, ms(now_ms)],
        )?;
        tx.commit()?;
        Ok(added)
    }

    /// Record that `info.node` answered at `now_ms`.
    ///
    /// A node's boot time is its clock minus its uptime, so it moves when the
    /// clock is stepped. A boot that "began" while the node was already
    /// answering is the one already on record, not a second one.
    pub fn observe_node(&mut self, info: &NodeInfo, now_ms: u64) -> Result<()> {
        let known: Option<i64> = self
            .ledger
            .connection()
            .query_row(
                "SELECT boot_ms FROM fleet_nodes
                 WHERE node = ?1 AND boot_ms <> ?2 AND last_seen_ms > ?2
                   AND (instance_id IS NULL OR ?3 IS NULL OR instance_id = ?3)
                 ORDER BY last_seen_ms DESC LIMIT 1",
                params![info.node, ms(info.boot_ms), info.instance_id],
                |r| r.get(0),
            )
            .optional()?;
        self.ledger.connection().execute(
            "INSERT INTO fleet_nodes
             (node, boot_ms, vcpus, mem_bytes, instance_id, first_seen_ms, last_seen_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT (node, boot_ms) DO UPDATE
             SET vcpus = excluded.vcpus,
                 mem_bytes = excluded.mem_bytes,
                 instance_id = COALESCE(excluded.instance_id, instance_id),
                 last_seen_ms = MAX(last_seen_ms, excluded.last_seen_ms)",
            params![
                info.node,
                known.unwrap_or(ms(info.boot_ms)),
                info.vcpus,
                ms(info.mem_bytes),
                info.instance_id,
                ms(now_ms)
            ],
        )?;
        Ok(())
    }

    /// Replace what is open on `node`. `None`: the node cannot tell.
    pub fn set_open(&mut self, node: &str, open: Option<&[UsageInterval]>) -> Result<()> {
        let db = self.ledger.connection();
        match open {
            Some(o) => db.execute(
                "INSERT INTO fleet_open (node, intervals) VALUES (?1, ?2)
                 ON CONFLICT (node) DO UPDATE SET intervals = excluded.intervals",
                params![node, serde_json::to_string(o)?],
            )?,
            None => db.execute("DELETE FROM fleet_open WHERE node = ?1", [node])?,
        };
        Ok(())
    }

    /// What each node last said was open, by node. Nodes that cannot tell
    /// are missing.
    pub fn open_by_node(&self) -> Result<BTreeMap<String, Vec<UsageInterval>>> {
        let mut stmt = self
            .ledger
            .connection()
            .prepare_cached("SELECT node, intervals FROM fleet_open")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (node, json) = row?;
            out.insert(node, serde_json::from_str(&json)?);
        }
        Ok(out)
    }

    /// Node boots that were up at some point in `[from_ms, to_ms)`.
    pub fn nodes_in(&self, from_ms: u64, to_ms: u64) -> Result<Vec<NodeBoot>> {
        let mut stmt = self.ledger.connection().prepare_cached(
            "SELECT node, boot_ms, vcpus, mem_bytes, instance_id, first_seen_ms, last_seen_ms
             FROM fleet_nodes WHERE last_seen_ms > ?1 AND boot_ms < ?2
             ORDER BY node, boot_ms",
        )?;
        let rows = stmt.query_map(params![ms(from_ms), ms(to_ms)], |r| {
            Ok(NodeBoot {
                node: r.get(0)?,
                boot_ms: r.get::<_, i64>(1)? as u64,
                vcpus: r.get(2)?,
                mem_bytes: r.get::<_, i64>(3)? as u64,
                instance_id: r.get(4)?,
                first_seen_ms: r.get::<_, i64>(5)? as u64,
                last_seen_ms: r.get::<_, i64>(6)? as u64,
            })
        })?;
        let mut out: Vec<NodeBoot> = vec![];
        for b in rows {
            let b = b?;
            // Rows from before clock steps were recognized: count the
            // overlap once.
            match out.last_mut() {
                Some(p)
                    if p.node == b.node
                        && b.boot_ms < p.last_seen_ms
                        && (p.instance_id == b.instance_id
                            || p.instance_id.is_none()
                            || b.instance_id.is_none()) =>
                {
                    p.first_seen_ms = p.first_seen_ms.min(b.first_seen_ms);
                    if b.last_seen_ms > p.last_seen_ms {
                        p.last_seen_ms = b.last_seen_ms;
                        p.vcpus = b.vcpus;
                        p.mem_bytes = b.mem_bytes;
                    }
                    p.instance_id = p.instance_id.take().or(b.instance_id);
                }
                _ => out.push(b),
            }
        }
        Ok(out)
    }

    /// Intervals overlapping `[from_ms, to_ms)`.
    pub fn intervals_in(&self, from_ms: u64, to_ms: u64) -> Result<Vec<UsageInterval>> {
        self.ledger.read_overlapping(from_ms, to_ms)
    }
}

fn ms(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}
