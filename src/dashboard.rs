//! The Paddock dashboard: a self-contained HTML page plus a small JSON API
//! for queue status, wait-time stats, token usage, and job cancellation.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::{is_special_subject, AppState};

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
  header { display: flex; justify-content: space-between; align-items: center; gap: 16px; flex-wrap: wrap; padding: 16px 24px; border-bottom: 1px solid #21262d; }
  h1 { font-size: 20px; margin: 0; }
  .header-right { display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
  #updated { color: #8b949e; font-size: 13px; }
  #backend-health { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .health-pill { display: inline-flex; align-items: center; gap: 5px; border-radius: 99px; padding: 2px 10px; font-size: 12px; border: 1px solid #30363d; background: #161b22; color: #c9d1d9; }
  .health-pill.ok { border-color: #238636; color: #3fb950; }
  .health-pill.down { border-color: #da3633; color: #f85149; }
  .user-badge { font-size: 12px; color: #c9d1d9; background: #161b22; border: 1px solid #30363d; border-radius: 99px; padding: 3px 10px; }
  button.signout { background: transparent; color: #8b949e; border: 1px solid #30363d; border-radius: 6px; padding: 4px 10px; cursor: pointer; font-size: 12px; }
  button.signout:hover { color: #e6edf3; border-color: #8b949e; }
  button.key-copy { background: #238636; color: #fff; border: none; border-radius: 6px; padding: 6px 12px; cursor: pointer; font-size: 12px; margin-top: 8px; margin-right: 8px; }
  button.key-copy:hover { background: #2ea043; }
  button.user-pw { background: #30363d; color: #e6edf3; border: none; border-radius: 6px; padding: 4px 10px; cursor: pointer; font-size: 12px; margin-right: 6px; }
  button.user-pw:hover { background: #484f58; }
  main { padding: 24px; max-width: 1400px; margin: 0 auto; }
  .cards { display: grid; grid-template-columns: repeat(auto-fit, minmax(140px, 1fr)); gap: 12px; margin-bottom: 24px; }
  .card { background: #161b22; border: 1px solid #21262d; border-radius: 12px; padding: 16px; }
  .card .label { color: #8b949e; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; }
  .card .value { font-size: 28px; font-weight: 600; margin-top: 4px; font-variant-numeric: tabular-nums; }
  .card .hint { color: #6e7681; font-size: 11px; line-height: 1.4; margin-top: 6px; }
  table { width: 100%; border-collapse: collapse; font-size: 14px; }
  th, td { text-align: left; padding: 8px 10px; border-bottom: 1px solid #21262d; }
  th { color: #8b949e; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; font-weight: 600; }
  td.num, th.num { text-align: right; font-variant-numeric: tabular-nums; }
  section { background: #161b22; border: 1px solid #21262d; border-radius: 12px; padding: 16px 20px; margin-bottom: 20px; overflow-x: auto; }
  h2 { font-size: 15px; margin: 0 0 12px; color: #c9d1d9; }
  .seen {
  font-size: 11px;
  opacity: 0.75;
  margin-left: 6px;
}
.pill { display: inline-block; background: #1f6feb; color: #fff; border-radius: 99px; padding: 1px 8px; font-size: 11px; margin-left: 6px; }
  .empty { color: #8b949e; padding: 16px 0; text-align: center; }
  .user-create { display: flex; gap: 8px; margin-bottom: 12px; align-items: center; }
  .user-create input, .user-create select { background: #0d1117; border: 1px solid #30363d; border-radius: 8px; color: #e6edf3; padding: 8px 10px; font-size: 13px; font-family: inherit; outline: none; }
  .user-create input:focus, .user-create select:focus { border-color: #1f6feb; }
  .user-create input[type=text] { flex: 1; min-width: 140px; }
  .user-create input[type=password] { flex: 1; min-width: 120px; }
  button.user-add { background: #1f6feb; color: #fff; border: none; border-radius: 6px; padding: 8px 12px; cursor: pointer; font-size: 13px; }
  button.user-add:hover { background: #388bfd; }
  button.user-add:disabled { background: #30363d; color: #8b949e; cursor: not-allowed; }
  button.user-del { background: #da3633; color: #fff; border: none; border-radius: 6px; padding: 4px 10px; cursor: pointer; font-size: 12px; }
  button.user-del:hover { background: #f85149; }
  button.user-del:disabled { background: #30363d; color: #8b949e; cursor: not-allowed; }
  .key-secret { background: #0d1117; border: 1px solid #f85149; border-radius: 8px; padding: 12px 14px; margin-bottom: 12px; }
  .key-secret .key-secret-title { color: #f85149; font-size: 12px; font-weight: 700; text-transform: uppercase; letter-spacing: .04em; margin-bottom: 8px; }
  .key-secret input { width: 100%; background: #161b22; border: 1px solid #30363d; border-radius: 6px; color: #e6edf3; padding: 8px 10px; font-size: 13px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; outline: none; box-sizing: border-box; }
  .key-secret .key-note { color: #8b949e; font-size: 12px; margin-top: 8px; }
  button.key-add { background: #1f6feb; color: #fff; border: none; border-radius: 6px; padding: 8px 12px; cursor: pointer; font-size: 13px; }
  button.key-add:hover { background: #388bfd; }
  button.key-add:disabled { background: #30363d; color: #8b949e; cursor: not-allowed; }
  button.key-revoke { background: #da3633; color: #fff; border: none; border-radius: 6px; padding: 4px 10px; cursor: pointer; font-size: 12px; }
  button.key-revoke:hover { background: #f85149; }
  button.key-revoke:disabled { background: #30363d; color: #8b949e; cursor: not-allowed; }
  button.key-dismiss { background: transparent; color: #8b949e; border: 1px solid #30363d; border-radius: 6px; padding: 4px 10px; cursor: pointer; font-size: 12px; margin-top: 8px; }
  button.key-dismiss:hover { color: #e6edf3; border-color: #8b949e; }
  .keys-inmem { color: #d29922; background: #2a1e0b; border: 1px solid #7a5a1e; border-radius: 8px; padding: 8px 12px; font-size: 12px; margin-bottom: 12px; }
  td.role-cell select { background: #0d1117; border: 1px solid #30363d; border-radius: 6px; color: #e6edf3; padding: 4px 8px; font-size: 13px; font-family: inherit; }
  #users-status { min-height: 1em; }
  button.cancel { background: #da3633; color: #fff; border: none; border-radius: 6px; padding: 6px 12px; cursor: pointer; font-size: 13px; }
  button.cancel:hover { background: #f85149; }
  button.cancel:disabled { background: #30363d; color: #8b949e; cursor: not-allowed; }
  .error-banner { background: #2d1c1c; border: 1px solid #da3633; color: #ffa198; border-radius: 10px; padding: 10px 14px; margin-bottom: 16px; display: none; }
</style>
</head>
<body>
<header>
  <h1>Paddock <span style="color:#8b949e;font-weight:400">dashboard</span></h1>
  <div id="backend-health"></div>
  <div class="header-right">
    <span id="user-badge" class="user-badge" style="display:none"></span>
    <form id="logout-form" method="post" action="/dashboard/auth/logout" style="display:none;margin:0">
      <button type="submit" class="signout">Sign out</button>
    </form>
    <div id="updated">loading…</div>
  </div>
</header>
<main>
  <div id="error-banner" class="error-banner"></div>
  <div class="cards">
    <div class="card"><div class="label">Waiting</div><div class="value" id="card-waiting">–</div><div class="hint">requests queued for a free slot</div></div>
    <div class="card"><div class="label">Active</div><div class="value" id="card-active">–</div><div class="hint">requests flowing to a backend</div></div>
    <div class="card"><div class="label">Avg wait</div><div class="value" id="card-avg-wait">–</div><div class="hint">mean time spent in queue since startup</div></div>
    <div class="card"><div class="label">Prompt tokens</div><div class="value" id="card-prompt">–</div><div class="hint">tokens sent to the model (all requests)</div></div>
    <div class="card"><div class="label">Completion tokens</div><div class="value" id="card-completion">–</div><div class="hint">tokens the model generated (all requests)</div></div>
  </div>

  <section>
    <h2>Queues</h2>
    <table>
      <thead><tr>
        <th>Backend</th><th>Model</th>
        <th class="num">Waiting</th><th class="num">Active</th><th class="num">Limit</th>
        <th class="num">Enqueued</th><th class="num">Served</th><th class="num">Cancelled</th>
        <th class="num">Avg wait</th><th class="num">Max wait</th>
      </tr></thead>
      <tbody id="queues-body"></tbody>
    </table>
  </section>

  <section id="concurrency-section">
    <h2>Model concurrency <span class="pill" id="concurrency-role-pill" style="display:none">operator</span></h2>
    <div class="hint" id="concurrency-summary" style="margin-bottom:10px"></div>
    <form id="concurrency-form" class="user-create" style="display:none">
      <input id="concurrency-model" type="text" placeholder="model name (e.g. llama3:8b)" list="known-models" required>
      <datalist id="known-models"></datalist>
      <input id="concurrency-limit" type="number" min="1" step="1" placeholder="limit" value="1" required style="width:100px">
      <button type="submit" class="user-add">Set override</button>
    </form>
    <table>
      <thead><tr>
        <th>Model</th><th>Backend</th><th class="num">Override</th><th class="num">Default</th><th></th>
      </tr></thead>
      <tbody id="concurrency-body"></tbody>
    </table>
    <div id="concurrency-status" class="empty"></div>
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

  <section id="users-section" style="display:none">
    <h2 id="users-heading">Users <span class="pill">admin</span></h2>
    <form id="user-create-form" class="user-create">
      <input id="user-id" type="text" placeholder="new username" required>
      <select id="user-role">
        <option value="viewer">viewer</option>
        <option value="operator">operator</option>
        <option value="admin">admin</option>
      </select>
      <input id="user-password" type="password" placeholder="min 12 chars" required minlength="12">
      <button type="submit" class="user-add">Add user</button>
    </form>
    <table>
      <thead id="users-head"><tr>
        <th>ID</th><th>Role</th><th>Created</th><th class="num">Sessions</th><th></th>
      </tr></thead>
      <tbody id="users-body"></tbody>
    </table>
    <div id="users-status" class="empty"></div>
  </section>

  <section id="per-user-section" style="display:none">
    <h2>Per-user usage <span class="pill">admin</span></h2>
    <div class="hint" id="per-user-hint" style="display:none"></div>
    <table>
      <thead><tr>
        <th>Subject</th>
        <th class="num">Requests</th><th class="num">Prompt</th><th class="num">Completion</th>
        <th class="num">Waiting</th><th class="num">Errors</th>
      </tr></thead>
      <tbody id="per-user-body"></tbody>
    </table>
  </section>

  <section id="keys-section" style="display:none">
    <h2>API keys <span class="pill">your keys</span></h2>
    <form id="keys-create-form" class="user-create">
      <button type="submit" class="key-add">Mint key</button>
    </form>
    <div id="keys-inmem" class="keys-inmem" style="display:none"></div>
    <div id="key-secret" class="key-secret" style="display:none"></div>
    <table>
      <thead><tr>
        <th>ID</th><th>Created</th><th class="num">Last used</th><th></th>
      </tr></thead>
      <tbody id="keys-body"></tbody>
    </table>
    <div id="keys-status" class="empty"></div>
  </section>

  <section id="admin-keys-section" style="display:none">
    <h2>Admin — all API keys <span class="pill">admin</span></h2>
    <form id="rotate-key-form" class="user-create" style="display:none">
      <input id="rotate-file-key" type="password" placeholder="new 32-byte file key (64 hex or 44 base64)" autocomplete="off" required>
      <button type="submit" class="key-add">Rotate file key</button>
    </form>
    <table>
      <thead><tr>
        <th>ID</th><th>Subject</th><th>Created</th><th class="num">Last used</th><th></th>
      </tr></thead>
      <tbody id="admin-keys-body"></tbody>
    </table>
    <div id="admin-keys-status" class="empty"></div>
  </section>

  <section id="password-section" style="display:none">
    <h2>Change password <span class="pill">local</span></h2>
    <form id="me-password-form" class="user-create">
      <input id="cur-password" type="password" placeholder="current password" autocomplete="current-password" required>
      <input id="new-password" type="password" placeholder="new password (min 12 chars)" autocomplete="new-password" required minlength="12">
      <button type="submit" class="user-add">Update password</button>
    </form>
    <div id="password-status" class="empty"></div>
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

let currentUser = null;
let refreshTick = 0;

async function loadMe() {
  try {
    currentUser = await fetchJson("/dashboard/api/me");
    const badge = $("user-badge");
    const logoutForm = $("logout-form");
    if (currentUser.authenticated && currentUser.auth_mode !== "open") {
      const label = currentUser.subject ? (currentUser.subject + " · " + currentUser.role) : currentUser.role;
      badge.textContent = label;
      badge.style.display = "inline-block";
      logoutForm.style.display = "inline-block";
    } else {
      badge.style.display = "none";
      logoutForm.style.display = "none";
    }
    $("password-section").style.display =
      (currentUser.auth_mode === "local" && currentUser.via === "local_password") ? "block" : "none";
  } catch (_) {
    currentUser = null;
  }
}

async function refreshBackends() {
  try {
    const data = await fetchJson("/dashboard/api/backends");
    const container = $("backend-health");
    container.replaceChildren();
    for (const b of data.backends || []) {
      const pill = document.createElement("span");
      pill.className = "health-pill " + (b.reachable ? "ok" : "down");
      pill.textContent = b.name + ": " + (b.reachable ? "ok" : "down");
      container.appendChild(pill);
    }
  } catch (_) {}
}

async function refresh(force = false) {
  if (document.hidden && !force) return;
  if (!currentUser) {
    await loadMe();
  }
  showError(null);
  try {
    const [queues, jobs, usage, concurrency] = await Promise.all([
      fetchJson("/dashboard/api/queues"),
      fetchJson("/dashboard/api/jobs"),
      fetchJson("/dashboard/api/usage"),
      fetchJson("/dashboard/api/concurrency"),
    ]);

    const t = queues.totals;
    $("card-waiting").textContent = fmtInt(t.waiting);
    $("card-active").textContent = fmtInt(t.active);
    $("card-avg-wait").textContent = fmtMs(t.avg_wait_ms);
    $("card-prompt").textContent = fmtInt(usage.totals.prompt);
    $("card-completion").textContent = fmtInt(usage.totals.completion);

    const qb = $("queues-body"); qb.replaceChildren();
    if (!queues.queues.length) { qb.appendChild(emptyRow(10, "No queues yet (no requests observed since startup)")); }
    for (const q of queues.queues) {
      const tr = document.createElement("tr");
      const cells = [q.backend, q.model];
      for (const text of cells) {
        const td = document.createElement("td");
        td.textContent = text;
        tr.appendChild(td);
      }
      for (const val of [q.waiting, q.active, q.concurrency, q.enqueued, q.served, q.cancelled]) {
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

    renderConcurrency(concurrency, queues.queues, usage.per_model);

    const jb = $("jobs-body"); jb.replaceChildren();
    if (!jobs.jobs.length) { jb.appendChild(emptyRow(6, "No jobs waiting")); }
    for (const j of jobs.jobs) {
      const tr = document.createElement("tr");
      const idCell = document.createElement("td");
      idCell.textContent = String(j.id);
      if (j.is_async) {
        const marker = document.createElement("span");
        marker.className = "pill";
        marker.textContent = "async";
        idCell.appendChild(marker);
      }
      tr.appendChild(idCell);
      for (const text of [j.backend, j.model]) {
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
  if (refreshTick % 5 === 0) {
    refreshBackends();
  }
  refreshTick += 1;

  const isAdmin = !currentUser || currentUser.role === "admin";
  const hasIdentitySession = !currentUser || currentUser.via === "oidc" || currentUser.via === "local_password";
  if (isAdmin) {
    refreshUsers();
    refreshPerUser();
    refreshAdminKeys();
  }
  if (hasIdentitySession) {
    refreshKeys();
  }
}

async function refreshPerUser() {
  const section = $("per-user-section");
  try {
    const res = await fetch("/dashboard/api/usage/users");
    if (res.status === 403 || res.status === 401 || res.status === 409) {
      section.style.display = "none";
      return;
    }
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    const data = await res.json();
    section.style.display = "block";
    const body = $("per-user-body");
    body.replaceChildren();
    const hint = $("per-user-hint");
    if (data.evicted_buckets > 0) {
      hint.style.display = "block";
      hint.textContent = "Hint: " + data.evicted_buckets + " stale bucket(s) evicted at the cap — latest activity is still shown, older buckets are gone.";
    } else {
      hint.style.display = "none";
    }
    if (!data.users.length) {
      body.appendChild(emptyRow(6, "No requests attributed yet"));
      return;
    }
    for (const u of data.users) {
      const tr = document.createElement("tr");
      const tdSubject = document.createElement("td");
      tdSubject.textContent = u.subject;
      if (u.kind !== "named") {
        const marker = document.createElement("span");
        marker.className = "pill";
        marker.textContent = u.kind;
        tdSubject.appendChild(marker);
      }
      if (u.last_active_at) {
        const seen = document.createElement("span");
        seen.className = "seen";
        seen.textContent = "last seen " + u.last_active_at.slice(11, 16);
        seen.title = "last activity: " + u.last_active_at;
        tdSubject.appendChild(seen);
      }
      tr.appendChild(tdSubject);
      for (const val of [u.requests, u.prompt, u.completion, u.waiting_jobs,
        (u.timeouts || 0) + (u.upstream_errors || 0)]) {
        const td = document.createElement("td");
        td.className = "num";
        td.textContent = fmtInt(val);
        tr.appendChild(td);
      }
      body.appendChild(tr);
    }
  } catch (err) {
    section.style.display = "none";
  }
}

async function refreshUsers() {
  const section = $("users-section");
  try {
    const res = await fetch("/dashboard/api/users");
    if (res.status === 403 || res.status === 401) {
      section.style.display = "none";
      return;
    }
    if (res.status === 409) {
      section.style.display = "none";
      return;
    }
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    const data = await res.json();
    section.style.display = "block";
    const createForm = $("user-create-form");
    const heading = $("users-heading");
    const body = $("users-body");
    body.replaceChildren();
    if (data.mode === "oidc") {
      // OIDC mode: read-only sessions view — no create form, no edit controls.
      createForm.style.display = "none";
      heading.innerHTML = "Active sessions <span class=\"pill\">OIDC read-only</span>";
      $("users-head").innerHTML = "<tr><th>Subject</th><th>Role</th><th>Email</th><th class=\"num\">Expires in</th></tr>";
      if (!data.users.length) {
        body.appendChild(emptyRow(4, "No active sessions"));
      }
      for (const u of data.users) {
        const tr = document.createElement("tr");
        const tdSubject = document.createElement("td");
        tdSubject.textContent = u.id;
        tr.appendChild(tdSubject);
        const tdRole = document.createElement("td");
        tdRole.className = "role-cell";
        tdRole.textContent = u.role;
        tr.appendChild(tdRole);
        const tdEmail = document.createElement("td");
        tdEmail.textContent = u.email || "—";
        tr.appendChild(tdEmail);
        const tdExpiry = document.createElement("td");
        tdExpiry.className = "num";
        tdExpiry.textContent = Math.ceil(u.expires_in_secs / 60) + " min";
        tr.appendChild(tdExpiry);
        body.appendChild(tr);
      }
      $("users-status").textContent = "";
      return;
    }
    // Local mode: management UI.
    createForm.style.display = "";
    heading.innerHTML = "Users <span class=\"pill\">admin</span>";
    $("users-head").innerHTML = "<tr><th>ID</th><th>Role</th><th>Created</th><th class=\"num\">Sessions</th><th></th></tr>";
    if (!data.users.length) {
      body.appendChild(emptyRow(5, "No users yet"));
    }
    for (const u of data.users) {
      const tr = document.createElement("tr");
      const tdId = document.createElement("td");
      tdId.textContent = u.id;
      tr.appendChild(tdId);
      const tdRole = document.createElement("td");
      tdRole.className = "role-cell";
      const select = document.createElement("select");
      for (const role of ["viewer", "operator", "admin"]) {
        const opt = document.createElement("option");
        opt.value = role;
        opt.textContent = role;
        if (role === u.role) opt.selected = true;
        select.appendChild(opt);
      }
      select.addEventListener("change", () => changeRole(u.id, select.value, select));
      tdRole.appendChild(select);
      tr.appendChild(tdRole);
      const tdCreated = document.createElement("td");
      tdCreated.textContent = u.created_at;
      tr.appendChild(tdCreated);
      const tdSessions = document.createElement("td");
      tdSessions.className = "num";
      tdSessions.textContent = String(u.active_sessions);
      tr.appendChild(tdSessions);
      const tdAction = document.createElement("td");
      const pw = document.createElement("button");
      pw.className = "user-pw";
      pw.textContent = "Reset PW";
      pw.addEventListener("click", () => resetUserPassword(u.id, pw));
      tdAction.appendChild(pw);
      const del = document.createElement("button");
      del.className = "user-del";
      del.textContent = "Delete";
      del.addEventListener("click", () => deleteUser(u.id, del));
      tdAction.appendChild(del);
      tr.appendChild(tdAction);
      body.appendChild(tr);
    }
    $("users-status").textContent = "";
  } catch (err) {
    // Users API not reachable — hide the section rather than error the page.
    section.style.display = "none";
  }
}

async function changeRole(id, role, select) {
  select.disabled = true;
  try {
    await fetch("/dashboard/api/users/" + encodeURIComponent(id), {
      method: "PATCH",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ role }),
    }).then(async (res) => {
      if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    });
  } catch (err) {
    $("users-status").textContent = "Role change failed: " + err.message;
  } finally {
    select.disabled = false;
    refreshUsers();
  }
}

async function resetUserPassword(id, button) {
  const pw = window.prompt("New password for '" + id + "' (at least 12 characters):");
  if (pw === null) return;
  if (pw.length < 12) {
    $("users-status").textContent = "Password must be at least 12 characters.";
    return;
  }
  button.disabled = true;
  button.textContent = "Saving…";
  $("users-status").textContent = "";
  try {
    const res = await fetch("/dashboard/api/users/" + encodeURIComponent(id) + "/password", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ password: pw }),
    });
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    $("users-status").textContent = "Password updated for " + id + ".";
  } catch (err) {
    $("users-status").textContent = "Password reset failed: " + err.message;
  } finally {
    button.disabled = false;
    button.textContent = "Reset PW";
  }
}

async function deleteUser(id, button) {
  if (!window.confirm("Delete user '" + id + "'? Their sessions and API keys will be invalidated.")) return;
  button.disabled = true;
  button.textContent = "Deleting…";
  try {
    const res = await fetch("/dashboard/api/users/" + encodeURIComponent(id), { method: "DELETE" });
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
  } catch (err) {
    $("users-status").textContent = "Delete failed: " + err.message;
  } finally {
    button.disabled = false;
    refreshUsers();
  }
}

async function refreshKeys() {
  const section = $("keys-section");
  try {
    const res = await fetch("/dashboard/api/keys");
    if (res.status === 401 || res.status === 403 || res.status === 409) {
      section.style.display = "none";
      return;
    }
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    const data = await res.json();
    section.style.display = "block";
    const inmem = $("keys-inmem");
    if (data.in_memory) {
      inmem.textContent = "These keys live in memory only — they do not survive a restart. Configure an encryption key (PADDOCK_KEYS_MASTER_KEY) to persist them.";
      inmem.style.display = "block";
    } else {
      inmem.style.display = "none";
      inmem.textContent = "";
    }
    const body = $("keys-body");
    body.replaceChildren();
    if (!data.keys.length) {
      body.appendChild(emptyRow(4, "No keys yet — mint one above"));
    }
    for (const k of data.keys) {
      const tr = document.createElement("tr");
      const tdId = document.createElement("td");
      tdId.textContent = k.id;
      tr.appendChild(tdId);
      const tdCreated = document.createElement("td");
      tdCreated.textContent = k.created_at;
      tr.appendChild(tdCreated);
      const tdUsed = document.createElement("td");
      tdUsed.className = "num";
      tdUsed.textContent = k.last_used_at || "never";
      tr.appendChild(tdUsed);
      const tdAction = document.createElement("td");
      const btn = document.createElement("button");
      btn.className = "key-revoke";
      btn.textContent = "Revoke";
      btn.addEventListener("click", () => revokeKey(k.id, btn));
      tdAction.appendChild(btn);
      tr.appendChild(tdAction);
      body.appendChild(tr);
    }
    $("keys-status").textContent = "";
  } catch (err) {
    section.style.display = "none";
  }
}

function showKeySecret(id, token) {
  const box = $("key-secret");
  box.replaceChildren();
  const title = document.createElement("div");
  title.className = "key-secret-title";
  title.textContent = "New key — copy it now; it is shown exactly once";
  box.appendChild(title);
  const input = document.createElement("input");
  input.type = "text";
  input.readOnly = true;
  input.value = token;
  input.style.userSelect = "all";
  box.appendChild(input);
  const note = document.createElement("div");
  note.className = "key-note";
  note.textContent = "ID " + id + " · treat this like a password. It cannot be retrieved later — revoke it and mint a new one if it is lost.";
  box.appendChild(note);
  const copy = document.createElement("button");
  copy.type = "button";
  copy.className = "key-copy";
  copy.textContent = "Copy";
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(token);
      copy.textContent = "Copied!";
      setTimeout(() => { copy.textContent = "Copy"; }, 1500);
    } catch (_) {
      input.select();
      document.execCommand("copy");
      copy.textContent = "Copied!";
      setTimeout(() => { copy.textContent = "Copy"; }, 1500);
    }
  });
  box.appendChild(copy);
  const dismiss = document.createElement("button");
  dismiss.type = "button";
  dismiss.className = "key-dismiss";
  dismiss.textContent = "Dismiss";
  dismiss.addEventListener("click", () => { box.style.display = "none"; box.replaceChildren(); });
  box.appendChild(dismiss);
  box.style.display = "block";
}

async function revokeKey(id, button) {
  button.disabled = true;
  button.textContent = "Revoking…";
  $("keys-status").textContent = "";
  try {
    const res = await fetch("/dashboard/api/keys/" + encodeURIComponent(id), { method: "DELETE" });
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
  } catch (err) {
    $("keys-status").textContent = "Revoke failed: " + err.message;
  } finally {
    button.disabled = false;
    button.textContent = "Revoke";
    refreshKeys();
  }
}

$("keys-create-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const button = event.target.querySelector("button");
  button.disabled = true;
  button.textContent = "Minting…";
  $("keys-status").textContent = "";
  try {
    const res = await fetch("/dashboard/api/keys", { method: "POST" });
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    const data = await res.json();
    showKeySecret(data.id, data.token);
  } catch (err) {
    $("keys-status").textContent = "Mint failed: " + err.message;
  } finally {
    button.disabled = false;
    button.textContent = "Mint key";
    refreshKeys();
  }
});

async function refreshAdminKeys() {
  const section = $("admin-keys-section");
  try {
    const res = await fetch("/dashboard/api/admin/keys");
    if (res.status === 403 || res.status === 401 || res.status === 409) {
      section.style.display = "none";
      return;
    }
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    const data = await res.json();
    section.style.display = "block";
    $("rotate-key-form").style.display = data.in_memory ? "none" : "flex";
    const body = $("admin-keys-body");
    body.replaceChildren();
    if (!data.keys.length) {
      body.appendChild(emptyRow(5, "No keys in the store"));
    }
    for (const k of data.keys) {
      const tr = document.createElement("tr");
      const tdId = document.createElement("td");
      tdId.textContent = k.id;
      tr.appendChild(tdId);
      const tdSubject = document.createElement("td");
      tdSubject.textContent = k.subject;
      tr.appendChild(tdSubject);
      const tdCreated = document.createElement("td");
      tdCreated.textContent = k.created_at;
      tr.appendChild(tdCreated);
      const tdUsed = document.createElement("td");
      tdUsed.className = "num";
      tdUsed.textContent = k.last_used_at || "never";
      tr.appendChild(tdUsed);
      const tdAction = document.createElement("td");
      const btn = document.createElement("button");
      btn.className = "key-revoke";
      btn.textContent = "Revoke";
      btn.addEventListener("click", () => revokeAdminKey(k.id, btn));
      tdAction.appendChild(btn);
      tr.appendChild(tdAction);
      body.appendChild(tr);
    }
    $("admin-keys-status").textContent = "";
  } catch (err) {
    section.style.display = "none";
  }
}

async function revokeAdminKey(id, button) {
  button.disabled = true;
  button.textContent = "Revoking…";
  $("admin-keys-status").textContent = "";
  try {
    const res = await fetch("/dashboard/api/admin/keys/" + encodeURIComponent(id), { method: "DELETE" });
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
  } catch (err) {
    $("admin-keys-status").textContent = "Revoke failed: " + err.message;
  } finally {
    button.disabled = false;
    button.textContent = "Revoke";
    refreshAdminKeys();
  }
}

$("user-create-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const id = $("user-id").value.trim();
  const role = $("user-role").value;
  const password = $("user-password").value;
  const button = event.target.querySelector("button");
  button.disabled = true;
  button.textContent = "Adding…";
  $("users-status").textContent = "";
  try {
    const res = await fetch("/dashboard/api/users", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ id, role, password }),
    });
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    $("user-id").value = "";
    $("user-password").value = "";
  } catch (err) {
    $("users-status").textContent = "Create failed: " + err.message;
  } finally {
    button.disabled = false;
    button.textContent = "Add user";
    refreshUsers();
  }
});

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
    refresh(true);
  }
}

function renderConcurrency(concurrency, queuesList, usageList) {
  const canEdit = !currentUser || currentUser.role === "operator" || currentUser.role === "admin";
  $("concurrency-form").style.display = canEdit ? "flex" : "none";
  $("concurrency-role-pill").style.display = canEdit ? "inline-block" : "none";

  const backendSummary = (concurrency.backends || [])
    .map((b) => b.name + ": " + b.model_concurrency)
    .join(" · ");
  const persistenceNote = concurrency.persisted
    ? " — overrides apply immediately and persist across restarts."
    : " — runtime overrides apply immediately (in-memory only; set PADDOCK_CONCURRENCY_FILE to persist across restarts).";
  $("concurrency-summary").textContent =
    "Global cap: " + concurrency.global +
    " · Default per-model: " + concurrency.default_model +
    (backendSummary ? " · " + backendSummary : "") +
    persistenceNote;

  const known = new Set();
  for (const q of queuesList || []) { if (q.model) known.add(q.model); }
  for (const u of usageList || []) { if (u.model) known.add(u.model); }
  for (const o of concurrency.overrides || []) { if (o.model) known.add(o.model); }
  for (const b of concurrency.backends || []) {
    for (const m of b.models || []) { if (m) known.add(m); }
  }
  const datalist = $("known-models");
  datalist.replaceChildren();
  for (const model of Array.from(known).sort()) {
    const opt = document.createElement("option");
    opt.value = model;
    datalist.appendChild(opt);
  }

  const body = $("concurrency-body");
  body.replaceChildren();
  const overrides = concurrency.overrides || [];
  if (!overrides.length) {
    body.appendChild(emptyRow(5, "No per-model overrides set (models use their backend default)"));
    return;
  }
  for (const o of overrides) {
    const tr = document.createElement("tr");
    const tdModel = document.createElement("td");
    tdModel.textContent = o.model;
    tr.appendChild(tdModel);

    const tdBackend = document.createElement("td");
    tdBackend.textContent = o.backend || "unrouted";
    tr.appendChild(tdBackend);

    const tdLimit = document.createElement("td");
    tdLimit.className = "num";
    tdLimit.textContent = fmtInt(o.concurrency);
    tr.appendChild(tdLimit);

    const tdDefault = document.createElement("td");
    tdDefault.className = "num";
    tdDefault.textContent = fmtInt(o.default_concurrency);
    tr.appendChild(tdDefault);

    const tdAction = document.createElement("td");
    if (canEdit) {
      const editBtn = document.createElement("button");
      editBtn.type = "button";
      editBtn.className = "user-pw";
      editBtn.textContent = "Edit";
      editBtn.addEventListener("click", () => {
        $("concurrency-model").value = o.model;
        $("concurrency-limit").value = String(o.concurrency);
        $("concurrency-limit").focus();
      });
      tdAction.appendChild(editBtn);

      const resetBtn = document.createElement("button");
      resetBtn.type = "button";
      resetBtn.className = "user-del";
      resetBtn.textContent = "Reset";
      resetBtn.addEventListener("click", () => deleteConcurrencyOverride(o.model, resetBtn));
      tdAction.appendChild(resetBtn);
    }
    tr.appendChild(tdAction);
    body.appendChild(tr);
  }
}

async function deleteConcurrencyOverride(model, button) {
  button.disabled = true;
  button.textContent = "Resetting…";
  $("concurrency-status").textContent = "";
  try {
    const res = await fetch(
      "/dashboard/api/concurrency/overrides?model=" + encodeURIComponent(model),
      { method: "DELETE" },
    );
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    $("concurrency-status").textContent = "Reset " + model + " to backend default.";
  } catch (err) {
    $("concurrency-status").textContent = "Reset failed: " + err.message;
  } finally {
    button.disabled = false;
    button.textContent = "Reset";
    refresh(true);
  }
}

$("concurrency-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const model = $("concurrency-model").value.trim();
  const concurrency = parseInt($("concurrency-limit").value, 10);
  const button = event.target.querySelector("button");
  if (!model || !Number.isInteger(concurrency) || concurrency < 1) {
    $("concurrency-status").textContent = "Enter a model name and a concurrency limit of at least 1.";
    return;
  }
  button.disabled = true;
  button.textContent = "Saving…";
  $("concurrency-status").textContent = "";
  try {
    const res = await fetch("/dashboard/api/concurrency/overrides", {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model, concurrency }),
    });
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    $("concurrency-model").value = "";
    $("concurrency-limit").value = "1";
    $("concurrency-status").textContent = "Updated " + model + " concurrency to " + concurrency + ".";
  } catch (err) {
    $("concurrency-status").textContent = "Save failed: " + err.message;
  } finally {
    button.disabled = false;
    button.textContent = "Set override";
    refresh(true);
  }
});

$("rotate-key-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const input = $("rotate-file-key");
  const button = event.target.querySelector("button");
  const newKey = input.value.trim();
  if (!newKey) return;
  button.disabled = true;
  button.textContent = "Rotating…";
  $("admin-keys-status").textContent = "";
  try {
    const res = await fetch("/dashboard/api/admin/keys/rotate", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ new_file_key: newKey }),
    });
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    const data = await res.json();
    input.value = "";
    $("admin-keys-status").textContent =
      "Rotated file key for " + data.records + " record(s). Update PADDOCK_KEYS_FILE_KEY before restarting.";
  } catch (err) {
    $("admin-keys-status").textContent = "Rotation failed: " + err.message;
  } finally {
    button.disabled = false;
    button.textContent = "Rotate file key";
  }
});

$("me-password-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const button = event.target.querySelector("button");
  const currentPassword = $("cur-password").value;
  const newPassword = $("new-password").value;
  button.disabled = true;
  button.textContent = "Updating…";
  $("password-status").textContent = "";
  try {
    const res = await fetch("/dashboard/api/me/password", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ current_password: currentPassword, new_password: newPassword }),
    });
    if (!res.ok) throw new Error(await res.text() || ("HTTP " + res.status));
    $("cur-password").value = "";
    $("new-password").value = "";
    $("password-status").textContent = "Password updated.";
  } catch (err) {
    $("password-status").textContent = "Update failed: " + err.message;
  } finally {
    button.disabled = false;
    button.textContent = "Update password";
  }
});

document.addEventListener("visibilitychange", () => {
  if (!document.hidden) refresh();
});

refresh(true);
setInterval(() => refresh(false), 2000);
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

/// `GET /dashboard/api/me` — returns the authenticated caller's identity, role,
/// and auth mode so the dashboard UI only polls endpoints the caller can access.
pub async fn me(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Json<Value> {
    let auth_mode = if state.oidc_runtime.is_some() {
        "oidc"
    } else if state.users.is_some() {
        "local"
    } else if state.dashboard_token.is_some() {
        "token"
    } else {
        "open"
    };
    if let Some((_, session)) = crate::oidc::session_for_request(&state, &headers) {
        return Json(json!({
            "authenticated": true,
            "auth_mode": auth_mode,
            "subject": session.subject,
            "email": session.email,
            "role": session.role,
            "via": session.via.as_str(),
        }));
    }
    if crate::auth::break_glass_presented(&state, &headers) {
        return Json(json!({
            "authenticated": true,
            "auth_mode": auth_mode,
            "subject": crate::state::BREAK_GLASS_SUBJECT,
            "email": Value::Null,
            "role": "admin",
            "via": "break_glass",
        }));
    }
    if auth_mode == "open" {
        return Json(json!({
            "authenticated": false,
            "auth_mode": "open",
            "subject": Value::Null,
            "email": Value::Null,
            "role": "admin",
            "via": Value::Null,
        }));
    }
    Json(json!({
        "authenticated": false,
        "auth_mode": auth_mode,
        "subject": Value::Null,
        "email": Value::Null,
        "role": Value::Null,
        "via": Value::Null,
    }))
}

/// `GET /dashboard/api/backends` — concurrent per-backend reachability check
/// for the dashboard header pills (never exposes internal upstream URLs).
pub async fn backends_status(State(state): State<Arc<AppState>>) -> Json<Value> {
    let (ready, statuses) = crate::proxy::probe_all_backends(&state).await;
    let backends: Vec<Value> = statuses
        .into_iter()
        .map(|(name, reachable)| json!({ "name": name, "reachable": reachable }))
        .collect();
    Json(json!({
        "ready": ready,
        "backends": backends,
    }))
}

#[derive(Deserialize)]
pub struct SelfPasswordBody {
    pub current_password: String,
    pub new_password: String,
}

/// `POST /dashboard/api/me/password` — allows a signed-in local-mode user to
/// change their own password after verifying their current password.
pub async fn me_change_password(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<SelfPasswordBody>,
) -> Response {
    let users = match users_store(&state) {
        Ok(u) => Arc::clone(u),
        Err(res) => return res,
    };
    let Some((_, session)) = crate::oidc::session_for_request(&state, &headers) else {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "password change requires a local user session" })),
        )
            .into_response();
    };
    if session.via != crate::oidc::SessionVia::LocalPassword {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "password change is only available for local users" })),
        )
            .into_response();
    }
    let subject = session.subject.clone();
    let current = body.current_password;
    let new_pw = body.new_password;
    let verify_users = Arc::clone(&users);
    let verify_subject = subject.clone();
    let verified = tokio::task::spawn_blocking(move || verify_users.verify(&verify_subject, &current))
        .await
        .unwrap_or(false);
    if !verified {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "current password is incorrect" })),
        )
            .into_response();
    }
    let update_subject = subject.clone();
    let updated = tokio::task::spawn_blocking(move || users.update_password(&update_subject, &new_pw))
        .await
        .map_err(|e| anyhow::anyhow!("worker failed: {e}"))
        .and_then(|r| r);
    match updated {
        Ok(_) => {
            tracing::info!(user_id = %subject, "user changed own password");
            state
                .audit_async("user_password_changed", &[("actor", &subject), ("target", &subject)])
                .await;
            Json(json!({ "updated": true })).into_response()
        }
        Err(err) => classify_users_error(err),
    }
}

/// `GET /dashboard/api/concurrency` — global cap, per-backend defaults, and
/// active per-model concurrency overrides. Readable by any viewer+.
pub async fn concurrency_status(State(state): State<Arc<AppState>>) -> Json<Value> {
    let backends: Vec<Value> = state
        .all_backends()
        .into_iter()
        .map(|b| {
            json!({
                "name": b.name,
                "model_concurrency": b.model_concurrency,
                "models": b.models,
            })
        })
        .collect();

    let mut overrides: Vec<(String, usize)> = state
        .model_concurrency_overrides()
        .into_iter()
        .collect();
    overrides.sort_by(|a, b| a.0.cmp(&b.0));

    let overrides_json: Vec<Value> = overrides
        .into_iter()
        .map(|(model, concurrency)| {
            let backend = state.select_backend(&model).map(|b| b.name.clone());
            let default_concurrency = state.default_concurrency_for(&model);
            json!({
                "model": model,
                "backend": backend,
                "concurrency": concurrency,
                "default_concurrency": default_concurrency,
            })
        })
        .collect();

    Json(json!({
        "global": state.global_concurrency,
        "default_model": state.model_concurrency,
        "persisted": state.concurrency_persisted(),
        "backends": backends,
        "overrides": overrides_json,
    }))
}

#[derive(Deserialize)]
pub struct SetConcurrencyOverrideBody {
    pub model: String,
    pub concurrency: usize,
}

#[derive(Deserialize)]
pub struct DeleteConcurrencyOverrideQuery {
    pub model: String,
}

/// `PUT /dashboard/api/concurrency/overrides` — sets or updates a per-model
/// concurrency override at runtime and applies it immediately to any live
/// queue for that model. Requires operator+.
pub async fn set_model_concurrency_override(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<SetConcurrencyOverrideBody>,
) -> Response {
    if let Err(res) = require_operator(&state, &headers) {
        return res;
    }
    let model = body.model.trim();
    if model.is_empty()
        || model.len() > crate::proxy::MAX_MODEL_NAME_LEN
        || model.chars().any(|c| c.is_control())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid model name" })),
        )
            .into_response();
    }
    if body.concurrency == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "concurrency must be at least 1" })),
        )
            .into_response();
    }

    let state_for_save = Arc::clone(&state);
    let model_owned = model.to_string();
    let concurrency = body.concurrency;
    let limit = match tokio::task::spawn_blocking(move || {
        state_for_save.set_model_concurrency_override(&model_owned, concurrency)
    })
    .await
    {
        Ok(Ok(limit)) => limit,
        Ok(Err(err)) => {
            tracing::warn!(model = %model, error = %err, "failed to persist concurrency override");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "failed to persist concurrency overrides" })),
            )
                .into_response();
        }
        Err(err) => {
            tracing::warn!(model = %model, error = %err, "concurrency override worker failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "failed to persist concurrency overrides" })),
            )
                .into_response();
        }
    };
    let backend = state.select_backend(model).map(|b| b.name.clone());
    let default_concurrency = state.default_concurrency_for(model);

    let actor = actor_subject(&state, &headers);
    let is_break_glass = actor.is_none() && crate::auth::break_glass_presented(&state, &headers);
    let actor_label = actor.as_deref().unwrap_or(if is_break_glass {
        crate::state::BREAK_GLASS_SUBJECT
    } else {
        "unknown"
    });
    tracing::info!(
        model = %model,
        concurrency = limit,
        actor = %actor_label,
        "per-model concurrency override updated"
    );
    state
        .audit_async(
            "model_concurrency_set",
            &[
                ("model", model),
                ("concurrency", &limit.to_string()),
                ("actor", actor_label),
            ],
        )
        .await;

    Json(json!({
        "model": model,
        "backend": backend,
        "concurrency": limit,
        "default_concurrency": default_concurrency,
    }))
    .into_response()
}

/// `DELETE /dashboard/api/concurrency/overrides?model=<name>` — removes a
/// per-model concurrency override at runtime and reverts any live queue for
/// that model back to its backend default. Requires operator+.
pub async fn delete_model_concurrency_override(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(query): Query<DeleteConcurrencyOverrideQuery>,
) -> Response {
    if let Err(res) = require_operator(&state, &headers) {
        return res;
    }
    let model = query.model.trim();
    if model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "model query parameter must not be empty" })),
        )
            .into_response();
    }
    let state_for_save = Arc::clone(&state);
    let model_owned = model.to_string();
    let removed = match tokio::task::spawn_blocking(move || {
        state_for_save.remove_model_concurrency_override(&model_owned)
    })
    .await
    {
        Ok(Ok(removed)) => removed,
        Ok(Err(err)) => {
            tracing::warn!(model = %model, error = %err, "failed to persist concurrency override removal");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "failed to persist concurrency overrides" })),
            )
                .into_response();
        }
        Err(err) => {
            tracing::warn!(model = %model, error = %err, "concurrency override worker failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "failed to persist concurrency overrides" })),
            )
                .into_response();
        }
    };
    let Some(default_concurrency) = removed else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("no concurrency override for model '{model}'") })),
        )
            .into_response();
    };

    let actor = actor_subject(&state, &headers);
    let is_break_glass = actor.is_none() && crate::auth::break_glass_presented(&state, &headers);
    let actor_label = actor.as_deref().unwrap_or(if is_break_glass {
        crate::state::BREAK_GLASS_SUBJECT
    } else {
        "unknown"
    });
    tracing::info!(
        model = %model,
        reverted_to = default_concurrency,
        actor = %actor_label,
        "per-model concurrency override removed"
    );
    state
        .audit_async(
            "model_concurrency_removed",
            &[
                ("model", model),
                ("default_concurrency", &default_concurrency.to_string()),
                ("actor", actor_label),
            ],
        )
        .await;

    Json(json!({
        "removed": true,
        "model": model,
        "concurrency": default_concurrency,
    }))
    .into_response()
}

