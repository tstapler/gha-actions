//! The parts of the GitHub Actions REST API this tool reads.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{de::DeserializeOwned, Deserialize};
use std::collections::HashSet;
use std::process::Command;

const PER_PAGE: usize = 100;
/// GitHub returns at most this many runs for a filtered listing.
const LISTING_CAP: u64 = 1000;

/// Fetches one REST path and returns the response body.
pub trait Api {
    fn get(&self, path: &str) -> Result<Vec<u8>>;
}

/// Reads GitHub through `gh api`, so this tool never handles a token.
pub struct GhCli;

impl Api for GhCli {
    fn get(&self, path: &str) -> Result<Vec<u8>> {
        let out = Command::new("gh")
            .args(["api", path])
            .output()
            .context("run gh")?;
        if !out.status.success() {
            bail!(
                "gh api {path}: {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(out.stdout)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Run {
    pub id: u64,
    #[serde(rename = "run_attempt")]
    pub attempt: u32,
    #[serde(default)]
    pub name: Option<String>,
    pub event: String,
    #[serde(rename = "head_branch")]
    pub branch: Option<String>,
    #[serde(rename = "head_sha")]
    pub sha: String,
    pub status: String,
    pub conclusion: Option<String>,
    #[serde(rename = "html_url")]
    pub url: String,
    #[serde(rename = "created_at")]
    pub created: DateTime<Utc>,
    #[serde(rename = "run_started_at")]
    pub started: DateTime<Utc>,
    #[serde(rename = "updated_at")]
    pub updated: DateTime<Utc>,
    #[serde(skip)]
    pub jobs: Vec<Job>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub conclusion: Option<String>,
    #[serde(rename = "html_url")]
    pub url: Option<String>,
    #[serde(rename = "created_at")]
    pub created: Option<DateTime<Utc>>,
    #[serde(rename = "started_at")]
    pub started: Option<DateTime<Utc>>,
    #[serde(rename = "completed_at")]
    pub completed: Option<DateTime<Utc>>,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Empty when the job was cancelled before a runner took it.
    #[serde(default)]
    pub runner_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Step {
    pub number: u32,
    pub name: String,
    pub conclusion: Option<String>,
    #[serde(rename = "started_at")]
    pub started: Option<DateTime<Utc>>,
    #[serde(rename = "completed_at")]
    pub completed: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct RunPage {
    total_count: u64,
    workflow_runs: Vec<Run>,
}

#[derive(Deserialize)]
struct JobPage {
    jobs: Vec<Job>,
}

fn get_json<T: DeserializeOwned>(api: &dyn Api, path: &str) -> Result<T> {
    serde_json::from_slice(&api.get(path)?).with_context(|| format!("decode {path}"))
}

/// The listing is cut into slices of this length, so a long window stays under the cap.
const SLICE: TimeDelta = TimeDelta::hours(24);

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
        .replace(':', "%3A")
}

/// Every run of `repo` created between `since` and `now` (or later), each once.
pub fn list_runs(
    api: &dyn Api,
    repo: &str,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Vec<Run>> {
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    let mut from = since;
    loop {
        let to = from + SLICE;
        let created = if to < now {
            format!("{}..{}", stamp(from), stamp(to))
        } else {
            format!("%3E%3D{}", stamp(from))
        };
        // Newest first: a run created between two page requests shifts one onto the next page.
        for run in list_slice(api, repo, &created)? {
            if seen.insert(run.id) {
                all.push(run);
            }
        }
        if to >= now {
            return Ok(all);
        }
        from = to;
    }
}

fn list_slice(api: &dyn Api, repo: &str, created: &str) -> Result<Vec<Run>> {
    let mut all = Vec::new();
    for page in 1.. {
        let path =
            format!("repos/{repo}/actions/runs?created={created}&per_page={PER_PAGE}&page={page}");
        let body: RunPage = get_json(api, &path)?;
        if body.total_count > LISTING_CAP {
            bail!(
                "{} runs in one day is over GitHub's {LISTING_CAP}-run listing cap",
                body.total_count
            );
        }
        let last = body.workflow_runs.len() < PER_PAGE;
        all.extend(body.workflow_runs);
        if last {
            break;
        }
    }
    Ok(all)
}

/// The jobs of one attempt of a run. Naming the attempt keeps a re-run that starts mid-export from
/// being recorded as the attempt that was listed.
pub fn list_jobs(api: &dyn Api, repo: &str, run_id: u64, attempt: u32) -> Result<Vec<Job>> {
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    for page in 1.. {
        let path = format!(
            "repos/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page={PER_PAGE}&page={page}"
        );
        let body: JobPage = get_json(api, &path)?;
        let last = body.jobs.len() < PER_PAGE;
        all.extend(body.jobs.into_iter().filter(|j| seen.insert(j.id)));
        if last {
            break;
        }
    }
    Ok(all)
}
