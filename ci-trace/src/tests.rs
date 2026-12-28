use super::*;
use opentelemetry_proto::tonic::trace::v1::{status::StatusCode, Span};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashSet;

/// Serves canned pages, filters nothing, and records the paths asked for.
#[derive(Default)]
struct Fake {
    runs: RefCell<Vec<Value>>,
    jobs: Vec<Value>,
    asked: RefCell<Vec<String>>,
}

impl Api for Fake {
    fn get(&self, path: &str) -> Result<Vec<u8>> {
        self.asked.borrow_mut().push(path.to_string());
        let page: usize = path.rsplit("page=").next().unwrap().parse()?;
        let slice = |items: &[Value]| {
            items
                .iter()
                .skip((page - 1) * 100)
                .take(100)
                .cloned()
                .collect::<Vec<_>>()
        };
        let runs = self.runs.borrow();
        let body = if path.contains("/jobs?") {
            json!({ "jobs": slice(&self.jobs) })
        } else {
            json!({ "total_count": runs.len(), "workflow_runs": slice(&runs) })
        };
        Ok(serde_json::to_vec(&body)?)
    }
}

fn fake(runs: Vec<Value>, jobs: Vec<Value>) -> Fake {
    Fake {
        runs: RefCell::new(runs),
        jobs,
        ..Default::default()
    }
}

fn at(second: u32) -> String {
    format!("2026-12-28T12:{:02}:{:02}Z", second / 60, second % 60)
}

fn time(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn run_json(id: u64, event: &str, sha: &str, status: &str) -> Value {
    json!({
        "id": id, "run_attempt": 1, "name": format!("W{id}"), "event": event,
        "head_branch": "feat", "head_sha": sha, "status": status,
        "conclusion": if status == "completed" { json!("success") } else { Value::Null },
        "html_url": "u", "created_at": at(0), "run_started_at": at(0), "updated_at": at(3000)
    })
}

fn job_json(id: u64, conclusion: &str, runner: &str, created: u32) -> Value {
    json!({
        "id": id, "name": "build", "conclusion": conclusion, "html_url": "u",
        "runner_name": runner,
        "created_at": at(created), "started_at": at(20), "completed_at": at(100),
        "steps": [
            {"number": 1, "name": "compile", "conclusion": conclusion, "started_at": at(20), "completed_at": at(90)},
            {"number": 2, "name": "instant", "conclusion": "success", "started_at": at(90), "completed_at": at(90)},
            {"number": 3, "name": "skipped", "conclusion": "skipped", "started_at": at(90), "completed_at": at(95)}
        ]
    })
}

fn groups(runs: Vec<Value>) -> Vec<Group> {
    group::group_runs(
        runs.into_iter()
            .map(|r| serde_json::from_value(r).unwrap())
            .collect(),
    )
}

fn group_with_jobs(jobs: Vec<Value>) -> Group {
    let mut group = groups(vec![run_json(1, "pull_request", "abc", "completed")]).remove(0);
    group.runs[0].jobs = jobs
        .into_iter()
        .map(|j| serde_json::from_value(j).unwrap())
        .collect();
    group
}

fn window(hours: i64) -> Window<'static> {
    Window {
        repo: "o/r",
        length: TimeDelta::hours(hours),
        now: time("2026-12-28T13:00:00Z"),
    }
}

#[derive(Default)]
struct Collect {
    sent: Vec<ResourceSpans>,
    refuse: usize,
}

impl Sink for Collect {
    fn send(&mut self, spans: ResourceSpans) -> Result<()> {
        if self.refuse > 0 {
            self.refuse -= 1;
            bail!("collector refused");
        }
        self.sent.push(spans);
        Ok(())
    }
}

fn state_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ci-trace-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("state.json")
}

fn spans_of(payload: &ResourceSpans) -> &[Span] {
    &payload.scope_spans[0].spans
}

fn names(payload: &ResourceSpans) -> Vec<&str> {
    spans_of(payload).iter().map(|s| s.name.as_str()).collect()
}

/// One invocation, loading the state file afresh as a new process would.
fn invoke(api: &Fake, sink: &mut Collect, path: &std::path::Path) -> Result<usize> {
    export(api, sink, &mut State::load(path).unwrap(), &window(2))
}