/// Per-queue status and wait-time statistics.
pub async fn queues(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mut queues = Vec::new();
    for queue in state.all_queues() {
        let stats = queue.stats();
        queues.push(json!({
            "backend": stats.backend,
            "model": stats.model,
            "concurrency": stats.concurrency,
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
            "is_async": pending.is_async,
        }));
    }
    jobs.sort_by_key(|job| job["id"].as_u64().unwrap_or(0));

    Json(json!({ "jobs": jobs, "total": jobs.len() }))
}

/// Cancels a waiting job by id (admin action). The job's waiting client sees
/// a cancellation response.
pub async fn cancel_job(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    match state.remove_waiting_job(id) {
        Some(pending) => {
            let actor = actor_subject(&state, &headers);
            let is_break_glass = actor.is_none() && crate::auth::break_glass_presented(&state, &headers);
            let actor_label = actor
                .as_deref()
                .unwrap_or(if is_break_glass { crate::state::BREAK_GLASS_SUBJECT } else { "unknown" });
            tracing::info!(
                id,
                backend = %pending.backend,
                model = %pending.model,
                actor = %actor_label,
                "job cancelled by administrator"
            );
            state
                .audit_async(
                    "job_cancelled",
                    &[
                        ("id", &id.to_string()),
                        ("backend", &pending.backend),
                        ("model", &pending.model),
                        ("actor", actor_label),
                    ],
                )
                .await;
            // Attribute the cancellation to the acting admin (break-glass
            // token → sentinel, not a named user).
            if let Some(actor) = actor {
                let caller = crate::state::CallerIdentity::named(&actor, None);
                state.metrics.attribute(&caller, crate::state::CallerEvent::Cancelled);
            } else if is_break_glass {
                let caller = crate::state::CallerIdentity::break_glass();
                state.metrics.attribute(&caller, crate::state::CallerEvent::Cancelled);
            }
            // Also count this as an owner-side cancellation for the job owner.
            state.metrics.record_owner_cancellation(&pending.user);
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

/// Per-user usage: one row per attributed caller, anonymous/break-glass
/// pinned first, then named users by requests desc. Admin-only — this reveals
/// which users hit which models.
pub async fn users_usage(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let live_waiting = state.pending_jobs();
    let mut waiting: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (_, job) in &live_waiting {
        *waiting.entry(job.user.subject.clone()).or_default() += 1;
    }
    let mut rows = Vec::new();
    for (subject, totals) in state.metrics.per_user_snapshot() {
        let kind = if is_special_subject(&subject) {
            if subject == crate::state::BREAK_GLASS_SUBJECT { "break-glass" } else { "anonymous" }
        } else {
            "named"
        };
        rows.push(json!({
            "subject": subject,
            "email": totals.email,
            "kind": kind,
            "requests": totals.requests,
            "queued": totals.queued,
            "rejected": totals.rejected,
            "timeouts": totals.timeouts,
            "upstream_errors": totals.upstream_errors,
            "cancellations": totals.cancellations,
            "owner_cancellations": totals.owner_cancellations,
            "prompt": totals.prompt,
            "completion": totals.completion,
            "total": totals.prompt + totals.completion,
            "waiting_jobs": waiting.get(subject.as_str()).copied().unwrap_or(0),
            "last_active_at": totals.last_active_at,
        }));
    }
    Json(json!({ "users": rows, "evicted_buckets": state.metrics.evicted_buckets() })).into_response()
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

/// GET /dashboard/api/admin/keys — every key in the store, across all users.
/// Admin-only (middleware gate + in-handler check). Secrets never appear.
pub async fn admin_keys_list(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let rows = state.api_keys.admin_all();
    let rows: Vec<serde_json::Value> = rows.iter().map(|r| serde_json::json!({
        "id": r.id,
        "subject": r.subject,
        "email": r.email,
        "role": r.role,
        "created_at": r.created_at,
        "created_by": r.created_by,
        "last_used_at": r.last_used_at,
    })).collect();
    Json(json!({
        "keys": rows,
        "in_memory": state.api_keys.mode() == crate::api_keys::KeyMode::InMemory,
    })).into_response()
}

/// DELETE /dashboard/api/admin/keys/{id} — revoke any user's key. Admin-only
/// (middleware gate + in-handler check). Unknown ids return 404.
#[derive(Deserialize)]
pub struct RotateAdminKeysBody {
    pub new_file_key: String,
}

/// POST /dashboard/api/admin/keys/rotate — re-encrypts the keys file with a
/// new AES file key. Admin-only. The HMAC verifier key (master key) is
/// unchanged, so existing keys keep verifying. The new key is not stored in
/// the file, is never logged, and must be set as `PADDOCK_KEYS_FILE_KEY`
/// before restarting.
pub async fn admin_keys_rotate(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<RotateAdminKeysBody>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let new_key = match crate::config::decode_32_bytes(&body.new_file_key) {
        Some(key) => key,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "new_file_key must be 32 bytes, hex (64 chars) or base64 (44 chars) encoded" })),
            )
                .into_response()
        }
    };
    let keys_store = Arc::clone(&state.api_keys);
    let result = tokio::task::spawn_blocking(move || keys_store.rotate_file_key(new_key))
        .await
        .map_err(|e| crate::api_keys::RotateFileKeyError::Io(anyhow::anyhow!("worker failed: {e}")))
        .and_then(|r| r);
    match result {
        Ok(count) => {
            tracing::info!(records = count, "API keys file rotated");
            state
                .audit_async("keys_file_rotated", &[("records", &count.to_string())])
                .await;
            Json(json!({ "rotated": true, "records": count })).into_response()
        }
        Err(e @ crate::api_keys::RotateFileKeyError::InMemoryMode)
        | Err(e @ crate::api_keys::RotateFileKeyError::SameKey) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "failed to rotate API keys file");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "failed to rotate API keys file" })),
            )
                .into_response()
        }
    }
}

