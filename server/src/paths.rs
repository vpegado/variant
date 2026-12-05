//! Paths: from a chosen step, the most common steps that come next (or came
//! before), up to 3 deep, within sessions.
//!
//! Each session counts once, from the first time it reached the step.
//! Consecutive repeats of the same step (reloading a page) count as one.
//! Paths drawn from fewer sessions than the service's minimum group size are
//! merged into "Other", which is hidden too while it is that small.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::db::{self, Db};
use crate::funnels::{Step, StepKind, Window, shown};
use crate::journeys::{self, JourneySettings};

pub const MAX_DEPTH: usize = 3;
const TOP: usize = 20;
/// Where a path runs out because the session ended (or began).
pub const EXIT: &str = "(exit)";
pub const ENTRY: &str = "(entry)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Next,
    Previous,
}

impl Direction {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "" | "next" => Ok(Direction::Next),
            "previous" => Ok(Direction::Previous),
            _ => Err("direction is next or previous".into()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PathRow {
    /// In time order: for previous steps the last one is right before the anchor.
    pub steps: Vec<String>,
    pub sessions: i64,
    /// Share of the sessions that reached the anchor.
    pub share: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PathsResult {
    pub days: i64,
    pub min_group: i64,
    pub from: String,
    pub direction: Direction,
    pub depth: usize,
    /// Sessions that reached the step; null when fewer than *k*.
    pub sessions: Option<i64>,
    /// The single step right after (or before) it.
    pub first_steps: Vec<PathRow>,
    /// Whole paths of `depth` steps (shorter when the session ended).
    pub paths: Vec<PathRow>,
    /// Sessions on paths too small to show, when they add up to at least *k*.
    pub other: Option<i64>,
}

/// How a step reads in a path: a route, an interaction name, or an outcome
/// with its status.
fn label(kind: &str, name: &str, status: Option<&str>) -> String {
    match (kind, status) {
        ("outcome", Some(s)) => format!("{name} → {s}"),
        _ => name.to_owned(),
    }
}

pub async fn compute(
    db: &Db,
    service_id: i64,
    anchor: &Step,
    direction: Direction,
    depth: usize,
    settings: JourneySettings,
    window: Window,
) -> db::Result<PathsResult> {
    let k = settings.min_group;
    let depth = depth.clamp(1, MAX_DEPTH);
    let window = window.within_retention(settings.retention_days);
    let catalog = journeys::list_catalog(db, service_id).await?;
    let names: HashMap<i64, &str> = catalog
        .iter()
        .map(|e| (e.id, e.spec.name.as_str()))
        .collect();
    let anchor_id = catalog
        .iter()
        .find(|e| e.spec.kind == anchor.kind.catalog_kind() && e.spec.name == anchor.name)
        .map(|e| e.id);

    let mut counts: HashMap<Vec<String>, i64> = HashMap::new();
    let mut firsts: HashMap<String, i64> = HashMap::new();
    let mut reached = 0i64;
    if let Some(anchor_id) = anchor_id {
        // Every step of the sessions that have the anchor's name at all.
        type Row = (i64, String, Option<i64>, Option<String>, Option<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT e.session_id, e.kind, e.name_id, e.status, e.props
               FROM journey_events e JOIN journey_sessions s ON s.id = e.session_id
              WHERE s.service_id = ?1 AND s.started_at >= ?2 AND s.started_at < ?3
                AND e.kind IN ('navigation', 'interaction', 'outcome')
                AND e.session_id IN (
                      SELECT e2.session_id FROM journey_events e2 WHERE e2.name_id = ?4)
              ORDER BY e.session_id, e.at, e.page_id, e.seq",
        )
        .bind(service_id)
        .bind(window.from)
        .bind(window.to)
        .bind(anchor_id)
        .fetch_all(db)
        .await?;
        let mut i = 0;
        while i < rows.len() {
            let session = rows[i].0;
            let mut labels: Vec<String> = Vec::new();
            let mut at: Option<usize> = None;
            while i < rows.len() && rows[i].0 == session {
                let (_, kind, name_id, status, props) = &rows[i];
                i += 1;
                let name = name_id
                    .and_then(|id| names.get(&id).copied())
                    .unwrap_or("(unnamed)");
                let l = label(kind, name, status.as_deref());
                if labels.last() == Some(&l) {
                    continue;
                }
                if at.is_none()
                    && *name_id == Some(anchor_id)
                    && matches(anchor, kind, status.as_deref(), props.as_deref())
                {
                    at = Some(labels.len());
                }
                labels.push(l);
            }
            let Some(at) = at else { continue };
            reached += 1;
            let path: Vec<String> = match direction {
                Direction::Next => {
                    let mut p: Vec<String> = labels[at + 1..].iter().take(depth).cloned().collect();
                    if p.len() < depth {
                        p.push(EXIT.into());
                    }
                    p
                }
                Direction::Previous => {
                    let start = at.saturating_sub(depth);
                    let mut p: Vec<String> = labels[start..at].to_vec();
                    if p.len() < depth {
                        p.insert(0, ENTRY.into());
                    }
                    p
                }
            };
            let first = match direction {
                Direction::Next => path.first(),
                Direction::Previous => path.last(),
            };
            *firsts
                .entry(first.cloned().unwrap_or_default())
                .or_default() += 1;
            *counts.entry(path).or_default() += 1;
        }
    }

    let rows = |counts: HashMap<Vec<String>, i64>| -> (Vec<PathRow>, i64) {
        let mut big: Vec<(Vec<String>, i64)> = Vec::new();
        let mut small = 0;
        for (steps, n) in counts {
            if n >= k {
                big.push((steps, n));
            } else {
                small += n;
            }
        }
        big.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        for (_, n) in big.iter().skip(TOP) {
            small += n;
        }
        big.truncate(TOP);
        let rows = big
            .into_iter()
            .map(|(steps, n)| PathRow {
                steps,
                sessions: n,
                share: n as f64 / reached as f64,
            })
            .collect();
        (rows, small)
    };
    let visible = reached >= k;
    let (paths, other) = if visible {
        rows(counts)
    } else {
        (Vec::new(), 0)
    };
    let (first_steps, _) = if visible {
        rows(firsts.into_iter().map(|(l, n)| (vec![l], n)).collect())
    } else {
        (Vec::new(), 0)
    };
    Ok(PathsResult {
        days: window.days,
        min_group: k,
        from: anchor.label(),
        direction,
        depth,
        sessions: shown(reached, k),
        first_steps,
        paths,
        other: shown(other, k),
    })
}

/// Whether an event of the anchor's name matches its status and properties.
fn matches(step: &Step, kind: &str, status: Option<&str>, props: Option<&str>) -> bool {
    if step.kind.as_str() != kind {
        return false;
    }
    if step.kind == StepKind::Outcome && step.status.as_deref().is_some_and(|s| Some(s) != status) {
        return false;
    }
    if step.props.is_empty() {
        return true;
    }
    let props: Map<String, Value> = props
        .and_then(|p| serde_json::from_str(p).ok())
        .unwrap_or_default();
    step.props.iter().all(|(k, v)| props.get(k) == Some(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_read_with_their_status() {
        assert_eq!(
            label("outcome", "purchase", Some("error")),
            "purchase → error"
        );
        assert_eq!(label("navigation", "/", None), "/");
    }

    #[test]
    fn anchors_match_status_and_props() {
        let step: Step = serde_json::from_value(serde_json::json!({
            "kind": "outcome", "name": "purchase", "status": "error", "props": { "product": "oat" }
        }))
        .unwrap();
        assert!(matches(
            &step,
            "outcome",
            Some("error"),
            Some(r#"{"product":"oat"}"#)
        ));
        assert!(!matches(
            &step,
            "outcome",
            Some("success"),
            Some(r#"{"product":"oat"}"#)
        ));
        assert!(!matches(&step, "outcome", Some("error"), None));
        assert!(!matches(
            &step,
            "interaction",
            Some("error"),
            Some(r#"{"product":"oat"}"#)
        ));
    }
}