#[test]
fn shares_a_trace_per_commit_except_for_scheduled_runs() {
    let got = groups(vec![
        run_json(1, "pull_request", "a", "completed"),
        run_json(2, "pull_request", "a", "completed"),
        run_json(3, "push", "a", "completed"),
        run_json(4, "schedule", "a", "completed"),
        run_json(5, "schedule", "a", "completed"),
    ]);
    let keys: Vec<String> = got.iter().map(Group::trace_key).collect();
    assert_eq!(keys, ["a/pull_request", "a/push", "run/4", "run/5"]);
}

#[test]
fn builds_a_tree_with_queue_wait_and_only_steps_worth_seeing() {
    let mut group = group_with_jobs(vec![job_json(7, "failure", "r1", 0)]);
    group.runs[0].conclusion = Some("failure".into());
    let payload = spans::build("o/r", &group, &|_| true, true);
    let spans = spans_of(&payload);
    let by_name = |name: &str| spans.iter().find(|s| s.name == name).unwrap();
    assert_eq!(
        names(&payload),
        [
            "pull_request feat abc",
            "W1",
            "build",
            "queued: build",
            "compile"
        ]
    );
    assert!(spans[0].parent_span_id.is_empty());
    assert_eq!(by_name("build").parent_span_id, by_name("W1").span_id);
    assert_eq!(by_name("compile").parent_span_id, by_name("build").span_id);
    assert_eq!(
        by_name("compile").status.as_ref().unwrap().code,
        StatusCode::Error as i32
    );
    // The root ends with the last job, not at the run's later `updated_at`.
    assert_eq!(
        spans[0].end_time_unix_nano,
        by_name("build").end_time_unix_nano
    );
    let ids: HashSet<&[u8]> = spans.iter().map(|s| s.span_id.as_slice()).collect();
    assert_eq!(ids.len(), spans.len());
}

#[test]
fn drops_jobs_that_never_started_or_were_reused_by_a_rerun() {
    let group = group_with_jobs(vec![
        job_json(1, "cancelled", "", 0),
        job_json(2, "success", "r1", 900),
    ]);
    assert_eq!(
        names(&spans::build("o/r", &group, &|_| true, true)),
        ["pull_request feat abc", "W1"]
    );
    let cancelled_midway = group_with_jobs(vec![job_json(3, "cancelled", "r1", 0)]);
    assert!(names(&spans::build("o/r", &cancelled_midway, &|_| true, true)).contains(&"build"));
    assert!(!report::render(&[cancelled_midway], 5).contains("W1 / build"));
}

#[test]
fn a_late_run_and_a_rerun_join_the_trace_without_resending_anything() {
    let api = fake(vec![run_json(1, "push", "a", "completed")], vec![]);
    let path = state_path("late");
    let mut sink = Collect::default();
    assert_eq!(invoke(&api, &mut sink, &path).unwrap(), 1);
    assert_eq!(invoke(&api, &mut sink, &path).unwrap(), 0);
    api.runs
        .borrow_mut()
        .push(run_json(2, "push", "a", "completed"));
    assert_eq!(invoke(&api, &mut sink, &path).unwrap(), 1);
    api.runs.borrow_mut()[0]["run_attempt"] = json!(2);
    assert_eq!(invoke(&api, &mut sink, &path).unwrap(), 1);
    let sent: Vec<Vec<&str>> = sink.sent.iter().map(names).collect();
    assert_eq!(sent, [vec!["push feat a", "W1"], vec!["W2"], vec!["W1"]]);
    let root = &spans_of(&sink.sent[0])[0];
    for later in &sink.sent[1..] {
        assert_eq!(spans_of(later)[0].trace_id, root.trace_id);
        assert_eq!(spans_of(later)[0].parent_span_id, root.span_id);
    }
    assert!(api
        .asked
        .borrow()
        .iter()
        .any(|p| p.contains("/runs/1/attempts/2/jobs?")));
}