pub async fn admin_keys_revoke(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let target = state.api_keys.admin_all().into_iter().find(|r| r.id == id);
    match target {
        Some(record) => {
            let keys_store = Arc::clone(&state.api_keys);
            let kid = record.id.clone();
            let result = tokio::task::spawn_blocking(move || keys_store.revoke(&kid))
                .await
                .map_err(|e| anyhow::anyhow!("worker failed: {e}"))
                .and_then(|r| r);
            match result {
                Ok(true) => {
                    tracing::info!(
                        actor = ?actor_subject(&state, &headers),
                        key_id = %record.id,
                        target = %record.subject,
                        "api key revoked by admin"
                    );
                    state
                        .audit_async(
                            "api_key_revoked",
                            &[
                                ("actor", actor_subject(&state, &headers).as_deref().unwrap_or("unknown")),
                                ("target", &record.subject),
                                ("key_id", &record.id),
                                ("by", "admin"),
                            ],
                        )
                        .await;
                    Json(json!({ "deleted": true, "id": record.id })).into_response()
                }
                Ok(false) => (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "key not found" })),
                )
                    .into_response(),
                Err(err) => {
                    tracing::warn!(error = %err, key_id = %record.id, "failed to revoke API key");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "failed to persist API key revocation" })),
                    )
                        .into_response()
                }
            }
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "key not found" })),
        )
            .into_response(),
    }
}

