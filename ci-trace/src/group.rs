//! Decides which runs share a trace.

use crate::github::Run;
use chrono::{DateTime, Utc};
use std::collections::HashMap;

/// The runs sharing one trace. Never empty.
pub struct Group {
    pub runs: Vec<Run>,
}

/// Push and pull-request runs share a trace per commit. Every other trigger (schedule, dispatch,
/// `workflow_run`) gets its own, since those share a commit across unrelated times. The key uses
/// nothing that depends on which other runs were listed, so it is the same on every invocation.
fn trace_key(run: &Run) -> String {
    if run.event == "push" || run.event.starts_with("pull_request") {
        format!("{}/{}", run.sha, run.event)
    } else {
        format!("run/{}", run.id)
    }
}

pub fn completed(run: &Run) -> bool {
    run.status == "completed"
}

/// Identifies one attempt of a run.
pub fn attempt_key(run: &Run) -> String {
    format!("{}.{}", run.id, run.attempt)
}

impl Group {
    pub fn trace_key(&self) -> String {
        trace_key(&self.runs[0])
    }

    pub fn event(&self) -> &str {
        &self.runs[0].event
    }

    pub fn branch(&self) -> &str {
        self.runs[0].branch.as_deref().unwrap_or("-")
    }

    pub fn sha(&self) -> &str {
        &self.runs[0].sha
    }

    pub fn created(&self) -> DateTime<Utc> {
        self.runs[0].created
    }

    pub fn completed(&self) -> bool {
        self.runs.iter().all(completed)
    }
}

/// Groups runs by trace, oldest first.
pub fn group_runs(mut runs: Vec<Run>) -> Vec<Group> {
    runs.sort_by_key(|r| (r.created, r.id));
    let mut out: Vec<Group> = Vec::new();
    let mut open: HashMap<String, usize> = HashMap::new();
    for run in runs {
        let i = *open.entry(trace_key(&run)).or_insert(out.len());
        if i == out.len() {
            out.push(Group { runs: Vec::new() });
        }
        out[i].runs.push(run);
    }
    out
}
