//! Compare what the meter says each node cost with the cloud bill.
//!
//! The meter's side is node **capacity**: each node's vCPUs and memory, for
//! the time it was up, at its rate card. That is independent of what ran on
//! it, so a match says three things at once: the rate card splits the
//! instance price correctly, every billed node runs an agent, and node
//! uptime is tracked. Storage and egress are billed as separate line items
//! and are not part of this check.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::alloc::NodeCapacity;

/// Billed cost per key (node name or instance ID).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bill {
    pub lines: BTreeMap<String, f64>,
}

impl Bill {
    /// Parse CSV with a header row. `key_col` names the node or instance
    /// ID column and `cost_col` the cost column; other columns are
    /// ignored, rows with an empty key or cost are skipped, and rows with
    /// the same key are summed (so a raw Cost and Usage Report export,
    /// filtered to instance usage, works as is).
    pub fn from_csv(text: &str, key_col: &str, cost_col: &str) -> Result<Bill, String> {
        let mut lines = text.lines().filter(|l| !l.trim().is_empty());
        let header = split_csv(lines.next().ok_or("bill is empty")?);
        let find = |name: &str| {
            header.iter().position(|h| h.trim() == name).ok_or_else(|| {
                format!(
                    "bill has no {name:?} column (columns: {})",
                    header.join(", ")
                )
            })
        };
        let (k, c) = (find(key_col)?, find(cost_col)?);
        let mut bill = Bill::default();
        for (n, line) in lines.enumerate() {
            let f = split_csv(line);
            let key = f.get(k).map(|s| s.trim()).unwrap_or("");
            let cost = f.get(c).map(|s| s.trim()).unwrap_or("");
            if key.is_empty() || cost.is_empty() {
                continue;
            }
            let v: f64 = cost
                .parse()
                .map_err(|_| format!("bill row {}: cost {cost:?} is not a number", n + 2))?;
            *bill.lines.entry(key.to_string()).or_default() += v;
        }
        Ok(bill)
    }

    pub fn total(&self) -> f64 {
        self.lines.values().sum()
    }
}

/// Split one CSV record, honoring double quotes and `""` escapes.
fn split_csv(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = line.trim_end_matches('\r').chars().peekable();
    while let Some(ch) = chars.next() {
        match (ch, quoted) {
            ('"', true) if chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            ('"', _) => quoted = !quoted,
            (',', false) => out.push(std::mem::take(&mut field)),
            _ => field.push(ch),
        }
    }
    out.push(field);
    out
}

/// One node or bill line.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReconRow {
    /// Node name, or the bill key when no metered node matches it.
    pub node: String,
    /// The bill key(s) matched to this node.
    pub bill_keys: Vec<String>,
    pub up_hours: f64,
    pub metered: f64,
    pub billed: f64,
}

impl ReconRow {
    pub fn status(&self) -> &'static str {
        match (
            self.metered > 0.0 || self.up_hours > 0.0,
            !self.bill_keys.is_empty(),
        ) {
            (true, true) => "ok",
            (true, false) => "not billed",
            (false, true) => "not metered",
            (false, false) => "-",
        }
    }

    /// (metered − billed) / billed, in percent.
    pub fn diff_pct(&self) -> Option<f64> {
        pct(self.metered, self.billed)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reconciliation {
    pub rows: Vec<ReconRow>,
    pub metered: f64,
    pub billed: f64,
    pub tolerance_pct: f64,
}

impl Reconciliation {
    pub fn diff_pct(&self) -> Option<f64> {
        pct(self.metered, self.billed)
    }

    /// Fleet total within tolerance of the bill.
    pub fn passes(&self) -> bool {
        self.diff_pct()
            .is_some_and(|d| d.abs() <= self.tolerance_pct)
    }
}

fn pct(metered: f64, billed: f64) -> Option<f64> {
    (billed > 0.0).then_some((metered - billed) / billed * 100.0)
}

/// Match bill lines to nodes by node name or instance ID.
pub fn reconcile(nodes: &[NodeCapacity], bill: &Bill, tolerance_pct: f64) -> Reconciliation {
    let mut rows: Vec<ReconRow> = nodes
        .iter()
        .map(|n| ReconRow {
            node: n.node.clone(),
            bill_keys: vec![],
            up_hours: n.up_secs / 3600.0,
            metered: n.capacity,
            billed: 0.0,
        })
        .collect();
    let mut by_key: BTreeMap<&str, usize> = BTreeMap::new();
    for (idx, n) in nodes.iter().enumerate() {
        by_key.insert(&n.node, idx);
        for id in &n.instance_ids {
            by_key.insert(id, idx);
        }
    }
    let mut unmatched = Vec::new();
    for (key, cost) in &bill.lines {
        match by_key.get(key.as_str()) {
            Some(&idx) => {
                rows[idx].bill_keys.push(key.clone());
                rows[idx].billed += cost;
            }
            None => unmatched.push(ReconRow {
                node: key.clone(),
                bill_keys: vec![key.clone()],
                up_hours: 0.0,
                metered: 0.0,
                billed: *cost,
            }),
        }
    }
    rows.extend(unmatched);
    rows.sort_by(|a, b| {
        let gap = |r: &ReconRow| (r.metered - r.billed).abs();
        gap(b).total_cmp(&gap(a)).then(a.node.cmp(&b.node))
    });
    Reconciliation {
        metered: rows.iter().map(|r| r.metered).sum(),
        billed: rows.iter().map(|r| r.billed).sum(),
        rows,
        tolerance_pct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_quotes_and_sums() {
        let b = Bill::from_csv(
            "lineItem/ResourceId,x,lineItem/UnblendedCost\n\
             i-1,\"a,b\",1.5\n\"i-1\",\"say \"\"hi\"\"\",2\n,,9\ni-2,,\r\n",
            "lineItem/ResourceId",
            "lineItem/UnblendedCost",
        )
        .unwrap();
        assert_eq!(b.lines.len(), 1);
        assert_eq!(b.lines["i-1"], 3.5);
        assert!(Bill::from_csv("node,cost\nn,abc\n", "node", "cost").is_err());
        assert!(Bill::from_csv("node,price\n", "node", "cost").is_err());
    }

    fn cap(node: &str, id: Option<&str>, capacity: f64) -> NodeCapacity {
        NodeCapacity {
            node: node.into(),
            instance_ids: id.into_iter().map(String::from).collect(),
            node_type: "t".into(),
            up_secs: 3600.0,
            capacity,
            used: 0.0,
        }
    }

    #[test]
    fn matches_by_name_or_instance_and_flags_gaps() {
        let nodes = [cap("node-1", Some("i-1"), 10.0), cap("node-2", None, 5.0)];
        let mut bill = Bill::default();
        bill.lines.insert("i-1".into(), 10.2);
        bill.lines.insert("i-9".into(), 1.0);
        let r = reconcile(&nodes, &bill, 5.0);
        let get = |n: &str| r.rows.iter().find(|x| x.node == n).unwrap();
        assert_eq!(get("node-1").status(), "ok");
        assert_eq!(get("node-2").status(), "not billed");
        assert_eq!(get("i-9").status(), "not metered");
        assert_eq!(r.metered, 15.0);
        assert_eq!(r.billed, 11.2);
        assert!(!r.passes());

        bill.lines.remove("i-9");
        let r = reconcile(&nodes[..1], &bill, 5.0);
        assert!(r.passes());
        assert!((r.diff_pct().unwrap() + 1.96).abs() < 0.01);
    }
}