// ─── Users API (local mode, admin-only) ────────────────────────────────

/// Admin-only users management: list/create/update/remove.
/// All endpoints only work in local mode; in OIDC mode they return 409.
#[allow(clippy::result_large_err)]
fn users_store(
    state: &Arc<AppState>,
) -> std::result::Result<&Arc<crate::users::UsersFile>, Response> {
    if state.oidc_runtime.is_some() {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({ "error": "user management is not available when OIDC is enabled; manage users in the provider" })),
        )
            .into_response());
    }
    state.users.as_ref().ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            Json(json!({ "error": "no local users store is configured" })),
        )
            .into_response()
    })
}

/// Admin-only role check. The dashboard middleware already guarantees
/// authentication; this enforces the admin requirement for user
/// management specifically (the middleware row only requires operator+).
#[allow(clippy::result_large_err)]
fn require_admin(state: &AppState, headers: &axum::http::HeaderMap) -> Result<(), Response> {
    match crate::auth::authenticated_role(state, headers) {
        Some(crate::auth::Role::Admin) => Ok(()),
        Some(_) => Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "insufficient role: admin required" })),
        )
            .into_response()),
        None => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "dashboard authentication required" })),
        )
            .into_response()),
    }
}

/// Operator-or-admin role check (belt-and-suspenders alongside the RBAC middleware).
#[allow(clippy::result_large_err)]
fn require_operator(state: &AppState, headers: &axum::http::HeaderMap) -> Result<(), Response> {
    match crate::auth::authenticated_role(state, headers) {
        Some(role) if role.can_mutate() => Ok(()),
        Some(_) => Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "insufficient role: operator or admin required" })),
        )
            .into_response()),
        None => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "dashboard authentication required" })),
        )
            .into_response()),
    }
}

