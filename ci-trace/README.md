# ci-trace

Sends GitHub Actions timings to an OTLP collector as traces, so a whole PR run shows as one trace in Tempo, Jaeger or any OTLP backend.

It runs on your machine, not in CI: it reads runs through `gh api` and pushes to a collector you can reach. Use [`otel-trace`](../otel-trace/action.yml) instead when GitHub's runners can reach the collector.

```sh
cargo install --locked --git https://github.com/tstapler/gha-actions ci-trace
ci-trace --repo owner/name                       # send finished runs from the last 24 h
ci-trace --repo owner/name --report --event pull_request   # print the slowest jobs, queue waits and steps
```

Requirements: an authenticated `gh`, and for export an OTLP **gRPC** endpoint (`--endpoint`, default `http://localhost:4317`, no TLS).

## What is in a trace

One trace per commit for `push` and `pull_request` events, and one per scheduled, dispatched or `workflow_run` run:

```
pull_request my-branch 1a2b3c4d
  Bazel                      workflow run
    queued: bazel            wait for a runner
    bazel                    job
      Build and test         step (steps under 1 s are left out unless they failed)
```

`service.name` is `github-actions`. In TraceQL: `{resource.service.name="github-actions" && name="bazel"}`.

## Sending once

A run is sent when it completes; the commit's root span follows once every listed run has. Each run attempt is recorded in `~/.cache/ci-trace/<owner>_<name>.json` once the collector accepts it, so a run that appears later joins the same trace. A collector accepting spans does not prove the backend stored them: if the backend lost data, delete the state file to send the window again. Three failures in a row end an invocation.

To keep it current, run it on a timer with the default 24-hour window; already-sent runs cost only the listing calls.

Known gaps: not sent are a run still unfinished when it leaves the window, a re-run of a run created before the window, and an attempt replaced by a re-run before the next invocation. The root span is sent once, so a run that arrives after it does not change its end time or status: search failed runs, not only failed roots.