#[test]
fn a_finished_run_is_sent_while_another_runs_and_the_root_follows() {
    let api = fake(
        vec![
            run_json(1, "push", "a", "completed"),
            run_json(2, "push", "a", "waiting"),
        ],
        vec![],
    );
    let path = state_path("waits");
    let mut sink = Collect::default();
    assert_eq!(invoke(&api, &mut sink, &path).unwrap(), 1);
    assert_eq!(invoke(&api, &mut sink, &path).unwrap(), 0);
    api.runs.borrow_mut()[1] = run_json(2, "push", "a", "completed");
    assert_eq!(invoke(&api, &mut sink, &path).unwrap(), 1);
    assert_eq!(names(&sink.sent[0]), ["W1"]);
    assert_eq!(names(&sink.sent[1]), ["push feat a", "W2"]);
    let root = &spans_of(&sink.sent[1])[0];
    assert_eq!(spans_of(&sink.sent[0])[0].parent_span_id, root.span_id);
}

#[test]
fn an_outage_stops_after_a_few_failures() {
    let api = fake(
        (1..=10)
            .map(|i| run_json(i, "push", &i.to_string(), "completed"))
            .collect(),
        vec![],
    );
    let mut sink = Collect {
        refuse: 100,
        ..Default::default()
    };
    let error = invoke(&api, &mut sink, &state_path("outage"))
        .unwrap_err()
        .to_string();
    assert!(error.starts_with("sent 0 traces; 3 failed"), "{error}");
    assert_eq!(sink.refuse, 97);
}

#[test]
fn a_refused_trace_is_retried_and_does_not_block_the_next() {
    let api = fake(
        vec![
            run_json(1, "push", "a", "completed"),
            run_json(2, "push", "b", "completed"),
        ],
        vec![],
    );
    let path = state_path("refused");
    let mut sink = Collect {
        refuse: 1,
        ..Default::default()
    };
    let error = invoke(&api, &mut sink, &path).unwrap_err().to_string();
    assert!(error.starts_with("sent 1 traces; 1 failed"), "{error}");
    assert_eq!(invoke(&api, &mut sink, &path).unwrap(), 1);
    assert_eq!(names(&sink.sent[1]), ["push feat a", "W1"]);
}

#[test]
fn a_short_window_does_not_forget_older_entries() {
    let path = state_path("retention");
    let mut state = State::load(&path).unwrap();
    let now = window(1).now;
    state
        .record(vec!["old".into()], now - TimeDelta::days(100))
        .unwrap();
    state.record(vec!["new".into()], now).unwrap();
    assert!(state.contains("old"));
    state.record(vec![], now + TimeDelta::days(30)).unwrap();
    assert!(!state.contains("old") && state.contains("new"));
}

#[test]
fn reads_every_page_once_and_slices_long_windows() {
    let many = |n: u64| {
        (0..n)
            .map(|i| run_json(i, "push", "a", "completed"))
            .collect::<Vec<_>>()
    };
    let now = window(1).now;
    let mut runs = many(150);
    runs.push(runs[0].clone()); // what a page shift returns
    let api = fake(runs, vec![]);
    let got = github::list_runs(&api, "o/r", now - TimeDelta::hours(30), now).unwrap();
    assert_eq!(got.len(), 150);
    let asked = api.asked.borrow();
    assert_eq!(asked.len(), 4);
    assert!(asked[0].contains("created=2026-12-27T07%3A00%3A00Z..2026-12-28T07%3A00%3A00Z"));
    assert!(asked[2].contains("created=%3E%3D2026-12-28T07%3A00%3A00Z"));
    drop(asked);
    let err = github::list_runs(&fake(many(1001), vec![]), "o/r", now, now).unwrap_err();
    assert!(err.to_string().contains("listing cap"), "{err}");
}

#[test]
fn a_rerun_trace_starts_when_the_attempt_did() {
    let mut group = group_with_jobs(vec![]);
    group.runs[0].started = time("2026-12-28T12:30:00Z");
    let payload = spans::build("o/r", &group, &|_| true, true);
    let want = time("2026-12-28T12:30:00Z").timestamp_nanos_opt().unwrap() as u64;
    assert_eq!(spans_of(&payload)[0].start_time_unix_nano, want);
}

#[test]
fn report_ranks_by_median_and_counts_queue_wait() {
    let text = report::render(&[group_with_jobs(vec![job_json(7, "success", "r1", 0)])], 1);
    assert!(
        text.contains("     80s      80s     1  W1 / build"),
        "{text}"
    );
    assert!(
        text.contains("     20s      20s     1  W1 / build"),
        "{text}"
    );
    assert!(
        text.contains("     70s      70s     1  W1 / build / compile"),
        "{text}"
    );
}