/// Maps `UsersFile` errors to clean HTTP status codes without leaking internal
/// filesystem paths on persistence I/O failures.
fn classify_users_error(err: anyhow::Error) -> Response {
    let msg = err.to_string();
    if msg.contains("not found") {
        (StatusCode::NOT_FOUND, Json(json!({ "error": msg }))).into_response()
    } else if msg.contains("already exists") {
        (StatusCode::CONFLICT, Json(json!({ "error": msg }))).into_response()
    } else if msg.contains("cannot demote")
        || msg.contains("cannot delete")
        || msg.contains("invalid ")
        || msg.contains("password must")
    {
        (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
    } else {
        tracing::warn!(error = %msg, "users file persistence failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "failed to persist users file" })),
        )
            .into_response()
    }
}

/// GET /dashboard/api/users — local mode: list users (no hashes, no passwords).
/// OIDC mode: read-only list of active sessions (real user management lives
/// in the provider). Both branches are explicit admin-only.
pub async fn users_list(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    if state.oidc_runtime.is_some() {
        // OIDC mode is a read-only sessions view.
        let mut rows = Vec::new();
        for session in state.sessions.list_active() {
            let expires_in_secs = session
                .expires_at
                .saturating_duration_since(std::time::Instant::now())
                .as_secs();
            rows.push(json!({
                "id": session.subject,
                "email": session.email,
                "name": session.name,
                "role": session.role,
                "expires_in_secs": expires_in_secs,
                "via": "oidc",
            }));
        }
        rows.sort_by(|a, b| {
            role_rank(a["role"].as_str().unwrap_or(""))
                .cmp(&role_rank(b["role"].as_str().unwrap_or("")))
                .then(a["id"].as_str().unwrap_or("").cmp(b["id"].as_str().unwrap_or("")))
        });
        return Json(json!({ "users": rows, "mode": "oidc" })).into_response();
    }
    let users = match users_store(&state) {
        Ok(u) => u,
        Err(res) => return res,
    };
    let mut rows = Vec::new();
    for record in users.list() {
        let mut public = record.public();
        public.active_sessions = state.sessions.active_count_for(&record.id);
        rows.push(json!({
            "id": public.id,
            "role": public.role,
            "created_at": public.created_at,
            "created_by": public.created_by,
            "active_sessions": public.active_sessions,
        }));
    }
    rows.sort_by(|a, b| {
        role_rank(a["role"].as_str().unwrap_or(""))
            .cmp(&role_rank(b["role"].as_str().unwrap_or("")))
            .then(a["id"].as_str().unwrap_or("").cmp(b["id"].as_str().unwrap_or("")))
    });
    Json(json!({ "users": rows, "mode": "local" })).into_response()
}

/// PATCH /dashboard/api/users/{id} — change a user's role.
/// Enforces the last-admin invariant atomically inside `UsersFile` and
/// immediately updates any active sessions for the user so role downgrades
/// take effect on the very next request.
pub async fn users_update(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let users = match users_store(&state) {
        Ok(u) => Arc::clone(u),
        Err(res) => return res,
    };
    let Some(role) = body.get("role").and_then(|r| r.as_str()).map(ToString::to_string) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing 'role' field" })),
        )
            .into_response();
    };
    let target_id = id.clone();
    let result = tokio::task::spawn_blocking(move || users.update_role(&target_id, &role))
        .await
        .map_err(|e| anyhow::anyhow!("worker failed: {e}"))
        .and_then(|r| r);
    match result {
        Ok(record) => {
            let sessions_updated = state.sessions.update_role_by_subject(&record.id, &record.role);
            tracing::info!(
                actor = ?actor_subject(&state, &headers),
                via = ?actor_via(&state, &headers),
                target = %record.id,
                role = %record.role,
                sessions_updated,
                "user role updated"
            );
            state
                .audit_async(
                    "user_role_updated",
                    &[
                        ("actor", actor_subject(&state, &headers).as_deref().unwrap_or("unknown")),
                        ("via", actor_via(&state, &headers).map(|v| v.as_str()).unwrap_or("")),
                        ("target", &record.id),
                        ("role", &record.role),
                    ],
                )
                .await;
            Json(json!({ "user": record.public() })).into_response()
        }
        Err(err) => classify_users_error(err),
    }
}

