//! A text summary of where time went across runs, for spotting what to speed up.

use crate::group::Group;
use crate::spans::{job_times, ran};
use chrono::TimeDelta;
use std::collections::BTreeMap;
use std::fmt::Write;

#[derive(Default)]
struct Table(BTreeMap<String, Vec<i64>>);

impl Table {
    fn record(&mut self, name: &str, took: TimeDelta) {
        self.0
            .entry(name.to_string())
            .or_default()
            .push(took.num_seconds().max(0));
    }

    /// Rows sorted by median, slowest first.
    fn render(mut self, out: &mut String, title: &str, top: usize) {
        for samples in self.0.values_mut() {
            samples.sort_unstable();
        }
        let at = |s: &[i64], percent: usize| s[(s.len() - 1) * percent / 100];
        let mut rows: Vec<_> = self.0.into_iter().collect();
        rows.sort_by(|a, b| at(&b.1, 50).cmp(&at(&a.1, 50)).then(a.0.cmp(&b.0)));
        let _ = writeln!(
            out,
            "\n{title}\n{:>8} {:>8} {:>5}  name",
            "median", "p90", "runs"
        );
        for (name, samples) in rows.iter().take(top) {
            let _ = writeln!(
                out,
                "{:>7}s {:>7}s {:>5}  {name}",
                at(samples, 50),
                at(samples, 90),
                samples.len()
            );
        }
    }
}

/// The slowest jobs, queue waits and steps by median.
pub fn render(groups: &[Group], top: usize) -> String {
    let (mut jobs, mut waits, mut steps) = (Table::default(), Table::default(), Table::default());
    for run in groups.iter().flat_map(|g| &g.runs) {
        let workflow = run.name.as_deref().unwrap_or("workflow");
        for job in &run.jobs {
            // A cancelled job was cut short, so its duration would drag the medians down.
            let cancelled = job.conclusion.as_deref() == Some("cancelled");
            let Some((start, end)) = job_times(job).filter(|_| !cancelled) else {
                continue;
            };
            let name = format!("{workflow} / {}", job.name);
            jobs.record(&name, end - start);
            if let Some(created) = job.created {
                waits.record(&name, start - created);
            }
            for step in &job.steps {
                if let Some((start, end)) =
                    ran(step.conclusion.as_deref(), step.started, step.completed)
                {
                    steps.record(&format!("{name} / {}", step.name), end - start);
                }
            }
        }
    }
    let mut out = String::new();
    jobs.render(&mut out, "Jobs", top);
    waits.render(&mut out, "Queue wait", top);
    steps.render(&mut out, "Steps", top);
    out
}
