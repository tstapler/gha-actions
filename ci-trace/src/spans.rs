//! Turns a batch of runs into an OTLP span tree: commit, workflow run, job, then queue wait and
//! steps. Ids are derived from GitHub ids, so a run that shows up late joins the same trace.

use crate::github::{Job, Run};
use crate::group::Group;
use chrono::{DateTime, TimeDelta, Utc};
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{
    span::SpanKind, status::StatusCode, ResourceSpans, ScopeSpans, Span, Status,
};
use sha2::{Digest, Sha256};

const SERVICE_NAME: &str = "github-actions";

struct Tree {
    trace_id: Vec<u8>,
    spans: Vec<Span>,
}

struct Spec<'a> {
    key: String,
    name: String,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    failed: bool,
    attributes: &'a [KeyValue],
}

fn hash(text: &str, len: usize) -> Vec<u8> {
    Sha256::digest(text.as_bytes())[..len].to_vec()
}

fn nanos(at: DateTime<Utc>) -> u64 {
    at.timestamp_nanos_opt().unwrap_or_default().max(0) as u64
}

fn text(key: &str, value: impl Into<String>) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        }),
        ..Default::default()
    }
}

pub fn failed(conclusion: Option<&str>) -> bool {
    matches!(
        conclusion,
        Some("failure" | "timed_out" | "startup_failure")
    )
}

/// The start and end of a job or step that really ran. GitHub lists skipped ones, and ones ending
/// before they start, with no real duration.
pub fn ran(
    conclusion: Option<&str>,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    match (conclusion, start, end) {
        (Some("skipped"), _, _) => None,
        (_, Some(start), Some(end)) if end >= start => Some((start, end)),
        _ => None,
    }
}

/// GitHub gives a job reused by a re-run a new id, a later `created_at` and its original times.
const REUSED_AFTER: TimeDelta = TimeDelta::seconds(60);

/// When a job of this attempt ran: not cancelled before reaching a runner, and not carried over
/// from an earlier attempt.
pub fn job_times(job: &Job) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let (start, end) = ran(job.conclusion.as_deref(), job.started, job.completed)?;
    let never_started = job.conclusion.as_deref() == Some("cancelled")
        && job.runner_name.as_deref().unwrap_or_default().is_empty();
    let reused = job.created.is_some_and(|c| c - start > REUSED_AFTER);
    (!never_started && !reused).then_some((start, end))
}

/// The last job's completion: a run's `updated_at` can move long after the work ended.
fn run_end(run: &Run) -> DateTime<Utc> {
    run.jobs
        .iter()
        .filter_map(job_times)
        .map(|(_, end)| end)
        .max()
        .unwrap_or(run.updated)
}

impl Tree {
    fn span_id(&self, key: &str) -> Vec<u8> {
        hash(&format!("{:x?}/{key}", self.trace_id), 8)
    }

    fn add(&mut self, parent: &[u8], spec: Spec) -> Vec<u8> {
        let span_id = self.span_id(&spec.key);
        let code = if spec.failed {
            StatusCode::Error
        } else {
            StatusCode::Ok
        };
        self.spans.push(Span {
            trace_id: self.trace_id.clone(),
            span_id: span_id.clone(),
            parent_span_id: parent.to_vec(),
            name: spec.name,
            kind: SpanKind::Internal as i32,
            start_time_unix_nano: nanos(spec.start),
            end_time_unix_nano: nanos(spec.end.max(spec.start)),
            attributes: spec.attributes.to_vec(),
            status: Some(Status {
                code: code as i32,
                ..Default::default()
            }),
            ..Default::default()
        });
        span_id
    }

    fn add_run(&mut self, parent: &[u8], run: &Run, common: &[KeyValue]) {
        let name = run.name.clone().unwrap_or_else(|| "workflow".into());
        let mut attributes = vec![
            text("cicd.pipeline.name", &name),
            text("cicd.pipeline.run.id", run.id.to_string()),
            text("cicd.pipeline.run.attempt", run.attempt.to_string()),
            text(
                "cicd.pipeline.result",
                run.conclusion.clone().unwrap_or_default(),
            ),
            text("cicd.pipeline.run.url.full", &run.url),
        ];
        attributes.extend_from_slice(common);
        let id = self.add(
            parent,
            Spec {
                key: format!("run/{}/{}", run.id, run.attempt),
                name: name.clone(),
                start: run.started,
                end: run_end(run),
                failed: failed(run.conclusion.as_deref()),
                attributes: &attributes,
            },
        );
        for job in &run.jobs {
            self.add_job(&id, &name, job);
        }
    }