#[derive(Deserialize)]
pub struct AdminResetPasswordBody {
    pub password: String,
}

/// POST /dashboard/api/users/{id}/password — admin-only password reset in
/// local mode.
pub async fn users_reset_password(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<AdminResetPasswordBody>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let users = match users_store(&state) {
        Ok(u) => Arc::clone(u),
        Err(res) => return res,
    };
    let target_id = id.clone();
    let new_pw = body.password;
    let result = tokio::task::spawn_blocking(move || users.update_password(&target_id, &new_pw))
        .await
        .map_err(|e| anyhow::anyhow!("worker failed: {e}"))
        .and_then(|r| r);
    match result {
        Ok(record) => {
            tracing::info!(
                actor = ?actor_subject(&state, &headers),
                target = %record.id,
                "user password reset by admin"
            );
            state
                .audit_async(
                    "user_password_reset",
                    &[
                        ("actor", actor_subject(&state, &headers).as_deref().unwrap_or("unknown")),
                        ("target", &record.id),
                    ],
                )
                .await;
            Json(json!({ "updated": true, "id": record.id })).into_response()
        }
        Err(err) => classify_users_error(err),
    }
}

/// POST /dashboard/api/users — create a user.
pub async fn users_create(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let users = match users_store(&state) {
        Ok(u) => Arc::clone(u),
        Err(res) => return res,
    };
    let Some(id) = body.get("id").and_then(|v| v.as_str()).map(ToString::to_string) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing 'id' field" }))).into_response();
    };
    let Some(role) = body.get("role").and_then(|v| v.as_str()).map(ToString::to_string) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing 'role' field" }))).into_response();
    };
    let Some(password) = body.get("password").and_then(|v| v.as_str()).map(ToString::to_string) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing 'password' field" }))).into_response();
    };
    let actor = actor_subject(&state, &headers).unwrap_or_else(|| "unknown".to_string());
    let actor_cloned = actor.clone();
    let result = tokio::task::spawn_blocking(move || users.create(&id, &role, &password, &actor_cloned))
        .await
        .map_err(|e| anyhow::anyhow!("worker failed: {e}"))
        .and_then(|r| r);
    match result {
        Ok(record) => {
            tracing::info!(actor = %actor, via = ?actor_via(&state, &headers), target = %record.id, role = %record.role, "user created");
            state
                .audit_async(
                    "user_created",
                    &[
                        ("actor", &actor),
                        ("via", actor_via(&state, &headers).map(|v| v.as_str()).unwrap_or("")),
                        ("target", &record.id),
                        ("role", &record.role),
                    ],
                )
                .await;
            (
                StatusCode::CREATED,
                Json(json!({ "user": record.public() })),
            )
                .into_response()
        }
        Err(err) => classify_users_error(err),
    }
}

