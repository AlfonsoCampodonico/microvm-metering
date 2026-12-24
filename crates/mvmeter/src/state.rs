//! `serve --state`: the running totals on disk, so a restart neither
//! recounts the ledger nor loses what was pruned from it.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Context;
use mvmeter_core::PriceModel;
use mvmeter_export::{Accumulator, Dimension, Saved};
use mvmeter_store::Follower;
use serde_json::{json, Value};

/// How often a changed state is written. A crash in between costs nothing:
/// the older totals are saved together with the cursor they belong to.
const EVERY: Duration = Duration::from_secs(60);

pub struct StateFile {
    path: PathBuf,
    /// Totals only make sense for the prices and labels they were made with.
    config: Value,
    saved: Option<(String, i64)>,
    last: Option<Instant>,
}

impl StateFile {
    pub fn new(path: &Path, model: &PriceModel, dims: &[Dimension]) -> Self {
        let labels: Vec<String> = dims.iter().map(|d| format!("{d:?}")).collect();
        StateFile {
            path: path.to_path_buf(),
            // Through text, so it compares equal to what is read back.
            config: serde_json::from_str(
                &json!({ "version": 2, "model": model, "labels": labels }).to_string(),
            )
            .unwrap_or_default(),
            saved: None,
            last: None,
        }
    }

    /// Continue from the file if it fits this ledger and configuration.
    /// Otherwise say so and count from the start.
    pub fn load(&mut self, follower: &mut Follower, acc: &mut Accumulator) -> anyhow::Result<()> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        let why = match self.restore(&text, follower, acc) {
            Ok(None) => return Ok(()),
            Ok(Some(why)) => why.to_string(),
            Err(e) => e.to_string(),
        };
        eprintln!(
            "mvmeter: not using {}: {why}; counting the ledger from the start",
            self.path.display()
        );
        Ok(())
    }

    fn restore(
        &mut self,
        text: &str,
        follower: &mut Follower,
        acc: &mut Accumulator,
    ) -> serde_json::Result<Option<&'static str>> {
        let mut v: Value = serde_json::from_str(text)?;
        if v["config"] != self.config {
            return Ok(Some("it was made with other prices or labels"));
        }
        let totals: Saved = serde_json::from_value(v["totals"].take())?;
        let id = v["ledger_id"].as_str().unwrap_or_default();
        let seq = v["seq"].as_i64().unwrap_or(i64::MAX);
        match follower.resume(id, seq) {
            Ok(true) => {}
            _ => return Ok(Some("it belongs to another ledger")),
        }
        acc.restore(totals);
        self.saved = Some((id.to_string(), seq));
        Ok(None)
    }

    /// Write the totals if they changed and the last write was a while ago.
    /// A failed write is reported and tried again later.
    pub fn save_if_due(&mut self, follower: &Follower, acc: &Accumulator) {
        let Some((id, seq)) = follower.position() else {
            return;
        };
        let at = (id.to_string(), seq);
        if self.saved.as_ref() == Some(&at) || self.last.is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        self.last = Some(Instant::now());
        match self.save(&at, acc) {
            Ok(()) => self.saved = Some(at),
            Err(e) => eprintln!("mvmeter: saving totals: {e:#}"),
        }
    }

    fn save(&self, (id, seq): &(String, i64), acc: &Accumulator) -> anyhow::Result<()> {
        let v = json!({
            "config": self.config,
            "ledger_id": id,
            "seq": seq,
            "totals": acc.save()?,
        });
        crate::checkpoint::write_atomic(&self.path, &v.to_string())
    }
}
