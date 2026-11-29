//! The Paddock dashboard: a self-contained HTML page plus a small JSON API
//! for queue status, wait-time stats, token usage, and job cancellation.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::state::AppState;

/// The dashboard's self-contained HTML page (no external assets).
const DASHBOARD_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Paddock dashboard</title>
<style>
  :root { color-scheme: dark; }
  * { box-sizing: border-box; }
  body { margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: #0d1117; color: #e6edf3; }
  header { display: flex; justify-content: space-between; align-items: baseline; padding: 16px 24px; border-bottom: 1px solid #21262d; }
  h1 { font-size: 20px; margin: 0; }
  #updated { color: #8b949e; font-size: 13px; }
  main { padding: 24px; max-width: 1400px; margin: 0 auto; }
  .cards { display: grid; grid-template-columns: repeat(auto-fit, minmax(140px, 1fr)); gap: 12px; margin-bottom: 24px; }
  .card { background: #161b22; border: 1px solid #21262d; border-radius: 12px; padding: 16px; }
  .card .label { color: #8b949e; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; }
  .card .value { font-size: 28px; font-weight: 600; margin-top: 4px; font-variant-numeric: tabular-nums; }
  table { width: 100%; border-collapse: collapse; font-size: 14px; }
  th, td { text-align: left; padding: 8px 10px; border-bottom: 1px solid #21262d; }
  th { color: #8b949e; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; font-weight: 600; }
  td.num, th.num { text-align: right; font-variant-numeric: tabular-nums; }
  section { background: #161b22; border: 1px solid #21262d; border-radius: 12px; padding: 16px 20px; margin-bottom: 20px; overflow-x: auto; }
  h2 { font-size: 15px; margin: 0 0 12px; color: #c9d1d9; }
  .pill { display: inline-block; background: #1f6feb; color: #fff; border-radius: 99px; padding: 1px 8px; font-size: 11px; margin-left: 6px; }
  .empty { color: #8b949e; padding: 16px 0; text-align: center; }
  button.cancel { background: #da3633; color: #fff; border: none; border-radius: 6px; padding: 6px 12px; cursor: pointer; font-size: 13px; }
  button.cancel:hover { background: #f85149; }
  button.cancel:disabled { background: #30363d; color: #8b949e; cursor: not-allowed; }
  .error-banner { background: #2d1c1c; border: 1px solid #da3633; color: #ffa198; border-radius: 10px; padding: 10px 14px; margin-bottom: 16px; display: none; }
</style>
</head>
<body>
<header>
  <h1>Paddock <span style="color:#8b949e;font-weight:400">dashboard</span></h1>
  <div id="updated">loading…</div>
</header>
<main>
  <div id="error-banner" class="error-banner"></div>
  <div class="cards">
    <div class="card"><div class="label">Waiting</div><div class="value" id="card-waiting">–</div></div>
    <div class="card"><div class="label">Active</div><div class="value" id="card-active">–</div></div>
    <div class="card"><div class="label">Avg wait</div><div class="value" id="card-avg-wait">–</div></div>
    <div class="card"><div class="label">Prompt tokens</div><div class="value" id="card-prompt">–</div></div>
    <div class="card"><div class="label">Completion tokens</div><div class="value" id="card-completion">–</div></div>
  </div>

  <section>
    <h2>Queues</h2>
    <table>
      <thead><tr>
        <th>Backend</th><th>Model</th>
        <th class="num">Waiting</th><th class="num">Active</th>
        <th class="num">Enqueued</th><th class="num">Served</th><th class="num">Cancelled</th>
        <th class="num">Avg wait</th><th class="num">Max wait</th>
      </tr></thead>
      <tbody id="queues-body"></tbody>
    </table>
  </section>

  <section>
    <h2>Waiting jobs</h2>
    <table>
      <thead><tr>
        <th>ID</th><th>Backend</th><th>Model</th>
        <th class="num">Age</th><th class="num">Deadline in</th><th></th>
      </tr></thead>
      <tbody id="jobs-body"></tbody>
    </table>
  </section>

  <section>
    <h2>Token usage</h2>
    <table>
      <thead><tr>
        <th>Backend</th><th>Model</th>
        <th class="num">Prompt</th><th class="num">Completion</th><th class="num">Total</th><th class="num">Requests</th>
      </tr></thead>
      <tbody id="usage-body"></tbody>
    </table>
  </section>
</main>
<script>
"use strict";

const $ = (id) => document.getElementById(id);

function fmtMs(ms) {
  if (ms == null || isNaN(ms)) return "–";
  if (ms < 1000) return ms.toFixed(0) + " ms";
  if (ms < 60000) return (ms / 1000).toFixed(1) + " s";
  return Math.floor(ms / 60000) + " m " + Math.round((ms % 60000) / 1000) + " s";
}

function fmtInt(n) { return (n == null ? "–" : n.toLocaleString()); }

function showError(message) {
  const banner = $("error-banner");
  if (message) { banner.textContent = message; banner.style.display = "block"; }
  else { banner.style.display = "none"; }
}

function emptyRow(colspan, text) {
  const tr = document.createElement("tr");
  const td = document.createElement("td");
  td.colSpan = colspan;
  td.className = "empty";
  td.textContent = text;
  tr.appendChild(td);
  return tr;
}

async function fetchJson(url, options) {
  const res = await fetch(url, options);
  if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
  return res.json();
}

async function refresh() {
  showError(null);
  try {
    const [queues, jobs, usage] = await Promise.all([
      fetchJson("/dashboard/api/queues"),
      fetchJson("/dashboard/api/jobs"),
      fetchJson("/dashboard/api/usage"),
    ]);

    const t = queues.totals;
    $("card-waiting").textContent = fmtInt(t.waiting);
    $("card-active").textContent = fmtInt(t.active);
    $("card-avg-wait").textContent = fmtMs(t.avg_wait_ms);
    $("card-prompt").textContent = fmtInt(usage.totals.prompt);
    $("card-completion").textContent = fmtInt(usage.totals.completion);

    const qb = $("queues-body"); qb.replaceChildren();
    if (!queues.queues.length) { qb.appendChild(emptyRow(9, "No queues yet (no requests observed since startup)")); }
    for (const q of queues.queues) {
      const tr = document.createElement("tr");
      const cells = [q.backend, q.model];
      for (const text of cells) {
        const td = document.createElement("td");
        td.textContent = text;
        tr.appendChild(td);
      }
      for (const val of [q.waiting, q.active, q.enqueued, q.served, q.cancelled]) {
        const td = document.createElement("td");
        td.className = "num";
        td.textContent = fmtInt(val);
        tr.appendChild(td);
      }
      for (const val of [fmtMs(q.avg_wait_ms), fmtMs(q.max_wait_ms)]) {
        const td = document.createElement("td");
        td.className = "num";
        td.textContent = val;
        tr.appendChild(td);
      }
      qb.appendChild(tr);
    }

    const jb = $("jobs-body"); jb.replaceChildren();
    if (!jobs.jobs.length) { jb.appendChild(emptyRow(6, "No jobs waiting")); }
    for (const j of jobs.jobs) {
      const tr = document.createElement("tr");
      for (const text of [String(j.id), j.backend, j.model]) {
        const td = document.createElement("td");
        td.textContent = text;
        tr.appendChild(td);
      }
      for (const val of [fmtMs(j.age_ms), fmtMs(j.remaining_ms)]) {
        const td = document.createElement("td");
        td.className = "num";
        td.textContent = val;
        tr.appendChild(td);
      }
      const td = document.createElement("td");
      const btn = document.createElement("button");
      btn.className = "cancel";
      btn.textContent = "Cancel";
      btn.addEventListener("click", () => cancelJob(j.id, btn));
      td.appendChild(btn);
      tr.appendChild(td);
      jb.appendChild(tr);
    }

    const ub = $("usage-body"); ub.replaceChildren();
    if (!usage.per_model.length) { ub.appendChild(emptyRow(6, "No token usage recorded yet")); }
    for (const u of usage.per_model) {
      const tr = document.createElement("tr");
      for (const text of [u.backend, u.model]) {
        const td = document.createElement("td");
        td.textContent = text;
        tr.appendChild(td);
      }
      for (const val of [fmtInt(u.prompt), fmtInt(u.completion), fmtInt(u.total), fmtInt(u.requests)]) {
        const td = document.createElement("td");
        td.className = "num";
        td.textContent = val;
        tr.appendChild(td);
      }
      ub.appendChild(tr);
    }

    $("updated").textContent = "updated " + new Date().toLocaleTimeString();
  } catch (err) {
    showError("Could not reach the dashboard API: " + err.message);
    $("updated").textContent = "unreachable";
  }
}

async function cancelJob(id, button) {
  button.disabled = true;
  button.textContent = "Cancelling…";
  try {
    await fetchJson("/dashboard/api/jobs/" + encodeURIComponent(id), { method: "DELETE" });
  } catch (err) {
    showError("Cancel failed: " + err.message);
  } finally {
    button.disabled = false;
    button.textContent = "Cancel";
    refresh();
  }
}

refresh();
setInterval(refresh, 2000);
</script>
</body>
</html>
"#;

fn html_response() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(DASHBOARD_HTML))
        .expect("dashboard response")
}

pub async fn dashboard_page() -> Response {
    html_response()
}

/// Per-queue status and wait-time statistics.
pub async fn queues(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mut queues = Vec::new();
    for queue in state.all_queues() {
        let stats = queue.stats();
        queues.push(json!({
            "backend": stats.backend,
            "model": stats.model,
            "waiting": stats.waiting,
            "active": stats.active,
            "enqueued": stats.enqueued,
            "served": stats.served,
            "cancelled": stats.cancelled,
            "avg_wait_ms": stats.avg_wait_ms,
            "max_wait_ms": stats.max_wait_ms,
            "waits": stats.waits,
            "total_wait_ms": stats.total_wait_ms,
        }));
    }
    queues.sort_by(|a, b| {
        a["backend"]
            .as_str()
            .unwrap_or("")
            .cmp(b["backend"].as_str().unwrap_or(""))
    });

    let totals = queues.iter().fold(
        json!({
            "waiting": 0, "active": 0, "enqueued": 0, "served": 0,
            "cancelled": 0, "total_wait_ms": 0, "waits": 0,
        }),
        |mut acc, q| {
            for key in [
                "waiting",
                "active",
                "enqueued",
                "served",
                "cancelled",
                "waits",
            ] {
                let value = q[key].as_u64().unwrap_or(0);
                let current = acc[key].as_u64().unwrap_or(0);
                acc[key] = json!(current + value);
            }
            let total_wait = q["total_wait_ms"].as_u64().unwrap_or(0);
            let current_total = acc["total_wait_ms"].as_u64().unwrap_or(0);
            acc["total_wait_ms"] = json!(current_total + total_wait);
            acc
        },
    );
    let total_wait_ms = totals["total_wait_ms"].as_u64().unwrap_or(0) as f64;
    let total_waits = totals["waits"].as_u64().unwrap_or(0);
    let avg_wait_ms = if total_waits == 0 {
        0.0
    } else {
        total_wait_ms / total_waits as f64
    };
    let totals = json!({
        "waiting": totals["waiting"],
        "active": totals["active"],
        "enqueued": totals["enqueued"],
        "served": totals["served"],
        "cancelled": totals["cancelled"],
        "avg_wait_ms": avg_wait_ms,
        "total_wait_ms": totals["total_wait_ms"],
        "waits": totals["waits"],
    });

    Json(json!({ "queues": queues, "totals": totals }))
}

/// The currently waiting jobs (deque + dispatcher-waiting).
pub async fn jobs(State(state): State<Arc<AppState>>) -> Json<Value> {
    let now = std::time::Instant::now();
    let mut jobs = Vec::new();
    for (id, pending) in state.pending_jobs() {
        jobs.push(json!({
            "id": id,
            "backend": pending.backend,
            "model": pending.model,
            "age_ms": now.saturating_duration_since(pending.enqueued_at).as_millis(),
            "remaining_ms": pending.deadline.saturating_duration_since(now).as_millis(),
        }));
    }
    jobs.sort_by_key(|job| job["id"].as_u64().unwrap_or(0));

    Json(json!({ "jobs": jobs, "total": jobs.len() }))
}

/// Cancels a waiting job by id (admin action). The job's waiting client sees
/// a cancellation response.
pub async fn cancel_job(State(state): State<Arc<AppState>>, Path(id): Path<u64>) -> Response {
    match state.remove_waiting_job(id) {
        Some(pending) => {
            tracing::info!(
                id,
                backend = %pending.backend,
                model = %pending.model,
                "job cancelled by administrator"
            );
            pending.respond.complete(cancelled_response());
            Json(json!({ "status": "cancelled", "id": id })).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("no waiting job with id {id}") })),
        )
            .into_response(),
    }
}

/// Token usage recorded from queued responses.
pub async fn usage(State(state): State<Arc<AppState>>) -> Json<Value> {
    let (prompt, completion, per_model) = state.metrics.token_snapshot();
    let requests: u64 = per_model.iter().map(|(_, _, t)| t.requests).sum();
    let totals = json!({
        "prompt": prompt,
        "completion": completion,
        "total": prompt + completion,
        "requests": requests,
    });
    let mut models = Vec::new();
    for (backend, model, totals) in per_model {
        models.push(json!({
            "backend": backend,
            "model": model,
            "prompt": totals.prompt,
            "completion": totals.completion,
            "total": totals.prompt + totals.completion,
            "requests": totals.requests,
        }));
    }
    models.sort_by(|a, b| {
        a["backend"]
            .as_str()
            .unwrap_or("")
            .cmp(b["backend"].as_str().unwrap_or(""))
    });
    Json(json!({ "totals": totals, "per_model": models }))
}

/// 410 Gone for a job removed by an administrator.
fn cancelled_response() -> Response {
    crate::proxy::error_json(
        StatusCode::GONE,
        "request cancelled by administrator (queue management)",
    )
}