/// DELETE /dashboard/api/users/{id} — remove a user.
/// Enforces the last-admin invariant atomically inside `UsersFile`, revokes
/// all active sessions, and revokes all API keys owned by the deleted user.
pub async fn users_remove(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let users = match users_store(&state) {
        Ok(u) => Arc::clone(u),
        Err(res) => return res,
    };
    let target_id = id.clone();
    let result = tokio::task::spawn_blocking(move || users.delete(&target_id))
        .await
        .map_err(|e| anyhow::anyhow!("worker failed: {e}"))
        .and_then(|r| r);
    match result {
        Ok(record) => {
            let removed = state.sessions.delete_by_subject(&id);
            let keys_store = Arc::clone(&state.api_keys);
            let subject_for_keys = id.clone();
            let keys_revoked = match tokio::task::spawn_blocking(move || {
                keys_store.revoke_for_subject(&subject_for_keys)
            })
            .await
            {
                Ok(Ok(count)) => count,
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, target = %record.id, "failed to revoke API keys for deleted user");
                    0
                }
                Err(err) => {
                    tracing::warn!(error = %err, target = %record.id, "worker failed revoking API keys for deleted user");
                    0
                }
            };
            tracing::info!(
                actor = ?actor_subject(&state, &headers),
                via = ?actor_via(&state, &headers),
                target = %record.id,
                sessions_removed = removed,
                keys_revoked,
                "user deleted"
            );
            state
                .audit_async(
                    "user_deleted",
                    &[
                        ("actor", actor_subject(&state, &headers).as_deref().unwrap_or("unknown")),
                        ("via", actor_via(&state, &headers).map(|v| v.as_str()).unwrap_or("")),
                        ("target", &record.id),
                        ("sessions_removed", &removed.to_string()),
                        ("keys_revoked", &keys_revoked.to_string()),
                    ],
                )
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => classify_users_error(err),
    }
}

