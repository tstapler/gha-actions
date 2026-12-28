//! Sends GitHub Actions timings to an OTLP collector as traces: one trace per commit and event,
//! with workflow, job, queue-wait and step spans. It runs outside CI, on a machine that can reach
//! the collector, so nothing has to be exposed to GitHub's runners.

mod github;
mod group;
mod report;
mod spans;
mod state;
#[cfg(test)]
mod tests;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use clap::Parser;
use github::{Api, Run};
use group::{attempt_key, completed, Group};
use opentelemetry_proto::tonic::collector::trace::v1::{
    trace_service_client::TraceServiceClient, ExportTraceServiceRequest,
};
use opentelemetry_proto::tonic::trace::v1::ResourceSpans;
use state::State;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    version,
    about = "Send GitHub Actions job and step timings to an OTLP collector"
)]
struct Options {
    /// Repository as owner/name.
    #[arg(long)]
    repo: String,
    /// OTLP gRPC collector. Plain HTTP, so keep it on this machine or a private network.
    #[arg(long, default_value = "http://localhost:4317")]
    endpoint: String,
    /// How far back to look.
    #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(i64).range(1..=2160))]
    since_hours: i64,
    /// File recording what was sent [default: the user cache directory].
    #[arg(long)]
    state: Option<PathBuf>,
    /// Print the slowest jobs, queue waits and steps, and send nothing.
    #[arg(long)]
    report: bool,
    /// With --report, count only runs started by this event, such as pull_request.
    #[arg(long, requires = "report")]
    event: Option<String>,
    /// Rows per report table.
    #[arg(long, default_value_t = 15)]
    top: usize,
}

/// Accepts a payload of spans, or fails so it is sent again next time.
trait Sink {
    fn send(&mut self, spans: ResourceSpans) -> Result<()>;
}

struct Otlp {
    runtime: tokio::runtime::Runtime,
    endpoint: String,
}

impl Sink for Otlp {
    fn send(&mut self, spans: ResourceSpans) -> Result<()> {
        let send = send_otlp(self.endpoint.clone(), spans);
        self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(30), send)
                .await
                .context("export timed out")?
        })
    }
}

async fn send_otlp(endpoint: String, spans: ResourceSpans) -> Result<()> {
    let mut client = TraceServiceClient::connect(endpoint.clone())
        .await
        .with_context(|| format!("connect to {endpoint}"))?;
    let reply = client
        .export(ExportTraceServiceRequest {
            resource_spans: vec![spans],
        })
        .await
        .with_context(|| format!("export to {endpoint}"))?;
    match reply.into_inner().partial_success {
        Some(p) if p.rejected_spans > 0 => bail!(
            "{endpoint} rejected {} spans: {}",
            p.rejected_spans,
            p.error_message
        ),
        _ => Ok(()),
    }
}

/// Where and how far back to read.
struct Window<'a> {
    repo: &'a str,
    length: TimeDelta,
    now: DateTime<Utc>,
}

/// The window's groups, finished or not.
fn window_groups(api: &dyn Api, window: &Window) -> Result<Vec<Group>> {
    let since = window.now - window.length;
    let runs = github::list_runs(api, window.repo, since, window.now)?;
    Ok(group::group_runs(runs))
}

/// Sends the group's finished, unsent runs, and its root once every run has finished, recording
/// them only after the sink accepts them. Returns whether there was anything to send.
fn send_group(
    api: &dyn Api,
    sink: &mut dyn Sink,
    state: &mut State,
    window: &Window,
    mut group: Group,
) -> Result<bool> {
    let root = format!("root/{}", group.trace_key());
    let with_root = group.completed() && !state.contains(&root);
    let fresh: HashSet<String> = group
        .runs
        .iter()
        .filter(|r| completed(r))
        .map(attempt_key)
        .filter(|k| !state.contains(k))
        .collect();
    if fresh.is_empty() && !with_root {
        return Ok(false);
    }
    let include = |run: &Run| fresh.contains(&attempt_key(run));
    for run in group.runs.iter_mut().filter(|r| include(r)) {
        run.jobs = github::list_jobs(api, window.repo, run.id, run.attempt)?;
    }
    sink.send(spans::build(window.repo, &group, &include, with_root))?;
    let mut keys: Vec<String> = fresh.into_iter().collect();
    if with_root {
        keys.push(root);
    }
    state.record(keys, window.now)?;
    Ok(true)
}

/// A collector or API outage fails every group the same way; stop instead of spending quota on each.
const MAX_CONSECUTIVE_FAILURES: usize = 3;

/// Sends every group, carrying on past one that fails so it cannot block newer ones. Returns how
/// many traces were sent to.
fn export(api: &dyn Api, sink: &mut dyn Sink, state: &mut State, window: &Window) -> Result<usize> {
    let mut sent = 0;
    let mut failures = Vec::new();
    let mut in_a_row = 0;
    for group in window_groups(api, window)? {
        let key = group.trace_key();
        match send_group(api, sink, state, window, group) {
            Ok(true) => {
                sent += 1;
                in_a_row = 0;
            }
            Ok(false) => {}
            Err(e) => {
                failures.push(format!("{key}: {e:#}"));
                in_a_row += 1;
                if in_a_row == MAX_CONSECUTIVE_FAILURES {
                    break;
                }
            }
        }
    }
    if let Some(first) = failures.first() {
        bail!(
            "sent {sent} traces; {} failed, first: {first}",
            failures.len()
        );
    }
    Ok(sent)
}

fn default_state(repo: &str) -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CACHE_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set; pass --state")?)
            .join(".cache"),
    };
    Ok(base
        .join("ci-trace")
        .join(format!("{}.json", repo.replace('/', "_"))))
}

fn print_report(api: &dyn Api, window: &Window, event: Option<&str>, top: usize) -> Result<()> {
    let mut groups = window_groups(api, window)?;
    groups.retain(|g| g.completed() && event.is_none_or(|e| g.event() == e));
    for run in groups.iter_mut().flat_map(|g| &mut g.runs) {
        run.jobs = github::list_jobs(api, window.repo, run.id, run.attempt)?;
    }
    println!(
        "{}: {} finished traces in the last {} h",
        window.repo,
        groups.len(),
        window.length.num_hours()
    );
    print!("{}", report::render(&groups, top));
    Ok(())
}

fn run(options: Options) -> Result<()> {
    let repo = options.repo.as_str();
    if repo.split('/').filter(|part| !part.is_empty()).count() != 2 {
        bail!("--repo must be owner/name");
    }
    let api = github::GhCli;
    let window = Window {
        repo,
        length: TimeDelta::hours(options.since_hours),
        now: Utc::now(),
    };
    if options.report {
        return print_report(&api, &window, options.event.as_deref(), options.top);
    }
    let path = match options.state {
        Some(path) => path,
        None => default_state(repo)?,
    };
    let mut state = State::load(&path)?;
    let mut sink = Otlp {
        runtime: tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?,
        endpoint: options.endpoint,
    };
    let sent = export(&api, &mut sink, &mut state, &window)?;
    println!("sent {sent} traces");
    Ok(())
}

fn main() -> Result<()> {
    run(Options::parse())
}
