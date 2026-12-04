//! The Paddock dashboard: a self-contained HTML page plus a small JSON API
//! for queue status, wait-time stats, token usage, and job cancellation.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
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
  header { display: flex; justify-content: space-between; align-items: baseline; padding: 16px 24px; border-bottom: 1px solid #21262d; }
  h1 { font-size: 20px; margin: 0; }
  #updated { color: #8b949e; font-size: 13px; }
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
  <div id="updated">loading…</div>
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
    <table>
      <thead><tr>
        <th>ID</th><th>Subject</th><th>Created</th><th class="num">Last used</th><th></th>
      </tr></thead>
      <tbody id="admin-keys-body"></tbody>
    </table>
    <div id="admin-keys-status" class="empty"></div>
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
  refreshUsers();
  refreshPerUser();
  refreshKeys();
  refreshAdminKeys();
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

async function deleteUser(id, button) {
  if (!window.confirm("Delete user '" + id + "'? Their sessions will be invalidated.")) return;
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
            tracing::info!(
                id,
                backend = %pending.backend,
                model = %pending.model,
                actor = ?actor_subject(&state, &headers),
                "job cancelled by administrator"
            );
            state.audit("job_cancelled", &[
                ("id", &id.to_string()),
                ("backend", &pending.backend),
                ("model", &pending.model),
                ("actor", actor_subject(&state, &headers).as_deref().unwrap_or("unknown")),
            ]);
            // Attribute the cancellation to the acting admin (break-glass
            // token → sentinel, not a named user).
            if let Some(actor) = actor_subject(&state, &headers) {
                let caller = crate::state::CallerIdentity::named(&actor, None);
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
    match state.api_keys.rotate_file_key(new_key) {
        Ok(count) => {
            tracing::info!(records = count, "API keys file rotated");
            state.audit("keys_file_rotated", &[("records", &count.to_string())]);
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
        Some(record) => match state.api_keys.revoke(&record.id) {
            Ok(true) => {
                tracing::info!(
                    actor = ?actor_subject(&state, &headers),
                    key_id = %record.id,
                    target = %record.subject,
                    "api key revoked by admin"
                );
                state.audit("api_key_revoked", &[
                    ("actor", actor_subject(&state, &headers).as_deref().unwrap_or("unknown")),
                    ("target", &record.subject),
                    ("key_id", &record.id),
                    ("by", "admin"),
                ]);
                Json(json!({ "deleted": true, "id": record.id })).into_response()
            }
            Ok(false) => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "key not found" })),
            )
                .into_response(),
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response(),
        },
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

/// Count of admins the acting admin is not (for the last-admin guard).
fn admin_count(users: &crate::users::UsersFile) -> usize {
    users.count_admins()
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
        Ok(u) => u,
        Err(res) => return res,
    };
    let Some(role) = body.get("role").and_then(|r| r.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing 'role' field" })),
        )
            .into_response();
    };
    let target = match users.get(&id) {
        Some(record) => record,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("no user '{id}'") })),
            )
                .into_response()
        }
    };
    // Last-admin guard: removing or demoting the only admin is an error.
    if target.role == "admin" && role != "admin" && admin_count(users) <= 1 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "cannot demote the last admin" })),
        )
            .into_response();
    }
    match users.update_role(&id, role) {
        Ok(record) => {
            tracing::info!(actor = ?actor_subject(&state, &headers), via = ?actor_via(&state, &headers), target = %record.id, role = %record.role, "user role updated");
            state.audit("user_role_updated", &[
                ("actor", actor_subject(&state, &headers).as_deref().unwrap_or("unknown")),
                ("via", actor_via(&state, &headers).map(|v| v.as_str()).unwrap_or("")),
                ("target", &record.id),
                ("role", &record.role),
            ]);
            Json(json!({ "user": record.public() })).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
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
        Ok(u) => u,
        Err(res) => return res,
    };
    let Some(id) = body.get("id").and_then(|v| v.as_str()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing 'id' field" }))).into_response();
    };
    let Some(role) = body.get("role").and_then(|v| v.as_str()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing 'role' field" }))).into_response();
    };
    let Some(password) = body.get("password").and_then(|v| v.as_str()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing 'password' field" }))).into_response();
    };
    let actor = actor_subject(&state, &headers).unwrap_or_else(|| "unknown".to_string());
    match users.create(id, role, password, &actor) {
        Ok(record) => {
            tracing::info!(actor = %actor, via = ?actor_via(&state, &headers), target = %record.id, role = %record.role, "user created");
            state.audit("user_created", &[
                ("actor", &actor),
                ("via", actor_via(&state, &headers).map(|v| v.as_str()).unwrap_or("")),
                ("target", &record.id),
                ("role", &record.role),
            ]);
            (
                StatusCode::CREATED,
                Json(json!({ "user": record.public() })),
            )
                .into_response()
        }
        Err(err) => {
            // Distinguish id conflicts from other validation failures.
            let msg = err.to_string();
            let status = if msg.contains("already exists") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, Json(json!({ "error": msg }))).into_response()
        }
    }
}

/// DELETE /dashboard/api/users/{id} — remove a user.
pub async fn users_remove(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let users = match users_store(&state) {
        Ok(u) => u,
        Err(res) => return res,
    };
    let target = match users.get(&id) {
        Some(record) => record,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("no user '{id}'") })),
            )
                .into_response()
        }
    };
    // Last-admin guard: cannot delete the only admin.
    if target.role == "admin" && admin_count(users) <= 1 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "cannot delete the last admin" })),
        )
            .into_response();
    }
    match users.delete(&id) {
        Ok(record) => {
            let removed = state.sessions.delete_by_subject(&id);
            tracing::info!(actor = ?actor_subject(&state, &headers), via = ?actor_via(&state, &headers), target = %record.id, sessions_removed = removed, "user deleted");
            state.audit("user_deleted", &[
                ("actor", actor_subject(&state, &headers).as_deref().unwrap_or("unknown")),
                ("via", actor_via(&state, &headers).map(|v| v.as_str()).unwrap_or("")),
                ("target", &record.id),
                ("sessions_removed", &removed.to_string()),
            ]);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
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
    match state.api_keys.mint(
        &caller.subject,
        caller.email.as_deref(),
        &caller.role,
        &caller.subject,
    ) {
        Ok(minted) => {
            tracing::info!(
                actor = %caller.subject,
                user_id = %caller.subject,
                key_id = %minted.id,
                "api key minted"
            );
            state.audit("api_key_minted", &[("actor", &caller.subject), ("key_id", &minted.id)]);
            (
                StatusCode::CREATED,
                Json(json!({
                    "id": minted.id,
                    "token": minted.token,
                })),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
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
        Some(record) => match state.api_keys.revoke(&record.id) {
            Ok(_) => {
                tracing::info!(
                    actor = %caller.subject,
                    key_id = %record.id,
                    "api key revoked"
                );
                state.audit("api_key_revoked", &[("actor", &caller.subject), ("key_id", &record.id)]);
                Json(json!({ "deleted": true, "id": record.id })).into_response()
            }
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response(),
        },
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