fn role_rank(role: &str) -> u8 {
    match role {
        "admin" => 0,
        "operator" => 1,
        _ => 2,
    }
}

/// Best-effort actor identity for audit logs (OIDC or local session only;
/// None for the break-glass token, which is intentionally not an identity).
fn actor_subject(state: &AppState, headers: &axum::http::HeaderMap) -> Option<String> {
    crate::oidc::session_for_request(state, headers).map(|(_, session)| session.subject)
}

fn actor_via(state: &AppState, headers: &axum::http::HeaderMap) -> Option<crate::oidc::SessionVia> {
    match crate::oidc::session_for_request(state, headers) {
        Some((_, session)) => Some(session.via),
        None => None,
    }
}

// ─── API keys API (owner-only; not admin-gated like users) ─────────

/// Identity resolved from the dashboard session. Any authenticated session
/// (OIDC or local) qualifies; the shared break-glass token is not an
/// identity and has no keys.
struct Caller {
    subject: String,
    email: Option<String>,
    role: String,
}

#[allow(clippy::result_large_err)]
fn caller_for_keys(state: &AppState, headers: &axum::http::HeaderMap) -> Result<Caller, Response> {
    let Some((_, session)) = crate::oidc::session_for_request(state, headers) else {
        if crate::auth::break_glass_presented(state, headers) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "the shared break-glass token cannot manage API keys; it is not an identity" })),
            )
                .into_response());
        }
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "dashboard authentication required" })),
        )
            .into_response());
    };
    Ok(Caller {
        subject: session.subject.clone(),
        email: session.email.clone(),
        role: session.role.as_str().to_string(),
    })
}

/// GET /dashboard/api/keys — the caller's own keys. The secret is never
/// returned; keys are mintable-and-listed only once.
pub async fn keys_list(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let caller = match caller_for_keys(&state, &headers) {
        Ok(c) => c,
        Err(res) => return res,
    };
    let rows = state.api_keys.list_for(&caller.subject);
    let rows: Vec<serde_json::Value> = rows.iter().map(|r| serde_json::json!({
        "id": r.id,
        "subject": r.subject,
        "email": r.email,
        "role": r.role,
        "created_at": r.created_at,
        "created_by": r.created_by,
        "last_used_at": r.last_used_at,
    })).collect();
    Json(json!({ "keys": rows, "in_memory": state.api_keys.mode() == crate::api_keys::KeyMode::InMemory })).into_response()
}

/// POST /dashboard/api/keys — mint a key owned by the caller. The token is
/// shown exactly once; the store keeps only the record.
pub async fn keys_create(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let caller = match caller_for_keys(&state, &headers) {
        Ok(c) => c,
        Err(res) => return res,
    };
    let keys_store = Arc::clone(&state.api_keys);
    let subject = caller.subject.clone();
    let email = caller.email.clone();
    let role = caller.role.clone();
    let result = tokio::task::spawn_blocking(move || {
        keys_store.mint(&subject, email.as_deref(), &role, &subject)
    })
    .await
    .map_err(|e| anyhow::anyhow!("worker failed: {e}"))
    .and_then(|r| r);
    match result {
        Ok(minted) => {
            tracing::info!(
                actor = %caller.subject,
                user_id = %caller.subject,
                key_id = %minted.id,
                "api key minted"
            );
            state
                .audit_async(
                    "api_key_minted",
                    &[("actor", &caller.subject), ("key_id", &minted.id)],
                )
                .await;
            (
                StatusCode::CREATED,
                Json(json!({
                    "id": minted.id,
                    "token": minted.token,
                })),
            )
                .into_response()
        }
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("subject is required") {
                (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
            } else {
                tracing::warn!(error = %msg, actor = %caller.subject, "failed to mint API key");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "failed to persist API key" })),
                )
                    .into_response()
            }
        }
    }
}

/// DELETE /dashboard/api/keys/{id} — revoke the caller's own key. Other
/// users' keys return 403 (owner-only, phase 2); unknown keys return 404.
pub async fn keys_revoke(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let caller = match caller_for_keys(&state, &headers) {
        Ok(c) => c,
        Err(res) => return res,
    };
    let own: Vec<_> = state.api_keys.list_for(&caller.subject);
    let target = own.into_iter().find(|r| r.id == id);
    match target {
        Some(record) => {
            let keys_store = Arc::clone(&state.api_keys);
            let kid = record.id.clone();
            let result = tokio::task::spawn_blocking(move || keys_store.revoke(&kid))
                .await
                .map_err(|e| anyhow::anyhow!("worker failed: {e}"))
                .and_then(|r| r);
            match result {
                Ok(_) => {
                    tracing::info!(
                        actor = %caller.subject,
                        key_id = %record.id,
                        "api key revoked"
                    );
                    state
                        .audit_async(
                            "api_key_revoked",
                            &[("actor", &caller.subject), ("key_id", &record.id)],
                        )
                        .await;
                    Json(json!({ "deleted": true, "id": record.id })).into_response()
                }
                Err(err) => {
                    tracing::warn!(error = %err, key_id = %record.id, "failed to revoke API key");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "failed to persist API key revocation" })),
                    )
                        .into_response()
                }
            }
        }
        None => {
            let exists = state.api_keys.admin_all().into_iter().any(|r| r.id == id);
            if exists {
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "cannot revoke another user's key" })),
                )
                    .into_response()
            } else {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "key not found" })),
                )
                    .into_response()
            }
        }
    }
}