    fn add_job(&mut self, parent: &[u8], workflow: &str, job: &Job) {
        let Some((start, end)) = job_times(job) else {
            return;
        };
        let attributes = vec![
            text("cicd.pipeline.name", workflow),
            text("cicd.pipeline.task.name", &job.name),
            text(
                "cicd.pipeline.task.run.result",
                job.conclusion.clone().unwrap_or_default(),
            ),
            text(
                "cicd.pipeline.task.run.url.full",
                job.url.clone().unwrap_or_default(),
            ),
        ];
        let key = format!("job/{}", job.id);
        let id = self.add(
            parent,
            Spec {
                key: key.clone(),
                name: job.name.clone(),
                start,
                end,
                failed: failed(job.conclusion.as_deref()),
                attributes: &attributes,
            },
        );
        if let Some(created) = job.created.filter(|c| start - *c >= TimeDelta::seconds(1)) {
            self.add(
                parent,
                Spec {
                    key: format!("{key}/queued"),
                    name: format!("queued: {}", job.name),
                    start: created,
                    end: start,
                    failed: false,
                    attributes: &attributes,
                },
            );
        }
        for step in &job.steps {
            let conclusion = step.conclusion.as_deref();
            let Some((start, end)) = ran(conclusion, step.started, step.completed) else {
                continue;
            };
            if !failed(conclusion) && end - start < TimeDelta::seconds(1) {
                continue;
            }
            let mut with_step = attributes.clone();
            with_step.push(text("cicd.pipeline.task.step.name", &step.name));
            self.add(
                &id,
                Spec {
                    key: format!("{key}/step/{}", step.number),
                    name: step.name.clone(),
                    start,
                    end,
                    failed: failed(conclusion),
                    attributes: &with_step,
                },
            );
        }
    }
}

/// The span covering every run of the commit, sent with the first runs of its trace.
fn root_spec<'a>(group: &Group, attributes: &'a [KeyValue]) -> Spec<'a> {
    // A re-run keeps its original `created_at`, so the trace starts when the attempts did.
    let start = group
        .runs
        .iter()
        .map(|r| r.started)
        .min()
        .unwrap_or_else(|| group.created());
    Spec {
        key: "root".into(),
        name: format!("{} {} {:.9}", group.event(), group.branch(), group.sha()),
        start,
        end: group.runs.iter().map(run_end).max().unwrap_or(start),
        failed: group.runs.iter().any(|r| failed(r.conclusion.as_deref())),
        attributes,
    }
}

/// The OTLP payload for the runs of `group` that `include` accepts. `group` must hold at least one
/// run. The root covers every run of the group; without `with_root` it is sent earlier or later.
pub fn build(
    repo: &str,
    group: &Group,
    include: &dyn Fn(&Run) -> bool,
    with_root: bool,
) -> ResourceSpans {
    let mut tree = Tree {
        trace_id: hash(&format!("{repo}/{}", group.trace_key()), 16),
        spans: Vec::new(),
    };
    let common = [
        text("cicd.event", group.event()),
        text("vcs.ref.head.name", group.branch()),
        text("vcs.ref.head.revision", group.sha()),
    ];
    let root = if with_root {
        tree.add(&[], root_spec(group, &common))
    } else {
        tree.span_id("root")
    };
    for run in group.runs.iter().filter(|r| include(r)) {
        tree.add_run(&root, run, &common);
    }
    ResourceSpans {
        resource: Some(Resource {
            attributes: vec![
                text("service.name", SERVICE_NAME),
                text("vcs.repository.name", repo),
            ],
            ..Default::default()
        }),
        scope_spans: vec![ScopeSpans {
            spans: tree.spans,
            ..Default::default()
        }],
        ..Default::default()
    }
}
