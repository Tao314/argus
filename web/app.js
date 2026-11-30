/* Argus v1.0 web — pure static, no build, no CDN.
 * Real backend fields only (server/app.py):
 *  GET  /api/hosts            -> {hosts:[{agent_id,name,os,arch,status,metric_scope,
 *    cpu_pct,mem_pct,disk_pct,disk_mount,net_rx_mbps,net_tx_mbps,load1,load5,load15,
 *    uptime_sec,agent_version,last_report_at,batch_id,
 *    points:[{ts,cpu_pct,mem_pct,disk_pct,disk_mount,net_rx_mbps,net_tx_mbps,
 *    load1,load5,load15,uptime_sec}]}], total}
 *    points = the latest report batch (<=12), oldest first; the overview
 *    plays it back so the card looks live between the Agent's reports
 *    (default 10 s sample, 120 s report, 12 real points per batch).
 *    Playback is 1 s interpolation: between two adjacent real points the
 *    displayed value moves one linear step per second; a real point is
 *    always shown exactly when its time comes, the last real point is
 *    held when the batch runs out, and nothing is ever extrapolated.
 *    The 1 s movement is display interpolation only -- the real
 *    measurement is still one sample per sample interval (default 10 s).
 *    Load shows all three values.
 *    processes = Top processes of the latest batch (per-batch snapshot).
 *  GET  /api/hosts/{id}       -> {agent_id,name,os,arch,status,metric_scope,
 *    agent_version,restart_count,spool_backlog,last_report_at,
 *    cpu:{avg,max,latest,p95},
 *    latest:{cpu_pct,mem_pct,disk_pct,disk_mount,load1,load5,load15,uptime_sec}}
 *  POST /api/hosts            -> {agent_id,name,bootstrap_token,install_command}
 *  POST /api/hosts/{id}/reissue-install -> {agent_id,name,bootstrap_token,install_command}
 *  DELETE /api/hosts/{id}     -> {deleted:true, agent_id} (same for unknown ids)
 *  GET  /api/hosts?deleted=1  -> deleted hosts only (with deleted_at, cleanup_confirmed)
 *  POST /api/auth/send-code   {email,purpose:"register"} -> {sent:true}
 *  POST /api/auth/register    {email,code,password} -> {token,user}
 *  POST /api/auth/login       {email,password} -> {token,user}
 *  GET  /api/auth/me          -> {id,email,role,created_at}
 * NOTE: there is no GET /api/overview in app.py — the overview uses GET /api/hosts.
 * There is no time-series or process endpoint yet, so history charts and the
 * process table honestly render N/A instead of faked data.
 */
(function () {
  "use strict";
  var t = function (k) { return window.I18N.t(k); };
  var TOKEN_KEY = "argus_token";
  var ALERT_KEY = "argus_alert_settings";
  // Fetch interval, in ms. Follows the centre's sample interval
  // (GET /api/hosts returns it); defaults to the 10 s sample interval.
  var pollMs = 10000;
  // Display step, in ms. Fixed at 1 s and decoupled from the sample
  // interval: between two real points we interpolate DISPLAY_MS steps.
  var DISPLAY_MS = 1000;
  // Current sample interval in seconds (from the latest /api/hosts).
  var sampleSec = 10;
  var STATUS_ORDER = { Offline: 0, Critical: 1, Warning: 2, Normal: 3 };
  var STATUS_ICON = { Normal: "✓", Warning: "⚠", Critical: "✖", Offline: "⊘" };
  var STATUS_CLASS = { Normal: "normal", Warning: "warning", Critical: "critical", Offline: "offline" };
  var pollTimer = null;
  var displayTimer = null;
  var currentView = "login";
  var overviewSig = ""; // host set + statuses; rebuild cards only when it changes
  var playback = {}; // agent_id -> {batchId, points, idx, step, sampleSec, host}
  var detailSig = ""; // agent_id + status + batch_id; rebuild detail only when it changes
  var detailState = null; // {agentId, batchId, points, idx, step, sampleSec, host, offline, procsPrev, procsCurr, sparks}
  var currentDetailId = null;
  var showDeleted = false;
  var range = "1h"; // shared history range for the whole detail page (1h/24h/7d)

  function $(s, r) { return (r || document).querySelector(s); }
  function $all(s, r) { return Array.prototype.slice.call((r || document).querySelectorAll(s)); }
  function esc(s) {
    return String(s == null ? "" : s).replace(/[&<>"']/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
    });
  }
  /* The centre address inside an install command must be the address this
     page was actually opened from. The backend tries to detect it from the
     request, but a reverse proxy that does not forward the Host header
     makes it see 127.0.0.1 -- so the browser fixes the command itself:
     replace the base URL (curl address and --centre, same value twice)
     with window.location.origin. When the page is opened locally the
     origin is 127.0.0.1, so nothing changes. */
  function fixInstallCommand(cmd) {
    try {
      var origin = window.location.origin;
      if (!origin || origin.indexOf("http") !== 0) return cmd;
      var m = String(cmd).match(/curl -fsSL (\S+?)\/install\.sh/);
      if (!m || m[1] === origin) return cmd;
      return String(cmd).split(m[1]).join(origin);
    } catch (e) { return cmd; }
  }
  function toast(msg) {
    var old = $(".toast"); if (old) old.remove();
    var el = document.createElement("div");
    el.className = "toast"; el.textContent = msg;
    document.body.appendChild(el);
    setTimeout(function () { el.remove(); }, 3000);
  }

  /* ---------- API ---------- */
  function token() { return localStorage.getItem(TOKEN_KEY) || ""; }
  function api(path, opts) {
    opts = opts || {};
    var headers = { "Content-Type": "application/json" };
    var tk = token();
    if (tk) headers["Authorization"] = "Bearer " + tk;
    return fetch(path, {
      method: opts.method || "GET",
      headers: headers,
      body: opts.body ? JSON.stringify(opts.body) : undefined
    }).then(function (res) {
      return res.json().catch(function () { return {}; }).then(function (data) {
        if (!res.ok) {
          var err = new Error((data && data.detail) || t("load_failed"));
          err.status = res.status; throw err;
        }
        return data;
      });
    }).catch(function (e) {
      if (e instanceof TypeError) throw new Error(t("network_error"));
      throw e;
    });
  }

  /* ---------- views / routing ---------- */
  var VIEWS = ["login", "overview", "detail", "settings"];
  function show(view) {
    VIEWS.forEach(function (v) {
      var el = $("#view-" + v);
      if (el) el.style.display = v === view ? "" : "none";
    });
    $("#topbar").style.display = view === "login" ? "none" : "";
    currentView = view;
    stopPoll(); stopDisplay();
    if (view === "overview") { loadOverview(); restartPoll(loadOverview); startDisplay(); }
    if (view === "detail" && currentDetailId) { loadDetail(); restartPoll(loadDetail); startDisplay(); }
    if (view === "settings") renderSettings();
  }
  function stopPoll() { if (pollTimer) { clearInterval(pollTimer); pollTimer = null; } }
  function restartPoll(fn) { stopPoll(); pollTimer = setInterval(fn, pollMs); }
  function stopDisplay() { if (displayTimer) { clearInterval(displayTimer); displayTimer = null; } }
  function startDisplay() { stopDisplay(); displayTimer = setInterval(displayTick, DISPLAY_MS); }
  // The centre may change the sample interval from the settings page;
  // the fetch interval follows it. An illegal or missing value keeps
  // the 10 s default.
  function applyPollInterval(sample, fn) {
    sampleSec = (sample >= 2 && sample <= 60) ? sample : 10;
    var ms = sampleSec * 1000;
    if (ms !== pollMs) { pollMs = ms; if (fn) restartPoll(fn); }
  }
  function go(hash) { location.hash = hash; }
  function route() {
    var h = (location.hash || "#/overview").replace(/^#\/?/, "");
    if (!token()) { show("login"); return; }
    if (h === "login") { show("login"); return; }
    if (h === "settings") { show("settings"); return; }
    if (h.indexOf("hosts/") === 0) {
      currentDetailId = decodeURIComponent(h.slice(6));
      show("detail"); return;
    }
    show("overview");
  }
  window.addEventListener("hashchange", route);

  /* ---------- formatting ---------- */
  function fmtPct(v) { return v == null ? "N/A" : (Math.round(v * 10) / 10) + "%"; }
  function fmtNum(v, unit) { return v == null ? "N/A" : (Math.round(v * 100) / 100) + (unit || ""); }
  function fmtUptime(sec) {
    if (sec == null) return "N/A";
    var d = Math.floor(sec / 86400), h = Math.floor(sec % 86400 / 3600), m = Math.floor(sec % 3600 / 60);
    if (t("app_name") === "Argus" && document.documentElement.lang === "en") {
      return (d ? d + "d " : "") + h + "h " + m + "m";
    }
    return (d ? d + "天 " : "") + h + "小时 " + m + "分钟";
  }
  function fmtTime(iso) {
    if (!iso) return "N/A";
    var d = new Date(iso);
    return isNaN(d.getTime()) ? "N/A" : d.toLocaleString();
  }
  function statusBadge(status) {
    var cls = STATUS_CLASS[status] || "offline";
    var label = t("status_" + cls);
    return '<span class="badge badge-' + cls + '"><i class="bi">' +
      (STATUS_ICON[status] || "⊘") + "</i>" + esc(label) + "</span>";
  }
  function barClass(v, status) {
    if (status === "Offline") return "off";
    if (v == null) return "";
    if (v >= 95) return "crit";
    if (v >= 80) return "warn";
    return "";
  }

  /* ---------- auth ---------- */
  function setToken(tk) { if (tk) localStorage.setItem(TOKEN_KEY, tk); }
  function logout() {
    localStorage.removeItem(TOKEN_KEY);
    currentDetailId = null; go("#/login"); show("login");
  }
  function showAuthError(msg) {
    ["#auth-err", "#auth-err-reg"].forEach(function (s) { var e = $(s); if (e) e.textContent = msg || ""; });
  }
  function bindAuth() {
    var loginForm = $("#form-login"), regForm = $("#form-register");
    $("#tab-login").addEventListener("click", function () {
      loginForm.style.display = ""; regForm.style.display = "none";
      $("#tab-login").classList.add("active"); $("#tab-register").classList.remove("active");
      showAuthError("");
    });
    $("#tab-register").addEventListener("click", function () {
      loginForm.style.display = "none"; regForm.style.display = "";
      $("#tab-register").classList.add("active"); $("#tab-login").classList.remove("active");
      showAuthError("");
    });
    loginForm.addEventListener("submit", function (ev) {
      ev.preventDefault(); showAuthError("");
      var btn = $("#btn-login"); btn.disabled = true;
      api("/api/auth/login", { method: "POST", body: {
        email: $("#login-email").value.trim(),
        password: $("#login-password").value
      } }).then(function (data) {
        setToken(data.token); $("#me-email").textContent = data.user ? data.user.email : "";
        go("#/overview"); route();
      }).catch(function (e) { showAuthError(e.message); })
        .finally(function () { btn.disabled = false; });
    });
    var cooldown = 0, cdTimer = null;
    function tickCodeBtn() {
      var b = $("#btn-send-code");
      if (cooldown <= 0) { b.disabled = false; b.textContent = t("send_code"); return; }
      b.disabled = true; b.textContent = t("send_code_wait").replace("{n}", cooldown);
      cooldown -= 1;
      cdTimer = setTimeout(tickCodeBtn, 1000);
    }
    $("#btn-send-code").addEventListener("click", function () {
      var email = $("#reg-email").value.trim();
      if (!email) { showAuthError(t("login_email")); return; }
      showAuthError("");
      api("/api/auth/send-code", { method: "POST", body: { email: email, purpose: "register" } })
        .then(function () { toast(t("code_sent")); cooldown = 60; tickCodeBtn(); })
        .catch(function (e) { showAuthError(e.message); });
    });
    regForm.addEventListener("submit", function (ev) {
      ev.preventDefault(); showAuthError("");
      var btn = $("#btn-register"); btn.disabled = true;
      api("/api/auth/register", { method: "POST", body: {
        email: $("#reg-email").value.trim(),
        code: $("#reg-code").value.trim(),
        password: $("#reg-password").value
      } }).then(function (data) {
        setToken(data.token); $("#me-email").textContent = data.user ? data.user.email : "";
        go("#/overview"); route();
      }).catch(function (e) { showAuthError(e.message); })
        .finally(function () { btn.disabled = false; });
    });
    $("#btn-logout").addEventListener("click", logout);
    if (cdTimer) clearTimeout(cdTimer);
  }

  /* ---------- overview ---------- */
  function loadOverview() {
    api("/api/hosts" + (showDeleted ? "?deleted=1" : "")).then(function (data) {
      applyPollInterval(data.sample_interval_sec, loadOverview);
      renderOverview(data.hosts || [], showDeleted);
      syncPlayback(data.hosts || []);
    }).catch(function (e) {
      if (e.status === 401) { logout(); return; }
      var c = $("#hosts-grid");
      if (c) c.innerHTML = '<div class="card empty">' + esc(e.message) + "</div>";
    });
  }
  function metricBar(label, value, status, extra, field) {
    var pct = value == null ? 0 : Math.max(0, Math.min(100, value));
    var valAttr = field ? ' data-field="' + field + '"' : "";
    var barAttr = field ? ' data-bar="' + field + '"' : "";
    // The disk mount lives in its own span (always present for disk) so
    // playback can update it in place.
    var extraHtml = field === "disk"
      ? ' <span data-field="disk-mount">' + esc(extra || "") + "</span>"
      : (extra ? " · " + esc(extra) : "");
    return '<div class="metric"><div class="metric-label"><span>' + esc(label) + extraHtml +
      '</span><span class="metric-value"' + valAttr + ">" + fmtPct(value) + "</span></div>" +
      '<div class="bar ' + barClass(value, status) + '"><i' + barAttr + ' style="width:' + pct + '%"></i></div></div>';
  }
  function renderOverview(hosts, deletedView) {
    var counts = { Normal: 0, Warning: 0, Critical: 0, Offline: 0 };
    hosts.forEach(function (h) { if (counts[h.status] !== undefined) counts[h.status] += 1; });
    $("#stat-total").textContent = hosts.length;
    $("#stat-normal").textContent = counts.Normal;
    $("#stat-warning").textContent = counts.Warning;
    $("#stat-critical").textContent = counts.Critical;
    $("#stat-offline").textContent = counts.Offline;
    var grid = $("#hosts-grid");
    if (!hosts.length) {
      grid.innerHTML = '<div class="card empty">' + esc(deletedView ? t("deleted_empty") : t("no_hosts")) + "</div>";
      overviewSig = ""; playback = {};
      return;
    }
    // Rebuild the cards only when the host set or a status changes.
    // (Order-insensitive: within one status the backend order moves
    // with last_report_at, and that must not reshuffle the cards.)
    // Otherwise the 1 s display tick only updates numbers in place, so the
    // cards never flicker or jump while the values move.
    var sig = hosts.map(function (h) { return h.agent_id + ":" + h.status; }).sort().join("|") +
      (deletedView ? "|del" : "");
    if (sig === overviewSig && grid.children.length) return;
    overviewSig = sig;
    grid.innerHTML = hosts.map(function (h) {
      var off = h.status === "Offline";
      var net = (h.net_rx_mbps == null && h.net_tx_mbps == null)
        ? "N/A"
        : "↓ " + fmtNum(h.net_rx_mbps, " Mbps") + "  ↑ " + fmtNum(h.net_tx_mbps, " Mbps");
      var scope = h.metric_scope === "container"
        ? '<span class="faint"> · ' + esc(t("scope_container")) + "</span>" : "";
      var badge = deletedView
        ? '<span class="badge badge-offline"><i class="bi">⊘</i>' + esc(t("deleted_badge")) + "</span>"
        : statusBadge(h.status);
      var foot = deletedView
        ? '<div class="muted" style="margin-top:4px">' +
          esc(h.cleanup_confirmed ? t("cleanup_confirmed") : t("cleanup_pending")) +
          (h.deleted_at ? " · " + fmtTime(h.deleted_at) : "") + "</div>"
        : (off
          ? '<div class="muted" style="margin-top:4px">⚠ ' + esc(t("last_known")) + " · " + esc(t("last_seen")) + ": " + '<span data-field="lastseen">' + fmtTime(h.last_report_at) + "</span></div>"
          : '<div class="muted" style="margin-top:4px">' + esc(t("last_seen")) + ": " + '<span data-field="lastseen">' + fmtTime(h.last_report_at) + "</span></div>") +
          '<div class="row" style="margin-top:10px">' +
          '<button class="btn btn-secondary btn-sm" data-act="reissue">' + esc(t("reissue_install")) + "</button>" +
          '<button class="btn btn-danger btn-sm" data-act="delete">' + esc(t("delete_host")) + "</button></div>";
      return '<article class="card host-card' + (off ? " offline" : "") + '" data-id="' + esc(h.agent_id) + '">' +
        '<div class="row-between"><b>' + esc(h.name) + "</b>" + badge + "</div>" +
        '<div class="muted">' + esc(h.os || "") + (h.arch ? " · " + esc(h.arch) : "") + scope + "</div>" +
        metricBar(t("cpu"), h.cpu_pct, h.status, "", "cpu") +
        metricBar(t("memory"), h.mem_pct, h.status, "", "mem") +
        metricBar(t("disk"), h.disk_pct, h.status, h.disk_mount ? t("disk_worst") + " " + h.disk_mount : "", "disk") +
        '<div class="metric"><div class="metric-label"><span>' + esc(t("network")) + '</span><span class="metric-value" data-field="net">' + esc(net) + "</span></div></div>" +
        '<div class="metric"><div class="metric-label"><span>' + esc(t("load")) + '</span><span class="metric-value">' +
        '<span data-field="load1">' + fmtNum(h.load1) + "</span> / " +
        '<span data-field="load5">' + fmtNum(h.load5) + "</span> / " +
        '<span data-field="load15">' + fmtNum(h.load15) + "</span></span></div></div>" +
        '<div class="muted" style="margin-top:8px">' + esc(t("uptime")) + ": " + '<span data-field="uptime">' + fmtUptime(h.uptime_sec) + "</span>" +
        " · " + esc(t("agent_version")) + ": " + esc(h.agent_version || "N/A") + "</div>" +
        foot +
        "</article>";
    }).join("");
    $all(".host-card", grid).forEach(function (el) {
      el.addEventListener("click", function (e) {
        if (e.target.closest("button")) return; // action buttons handle themselves
        if (showDeleted) return; // deleted hosts have no detail page
        go("#/hosts/" + encodeURIComponent(el.getAttribute("data-id")));
      });
      var re = el.querySelector('[data-act="reissue"]');
      if (re) re.addEventListener("click", function (e) { e.stopPropagation(); openReissueModal(el.getAttribute("data-id")); });
      var del = el.querySelector('[data-act="delete"]');
      if (del) del.addEventListener("click", function (e) { e.stopPropagation(); openDeleteModal(el.getAttribute("data-id")); });
    });
  }

  /* ---------- 1 s interpolated playback (overview + detail) ----------
   * The Agent samples every sample interval (default 10 s) but reports
   * one batch per report interval (default 120 s), so without playback
   * the numbers would only move once per batch. The backend returns the
   * latest batch's real points; the frontend shows one linear step per
   * second between two adjacent real points, so the numbers jump every
   * second like a 1 s live feed.
   * This is DISPLAY interpolation only: the real measurement is still
   * one sample per sample interval. A real point is always shown exactly
   * when its time comes (step boundary); when the batch runs out we hold
   * the last real point -- never extrapolate past the data. A new batch
   * restarts playback from its first real point, so a late batch snaps
   * to real values at once: no drift, no accumulated error. Offline
   * cards/hosts never play: they keep last-known values.
   * Network is interpolated as the per-sample rate (the backend stores
   * rates, not cumulative counters); linear on the rate is the honest
   * choice there. Missing values stay N/A: a null endpoint falls back
   * to the other endpoint, never to a faked 0.
   * Fetching (every sample interval) only brings new batches; the 1 s
   * display timer does all the moving. Polling keeps running in a
   * background tab; browsers may throttle hidden-tab timers, so we
   * refresh immediately on visibility return. */
  function lerpNum(a, b, frac) {
    if (a == null) return b;
    if (b == null) return a;
    return a + (b - a) * frac;
  }
  function interpPoint(p0, p1, frac) {
    return {
      cpu_pct: lerpNum(p0.cpu_pct, p1.cpu_pct, frac),
      mem_pct: lerpNum(p0.mem_pct, p1.mem_pct, frac),
      disk_pct: lerpNum(p0.disk_pct, p1.disk_pct, frac),
      disk_mount: p0.disk_mount,
      net_rx_mbps: lerpNum(p0.net_rx_mbps, p1.net_rx_mbps, frac),
      net_tx_mbps: lerpNum(p0.net_tx_mbps, p1.net_tx_mbps, frac),
      load1: lerpNum(p0.load1, p1.load1, frac),
      load5: lerpNum(p0.load5, p1.load5, frac),
      load15: lerpNum(p0.load15, p1.load15, frac),
      uptime_sec: lerpNum(p0.uptime_sec, p1.uptime_sec, frac)
    };
  }
  // The point to display right now, without stepping: the next real
  // point exactly at its boundary, an interpolated point in between,
  // or the last real point once the batch runs out.
  function currentPoint(st) {
    var n = st.points.length;
    if (st.idx >= n - 1) return st.points[n - 1];
    var frac = st.step / st.sampleSec;
    return frac === 0 ? st.points[st.idx]
      : interpPoint(st.points[st.idx], st.points[st.idx + 1], frac);
  }
  // Advance one 1 s step, then return the point to display.
  function advanceState(st) {
    var n = st.points.length;
    if (st.idx < n - 1) {
      st.step += 1;
      if (st.step >= st.sampleSec) { st.idx += 1; st.step = 0; }
    }
    return currentPoint(st);
  }
  // Progress through the whole batch, 0..1: drives the process-table
  // interpolation (previous batch snapshot -> current batch snapshot).
  function batchProgress(st) {
    var n = st.points.length;
    if (n <= 1 || st.idx >= n - 1) return 1;
    return (st.idx + st.step / st.sampleSec) / (n - 1);
  }
  function displayTick() {
    if (currentView === "overview") overviewTick();
    else if (currentView === "detail") detailTick();
  }
  function overviewTick() {
    if (showDeleted) return;
    Object.keys(playback).forEach(function (id) {
      var st = playback[id];
      var card = gridCard(id);
      if (!card || !st.points.length) return;
      paintValues(card, advanceState(st), st.host);
    });
  }
  function syncPlayback(hosts) {
    if (showDeleted) return;
    hosts.forEach(function (h) {
      var card = gridCard(h.agent_id);
      if (!card) return;
      if (h.status === "Offline") {
        if (playback[h.agent_id]) { delete playback[h.agent_id]; paintValues(card, h, h); }
        return;
      }
      var pts = h.points || [];
      var st = playback[h.agent_id];
      if (pts.length) {
        if (!st || st.batchId !== h.batch_id) {
          st = playback[h.agent_id] = { batchId: h.batch_id, points: pts, idx: 0, step: 0, sampleSec: sampleSec, host: h };
          paintValues(card, pts[0], h); // snap to the first real point
        } else {
          st.host = h; // keep status/lastseen fresh; idx/step keep running
        }
      } else {
        // No batch history (host reported before this build): hold latest scalars.
        if (st) delete playback[h.agent_id];
        paintValues(card, h, h);
      }
    });
  }

  /* ---------- detail playback ----------
   * Same 1 s interpolation as the overview, driven by the row's batch
   * points. Numeric values move every second; the sparklines are drawn
   * once per batch from real points only, and only the head dot moves;
   * the process table interpolates between the previous and current
   * batch snapshots (matched by PID) over the batch. History aggregates
   * (Avg/Max/p95) are static per batch and never interpolated. Offline
   * holds the last real point. */
  function sparkGeom(points, getVal) {
    var nums = points.map(getVal).filter(function (v) { return v != null; });
    var lo = nums.length ? Math.min.apply(null, nums) : 0;
    var hi = nums.length ? Math.max.apply(null, nums) : 1;
    if (hi - lo < 1e-9) hi = lo + 1;
    return { n: points.length, lo: lo, hi: hi };
  }
  function sparkXY(g, i, frac, value) {
    var x = 2 + ((i + frac) / Math.max(1, g.n - 1)) * 116;
    var y = value == null ? null : 2 + (1 - (value - g.lo) / (g.hi - g.lo)) * 32;
    return { x: x.toFixed(1), y: y == null ? null : y.toFixed(1) };
  }
  // SVG sparkline: one polyline segment per contiguous run of real
  // points (a null breaks the line instead of being bridged), plus a
  // head dot the display tick moves. viewBox 120x36.
  function sparkSVG(key, points, getVal) {
    if (points.length < 2) return "";
    var g = sparkGeom(points, getVal);
    var segs = [], run = [];
    function flush() {
      if (run.length > 1) segs.push('<polyline points="' + run.join(" ") + '" fill="none" stroke="#2563EB" stroke-width="1.5"/>');
      else if (run.length === 1) segs.push('<circle cx="' + run[0].split(",")[0] + '" cy="' + run[0].split(",")[1] + '" r="2" fill="#2563EB"/>');
      run = [];
    }
    points.forEach(function (p, i) {
      var v = getVal(p);
      if (v == null) { flush(); return; }
      var xy = sparkXY(g, i, 0, v);
      run.push(xy.x + "," + xy.y);
    });
    flush();
    if (!segs.length) return "";
    var head = sparkXY(g, 0, 0, getVal(points[0]));
    return '<svg class="spark-svg" viewBox="0 0 120 36" preserveAspectRatio="none">' +
      segs.join("") +
      '<circle data-head="' + key + '" cx="' + head.x + '" cy="' + (head.y == null ? 18 : head.y) + '" r="3" fill="#2563EB"/></svg>';
  }
  function buildSparkGeoms(points) {
    return {
      cpu: sparkGeom(points, function (p) { return p.cpu_pct; }),
      mem: sparkGeom(points, function (p) { return p.mem_pct; }),
      disk: sparkGeom(points, function (p) { return p.disk_pct; }),
      net: sparkGeom(points, function (p) { return p.net_rx_mbps; }),
      load: sparkGeom(points, function (p) { return p.load1; })
    };
  }
  function paintDetail(vals, host, progress, st) {
    var body = $("#detail-body");
    if (!body) return;
    var status = (host && host.status) || "Normal";
    function setF(field, text) {
      var el = body.querySelector('[data-field="' + field + '"]');
      if (el) el.textContent = text;
    }
    function setBar(field, value) {
      var bar = body.querySelector('[data-bar="' + field + '"]');
      if (bar) {
        bar.style.width = (value == null ? 0 : Math.max(0, Math.min(100, value))) + "%";
        bar.parentElement.className = "bar " + barClass(value, status);
      }
      setF(field, fmtPct(value));
    }
    setBar("cpu", vals.cpu_pct);
    setBar("mem", vals.mem_pct);
    setBar("disk", vals.disk_pct);
    var dm = body.querySelector('[data-field="disk-mount"]');
    if (dm) dm.textContent = vals.disk_mount ? t("disk_worst") + " " + vals.disk_mount : "";
    setF("d-sum-cpu", fmtPct(vals.cpu_pct));
    setF("d-sum-mem", fmtPct(vals.mem_pct));
    setF("d-sum-disk", fmtPct(vals.disk_pct));
    var net = (vals.net_rx_mbps == null && vals.net_tx_mbps == null)
      ? "N/A" : "↓ " + fmtNum(vals.net_rx_mbps, " Mbps") + "  ↑ " + fmtNum(vals.net_tx_mbps, " Mbps");
    setF("d-sum-net", net);
    setF("d-net-val", net);
    ["load1", "load5", "load15"].forEach(function (k) {
      setF("d-sum-" + k, fmtNum(vals[k]));
      setF("d-cpu-" + k, fmtNum(vals[k]));
    });
    setF("d-cpu-cur", fmtPct(vals.cpu_pct));
    setF("d-mem-val", fmtPct(vals.mem_pct));
    setF("d-disk-val", fmtPct(vals.disk_pct));
    setF("d-sum-uptime", fmtUptime(vals.uptime_sec));
    setF("d-uptime-val", fmtUptime(vals.uptime_sec));
    // Sparkline heads: move along the real-points curve.
    if (st && st.sparks && st.points.length > 1) {
      var heads = { cpu: vals.cpu_pct, mem: vals.mem_pct, disk: vals.disk_pct,
                    net: vals.net_rx_mbps, load: vals.load1 };
      var frac = st.idx >= st.points.length - 1 ? 0 : st.step / st.sampleSec;
      Object.keys(heads).forEach(function (key) {
        var el = body.querySelector('[data-head="' + key + '"]');
        if (!el) return;
        var xy = sparkXY(st.sparks[key], st.idx, frac, heads[key]);
        if (xy.y == null) { el.setAttribute("visibility", "hidden"); return; }
        el.setAttribute("visibility", "visible");
        el.setAttribute("cx", xy.x);
        el.setAttribute("cy", xy.y);
      });
    }
    // Process table: matched PIDs glide from the previous batch snapshot
    // to the current one; a process only in the current snapshot shows
    // its real value as-is (no faked ramp).
    if (st) {
      var prev = {};
      (st.procsPrev || []).forEach(function (p) { prev[p.pid] = p; });
      (st.procsCurr || []).forEach(function (p) {
        var q = prev[p.pid];
        var cpu = q ? lerpNum(q.cpu_pct, p.cpu_pct, progress) : p.cpu_pct;
        var mem = q ? lerpNum(q.mem_mb, p.mem_mb, progress) : p.mem_mb;
        var cEl = body.querySelector('[data-proc-cpu="' + p.pid + '"]');
        if (cEl) cEl.textContent = fmtNum(cpu) + "%";
        var mEl = body.querySelector('[data-proc-mem="' + p.pid + '"]');
        if (mEl) mEl.textContent = fmtNum(mem) + " MB";
      });
    }
  }
  function detailTick() {
    var st = detailState;
    if (!st || !st.points.length || st.offline) return;
    paintDetail(advanceState(st), st.host, batchProgress(st), st);
  }
  function syncDetail(d, row, prevProcs) {
    var pts = (row && row.points) || [];
    if (!row || d.status === "Offline") {
      // Frozen at the last real point; never interpolate or extrapolate.
      var last = pts.length ? pts[pts.length - 1] : (d.latest || {});
      if (detailState) {
        detailState.offline = true;
        paintDetail(last, d, 1, detailState);
      } else if (pts.length) {
        paintDetail(last, d, 1, { points: pts, idx: pts.length - 1, step: 0,
          sampleSec: sampleSec, procsPrev: [], procsCurr: row.processes || [],
          sparks: buildSparkGeoms(pts) });
      }
      return;
    }
    if (detailState && detailState.agentId === d.agent_id && detailState.batchId === row.batch_id) {
      detailState.host = d; detailState.offline = false;
      paintDetail(currentPoint(detailState), d, batchProgress(detailState), detailState);
      return;
    }
    detailState = {
      agentId: d.agent_id, batchId: row.batch_id, points: pts, idx: 0, step: 0,
      sampleSec: sampleSec, host: d, offline: false,
      procsPrev: prevProcs || (detailState ? detailState.procsCurr : []),
      procsCurr: row.processes || [],
      sparks: buildSparkGeoms(pts)
    };
    if (pts.length) paintDetail(pts[0], d, 0, detailState);
    else paintDetail(d.latest || {}, d, 1, detailState);
  }
  function updateDetail(d, row) {
    var batchId = row && row.batch_id;
    var sig = (d.agent_id || "") + ":" + d.status + ":" + (batchId || "");
    if (sig !== detailSig) {
      detailSig = sig;
      // Keep the previous batch's processes across the rebuild: the
      // process table interpolates from them to the new snapshot.
      var prevProcs = detailState ? detailState.procsCurr : null;
      renderDetail(d, row); // full rebuild incl. sparklines + process rows
      detailState = null;
      syncDetail(d, row, prevProcs);
      return;
    }
    syncDetail(d, row);
  }
  function setMetric(card, field, value, status) {
    var v = card.querySelector('[data-field="' + field + '"]');
    if (v) v.textContent = fmtPct(value);
    var bar = card.querySelector('[data-bar="' + field + '"]');
    if (bar) {
      bar.style.width = (value == null ? 0 : Math.max(0, Math.min(100, value))) + "%";
      bar.parentElement.className = "bar " + barClass(value, status);
    }
  }
  function paintValues(card, vals, h) {
    setMetric(card, "cpu", vals.cpu_pct, h.status);
    setMetric(card, "mem", vals.mem_pct, h.status);
    setMetric(card, "disk", vals.disk_pct, h.status);
    var dm = card.querySelector('[data-field="disk-mount"]');
    if (dm) dm.textContent = vals.disk_mount ? t("disk_worst") + " " + vals.disk_mount : "";
    var net = card.querySelector('[data-field="net"]');
    if (net) {
      net.textContent = (vals.net_rx_mbps == null && vals.net_tx_mbps == null)
        ? "N/A"
        : "↓ " + fmtNum(vals.net_rx_mbps, " Mbps") + "  ↑ " + fmtNum(vals.net_tx_mbps, " Mbps");
    }
    // Load 1 / 5 / 15 move together; a missing one shows N/A, never 0.
    ["load1", "load5", "load15"].forEach(function (k) {
      var el = card.querySelector('[data-field="' + k + '"]');
      if (el) el.textContent = fmtNum(vals[k]);
    });
    var up = card.querySelector('[data-field="uptime"]');
    if (up) up.textContent = fmtUptime(vals.uptime_sec != null ? vals.uptime_sec : h.uptime_sec);
    var ls = card.querySelector('[data-field="lastseen"]');
    if (ls) ls.textContent = fmtTime(h.last_report_at);
  }
  function gridCard(agentId) {
    var grid = $("#hosts-grid");
    return grid ? grid.querySelector('.host-card[data-id="' + agentId + '"]') : null;
  }
  /* ---------- detail ---------- */
  function loadDetail() {
    var id = currentDetailId;
    Promise.all([api("/api/hosts/" + encodeURIComponent(id)), api("/api/hosts")])
      .then(function (res) {
        applyPollInterval(res[1].sample_interval_sec, loadDetail);
        updateDetail(res[0], (res[1].hosts || []).filter(function (h) { return h.agent_id === id; })[0]);
      }).catch(function (e) {
        if (e.status === 401) { logout(); return; }
        if (e.status === 404) { go("#/overview"); return; }
        var c = $("#detail-body");
        if (c) c.innerHTML = '<div class="card empty">' + esc(e.message) + "</div>";
      });
  }
  // Real Top-process rows from the latest batch snapshot; the numeric
  // cells carry data-proc-* so the 1 s tick can update them in place.
  // Empty when the host never reported processes.
  function procRows(row) {
    var procs = (row && row.processes) || [];
    if (!procs.length) return "<tr><td colspan='4' class='muted'>" + esc(t("na_processes")) + "</td></tr>";
    return procs.map(function (p) {
      return "<tr><td class='num'>" + p.pid + "</td><td>" + esc(p.name) + "</td>" +
        "<td class='num' data-proc-cpu=\"" + p.pid + "\">" + fmtNum(p.cpu_pct) + "%</td>" +
        "<td class='num' data-proc-mem=\"" + p.pid + "\">" + fmtNum(p.mem_mb) + " MB</td></tr>";
    }).join("");
  }
  function renderDetail(d, row) {
    var L = d.latest || {};
    var isWin = (d.os || "").toLowerCase().indexOf("win") !== -1;
    $("#detail-name").textContent = d.name || d.agent_id;
    $("#detail-status").innerHTML = statusBadge(d.status);
    $("#detail-body").innerHTML =
      '<section class="card"><h2>' + esc(t("sec_header")) + "</h2>" +
      '<div class="kv">' +
      "<div><div class='k'>" + esc(t("host_name")) + "</div><div class='v'>" + esc(d.name || "—") + "</div></div>" +
      "<div><div class='k'>" + esc(t("os_arch")) + "</div><div class='v'>" + esc((d.os || "—") + " / " + (d.arch || "—")) + "</div></div>" +
      "<div><div class='k'>" + esc(t("agent_version")) + "</div><div class='v'>" + esc(d.agent_version || "N/A") + "</div></div>" +
      "<div><div class='k'>" + esc(t("metric_scope")) + "</div><div class='v'>" + esc(d.metric_scope === "container" ? t("scope_container") : t("scope_host")) + "</div></div>" +
      "<div><div class='k'>" + esc(t("last_seen")) + "</div><div class='v'>" + fmtTime(d.last_report_at) + "</div></div>" +
      "<div><div class='k'>" + esc(t("restart_count")) + "</div><div class='v'>" + (d.restart_count == null ? "N/A" : d.restart_count) + "</div></div>" +
      "<div><div class='k'>" + esc(t("spool")) + "</div><div class='v'>" + (d.spool_backlog == null ? "N/A" : d.spool_backlog) + "</div></div>" +
      "</div>" +
      '<div class="row" style="margin-top:12px">' +
      '<button class="btn btn-secondary btn-sm" id="btn-restart">' + esc(t("restart_agent")) + "</button>" +
      '<button class="btn btn-tertiary" id="btn-logs">' + esc(t("view_logs")) + "</button>" +
      '<button class="btn btn-tertiary" id="btn-mute">' + esc(t("mute_alerts")) + "</button>" +
      '<button class="btn btn-secondary btn-sm" id="btn-reissue">' + esc(t("reissue_install")) + "</button>" +
      '<button class="btn btn-danger btn-sm" id="btn-delete-host">' + esc(t("delete_host")) + "</button>" +
      "</div></section>" +

      '<section class="card"><h2>' + esc(t("sec_summary")) + "</h2>" +
      '<div class="grid grid-2">' +
      "<div><div class='k muted'>" + esc(t("cpu")) + "</div><div class='stat-num' data-field=\"d-sum-cpu\">" + fmtPct(L.cpu_pct) + "</div></div>" +
      "<div><div class='k muted'>" + esc(t("memory")) + "</div><div class='stat-num' data-field=\"d-sum-mem\">" + fmtPct(L.mem_pct) + "</div></div>" +
      "<div><div class='k muted'>" + esc(t("disk")) + (L.disk_mount ? " · " + esc(L.disk_mount) : "") + "</div><div class='stat-num' data-field=\"d-sum-disk\">" + fmtPct(L.disk_pct) + "</div></div>" +
      "<div><div class='k muted'>" + esc(t("network")) + "</div><div class='stat-num' style='font-size:15px' data-field=\"d-sum-net\">" +
        ((row && (row.net_rx_mbps != null || row.net_tx_mbps != null))
          ? "↓ " + fmtNum(row.net_rx_mbps, " Mbps") + "  ↑ " + fmtNum(row.net_tx_mbps, " Mbps") : "N/A") + "</div></div>" +
      "<div><div class='k muted'>" + esc(t("load")) + " 1/5/15</div><div class='stat-num' style='font-size:15px'>" +
        "<span data-field=\"d-sum-load1\">" + fmtNum(L.load1) + "</span> / " +
        "<span data-field=\"d-sum-load5\">" + fmtNum(L.load5) + "</span> / " +
        "<span data-field=\"d-sum-load15\">" + fmtNum(L.load15) + "</span></div></div>" +
      "<div><div class='k muted'>" + esc(t("uptime")) + "</div><div class='stat-num' style='font-size:15px' data-field=\"d-sum-uptime\">" + fmtUptime(L.uptime_sec) + "</div></div>" +
      "</div></section>" +

      '<section class="card"><div class="row-between"><h2>' + esc(t("sec_cpu")) + "</h2>" +
      rangeSelector() + "</div>" +
      metricBar(t("cpu"), L.cpu_pct, d.status, "", "cpu") +
      '<div class="kv" style="margin-top:8px">' +
      "<div><div class='k'>" + esc(t("current")) + "</div><div class='v' data-field=\"d-cpu-cur\">" + fmtPct(d.cpu ? d.cpu.latest : L.cpu_pct) + "</div></div>" +
      "<div><div class='k'>" + esc(t("avg")) + "</div><div class='v' data-field=\"d-cpu-avg\">" + fmtPct(d.cpu ? d.cpu.avg : null) + "</div></div>" +
      "<div><div class='k'>" + esc(t("max")) + "</div><div class='v' data-field=\"d-cpu-max\">" + fmtPct(d.cpu ? d.cpu.max : null) + "</div></div>" +
      "<div><div class='k'>" + esc(t("p95")) + "</div><div class='v' data-field=\"d-cpu-p95\">" + fmtPct(d.cpu ? d.cpu.p95 : null) + "</div></div>" +
      "</div>" +
      ((row && row.points && row.points.length >= 2)
        ? '<div class="spark" data-spark="cpu">' + sparkSVG("cpu", row.points, function (p) { return p.cpu_pct; }) + "</div>"
        : '<p class="na" style="margin-top:8px">' + esc(t("na_history")) + "</p>") +
      '<div class="muted">' + esc(t("load")) + ": " +
        "<span data-field=\"d-cpu-load1\">" + fmtNum(L.load1) + "</span> / " +
        "<span data-field=\"d-cpu-load5\">" + fmtNum(L.load5) + "</span> / " +
        "<span data-field=\"d-cpu-load15\">" + fmtNum(L.load15) + "</span></div>" +
      ((row && row.points && row.points.length >= 2)
        ? '<div class="spark" data-spark="load">' + sparkSVG("load", row.points, function (p) { return p.load1; }) + "</div>"
        : "") +
      '<p class="na">' + esc(isWin ? t("na_load_win") : (L.load1 == null ? t("na_load") : "")) + esc(t("na_steal")) + "</p>" +
      "</section>" +

      '<section class="card"><h2>' + esc(t("sec_mem")) + "</h2>" +
      metricBar(t("memory"), L.mem_pct, d.status, "", "mem") +
      '<div class="muted" style="margin-top:8px">' + esc(t("memory")) + ": <span data-field=\"d-mem-val\">" + fmtPct(L.mem_pct) + "</span></div>" +
      ((row && row.points && row.points.length >= 2)
        ? '<div class="spark" data-spark="mem">' + sparkSVG("mem", row.points, function (p) { return p.mem_pct; }) + "</div>"
        : "") +
      '<p class="na">' + esc(t("na_swap")) + "</p></section>" +

      '<section class="card"><h2>' + esc(t("sec_disk")) + "</h2>" +
      metricBar(t("disk"), L.disk_pct, d.status, L.disk_mount || "", "disk") +
      ((row && row.points && row.points.length >= 2)
        ? '<div class="spark" data-spark="disk">' + sparkSVG("disk", row.points, function (p) { return p.disk_pct; }) + "</div>"
        : "") +
      '<p class="na" style="margin-top:8px">' + esc(t("na_disk_list")) + "</p></section>" +

      '<section class="card"><h2>' + esc(t("sec_net")) + "</h2>" +
      '<div class="stat-num" style="font-size:15px" data-field="d-net-val">' +
        ((row && (row.net_rx_mbps != null || row.net_tx_mbps != null))
          ? "↓ " + fmtNum(row.net_rx_mbps, " Mbps") + "  ↑ " + fmtNum(row.net_tx_mbps, " Mbps") : "N/A") + "</div>" +
      ((row && row.points && row.points.length >= 2)
        ? '<div class="spark" data-spark="net">' + sparkSVG("net", row.points, function (p) { return p.net_rx_mbps; }) + "</div>"
        : "") +
      '<p class="na">' + esc(t("na_ping")) + "</p></section>" +

      '<section class="card"><h2>' + esc(t("sec_proc")) + "</h2>" +
      '<div class="table-wrap"><table><thead><tr><th class="num">' + esc(t("pid")) + "</th><th>" + esc(t("proc_name")) + "</th><th class='num'>" + esc(t("proc_cpu")) + "</th><th class='num'>" + esc(t("proc_mem")) + "</th></tr></thead>" +
      "<tbody>" + procRows(row) + "</tbody></table></div></section>" +

      '<section class="card"><h2>' + esc(t("sec_uptime")) + "</h2>" +
      '<div class="kv">' +
      "<div><div class='k'>" + esc(t("uptime")) + "</div><div class='v' data-field=\"d-uptime-val\">" + fmtUptime(L.uptime_sec) + "</div></div>" +
      "<div><div class='k'>" + esc(t("agent_version")) + "</div><div class='v'>" + esc(d.agent_version || "N/A") + "</div></div>" +
      "<div><div class='k'>" + esc(t("restart_count")) + "</div><div class='v'>" + (d.restart_count == null ? "N/A" : d.restart_count) + "</div></div>" +
      "<div><div class='k'>" + esc(t("spool")) + "</div><div class='v'>" + (d.spool_backlog == null ? "N/A" : d.spool_backlog) + "</div></div>" +
      "</div>" +
      '<p class="na" style="margin-top:8px">' + esc(t("na_events")) + "</p></section>";
    bindDetailActions(d);
    bindRangeButtons();
  }
  function rangeSelector() {
    var opts = [["1h", "range_1h"], ["24h", "range_24h"], ["7d", "range_7d"]];
    return '<span class="selector" id="range-sel">' + opts.map(function (o) {
      return '<button data-range="' + o[0] + '" class="' + (range === o[0] ? "active" : "") + '">' + esc(t(o[1])) + "</button>";
    }).join("") + "</span>";
  }
  function bindRangeButtons() {
    $all("#range-sel button").forEach(function (b) {
      b.addEventListener("click", function () {
        range = b.getAttribute("data-range");
        $all("#range-sel button").forEach(function (x) { x.classList.toggle("active", x === b); });
      });
    });
  }
  function bindDetailActions(d) {
    $("#btn-restart").addEventListener("click", function () { openConfirm(d); });
    $("#btn-logs").addEventListener("click", function () { toast(t("coming_soon")); });
    $("#btn-mute").addEventListener("click", function () { toast(t("mute_note")); });
    $("#btn-reissue").addEventListener("click", function () { openReissueModal(d.agent_id); });
    $("#btn-delete-host").addEventListener("click", function () { openDeleteModal(d.agent_id, d.name); });
  }
  /* Reissue: new one-time token + install command, old tokens die at once. */
  function openReissueModal(agentId) {
    api("/api/hosts/" + encodeURIComponent(agentId) + "/reissue-install", { method: "POST", body: {} })
      .then(function (data) {
        var cmd = fixInstallCommand(data.install_command);
        var back = document.createElement("div");
        back.className = "modal-backdrop";
        back.innerHTML = '<div class="modal" role="dialog"><h2>' + esc(t("reissue_install")) + "</h2>" +
          '<p class="muted">' + esc(t("reissued_ok")) + "</p>" +
          '<div class="field"><label>' + esc(t("install_cmd")) + '</label><div class="cmd-box mono">' + esc(cmd) + "</div></div>" +
          '<div class="modal-actions"><button class="btn btn-secondary" id="ri-copy">' + esc(t("copy_cmd")) + '</button>' +
          '<button class="btn btn-primary" id="ri-close">' + esc(t("add_finish")) + "</button></div></div>";
        document.body.appendChild(back);
        function close() { back.remove(); }
        $("#ri-close", back).addEventListener("click", close);
        back.addEventListener("click", function (e) { if (e.target === back) close(); });
        $("#ri-copy", back).addEventListener("click", function () {
          copyText(cmd).then(function () { toast(t("copied")); })
            .catch(function () { toast(t("copy_failed")); });
        });
      }).catch(function (e) { toast(e.message); });
  }
  /* Delete: danger confirm; the Agent self-deletes on its next report. */
  function openDeleteModal(agentId, name) {
    var back = document.createElement("div");
    back.className = "modal-backdrop";
    back.innerHTML = '<div class="modal" role="dialog"><h2>' + esc(t("confirm_delete_title")) + "</h2>" +
      "<p>" + esc(t("confirm_delete_body")) + "</p>" +
      '<div class="modal-actions"><button class="btn btn-secondary" id="del-cancel">' + esc(t("cancel")) + "</button>" +
      '<button class="btn btn-danger" id="del-ok">' + esc(t("delete_host")) + "</button></div></div>";
    document.body.appendChild(back);
    function close() { back.remove(); }
    $("#del-cancel", back).addEventListener("click", close);
    back.addEventListener("click", function (e) { if (e.target === back) close(); });
    $("#del-ok", back).addEventListener("click", function () {
      var btn = $("#del-ok", back); btn.disabled = true;
      api("/api/hosts/" + encodeURIComponent(agentId), { method: "DELETE" })
        .then(function () { close(); toast(t("host_deleted_ok")); currentDetailId = null; go("#/overview"); route(); })
        .catch(function (e) { btn.disabled = false; toast(e.message); });
    });
  }
  function openConfirm(d) {
    var back = document.createElement("div");
    back.className = "modal-backdrop";
    back.innerHTML = '<div class="modal" role="dialog"><h2>' + esc(t("confirm_restart_title")) + "</h2>" +
      "<p>" + esc(t("confirm_restart_body")) + "</p>" +
      '<div class="modal-actions"><button class="btn btn-secondary" id="cf-cancel">' + esc(t("cancel")) + "</button>" +
      '<button class="btn btn-primary" id="cf-ok">' + esc(t("confirm")) + "</button></div></div>";
    document.body.appendChild(back);
    function close() { back.remove(); }
    $("#cf-cancel", back).addEventListener("click", close);
    back.addEventListener("click", function (e) { if (e.target === back) close(); });
    $("#cf-ok", back).addEventListener("click", function () { close(); toast(t("coming_soon")); });
  }

  /* ---------- add host (3 steps) ---------- */
  var addState = { step: 1, result: null };
  function openAddModal() {
    addState = { step: 1, result: null };
    var back = document.createElement("div");
    back.className = "modal-backdrop"; back.id = "add-modal";
    back.innerHTML = '<div class="modal" role="dialog"><h2>' + esc(t("add_title")) + "</h2>" +
      '<div class="steps"><span data-step="1">' + esc(t("step1")) + '</span><span data-step="2">' + esc(t("step2")) + '</span><span data-step="3">' + esc(t("step3")) + "</span></div>" +
      '<div id="add-body"></div>' +
      '<div class="err" id="add-err"></div>' +
      '<div class="modal-actions">' +
      '<button class="btn btn-tertiary" id="add-close">' + esc(t("cancel")) + "</button>" +
      '<button class="btn btn-secondary" id="add-prev" style="display:none">' + esc(t("add_prev")) + "</button>" +
      '<button class="btn btn-primary" id="add-next">' + esc(t("add_next")) + "</button>" +
      "</div></div>";
    document.body.appendChild(back);
    $("#add-close", back).addEventListener("click", function () { back.remove(); });
    back.addEventListener("click", function (e) { if (e.target === back) back.remove(); });
    $("#add-prev", back).addEventListener("click", function () { addState.step = 1; renderAddStep(back); });
    $("#add-next", back).addEventListener("click", function () { addNext(back); });
    renderAddStep(back);
  }
  function renderAddStep(back) {
    $all(".steps span", back).forEach(function (s) {
      s.classList.toggle("active", Number(s.getAttribute("data-step")) === addState.step);
    });
    var body = $("#add-body", back), next = $("#add-next", back), prev = $("#add-prev", back);
    $("#add-err", back).textContent = "";
    if (addState.step === 1) {
      prev.style.display = "none"; next.style.display = "";
      next.textContent = t("add_next");
      body.innerHTML =
        '<div class="field"><label>' + esc(t("add_name")) + '</label><input id="add-name" maxlength="128" placeholder="web-01"></div>' +
        '<div class="field"><label>' + esc(t("add_os")) + '</label><select id="add-os"><option>Linux</option><option>Windows</option><option>macOS</option></select></div>' +
        '<div class="field"><label>' + esc(t("add_arch")) + '</label><select id="add-arch"><option>x86_64</option><option>ARM64</option></select></div>';
    } else if (addState.step === 2) {
      prev.style.display = ""; next.style.display = "";
      next.textContent = t("step3").replace(/^3\. /, "");
      var r = addState.result;
      body.innerHTML =
        '<div class="field"><label>' + esc(t("agent_id")) + '</label><input readonly value="' + esc(r.agent_id) + '"></div>' +
        '<div class="field"><label>' + esc(t("bootstrap_token")) + '</label><input readonly value="' + esc(r.bootstrap_token) + '"></div>' +
        '<p class="muted">' + esc(t("install_note")) + "</p>";
    } else {
      prev.style.display = ""; next.textContent = t("add_finish");
      var r2 = addState.result;
      var cmd2 = fixInstallCommand(r2.install_command);
      body.innerHTML =
        '<div class="field"><label>' + esc(t("install_cmd")) + '</label><div class="cmd-box mono" id="add-cmd">' + esc(cmd2) + "</div></div>" +
        '<button class="btn btn-secondary" id="add-copy">' + esc(t("copy_cmd")) + "</button>";
      $("#add-copy", back).addEventListener("click", function () {
        copyText(cmd2).then(function () { toast(t("copied")); })
          .catch(function () { toast(t("copy_failed")); });
      });
    }
  }
  function addNext(back) {
    var errEl = $("#add-err", back);
    if (addState.step === 1) {
      var name = $("#add-name", back).value.trim();
      if (!name) { errEl.textContent = t("name_required"); return; }
      var btn = $("#add-next", back); btn.disabled = true;
      api("/api/hosts", { method: "POST", body: {
        name: name, os: $("#add-os", back).value, arch: $("#add-arch", back).value,
        cpu_cores: 0, mem_total_gb: 0, metric_scope: "host"
      } }).then(function (data) {
        addState.result = data; addState.step = 2; renderAddStep(back);
        toast(t("host_added"));
      }).catch(function (e) { errEl.textContent = e.message; })
        .finally(function () { btn.disabled = false; });
    } else if (addState.step === 2) {
      addState.step = 3; renderAddStep(back);
    } else {
      back.remove(); loadOverview();
    }
  }
  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) return navigator.clipboard.writeText(text);
    return new Promise(function (resolve, reject) {
      var ta = document.createElement("textarea");
      ta.value = text; document.body.appendChild(ta); ta.select();
      try { document.execCommand("copy"); resolve(); } catch (e) { reject(e); }
      ta.remove();
    });
  }

  /* ---------- settings ---------- */
  function defaultAlertSettings() {
    return { debounce_min: 3, dedup_min: 30, rate_per_min: 10, rate_per_hour: 100 };
  }
  function loadAlertSettings() {
    try {
      var s = JSON.parse(localStorage.getItem(ALERT_KEY) || "{}");
      var d = defaultAlertSettings();
      return {
        debounce_min: Number(s.debounce_min) || d.debounce_min,
        dedup_min: Number(s.dedup_min) || d.dedup_min,
        rate_per_min: Number(s.rate_per_min) || d.rate_per_min,
        rate_per_hour: Number(s.rate_per_hour) || d.rate_per_hour
      };
    } catch (e) { return defaultAlertSettings(); }
  }
  function renderSettings() {
    var s = loadAlertSettings();
    $("#set-debounce").value = s.debounce_min;
    $("#set-dedup").value = s.dedup_min;
    $("#set-rate-min").value = s.rate_per_min;
    $("#set-rate-hour").value = s.rate_per_hour;
    api("/api/settings/intervals").then(function (iv) {
      $("#set-sample").value = iv.sample_interval_sec;
      $("#set-report").value = iv.report_interval_sec;
    }).catch(function () { /* keep the input defaults */ });
    $all("#lang-sel button").forEach(function (b) {
      b.classList.toggle("active", b.getAttribute("data-lang") === window.I18N.lang());
    });
    api("/api/auth/me").then(function (me) {
      $("#me-email").textContent = me.email || "";
      $("#set-account").textContent = (me.email || "") + " · " + t("role") + ": " + (me.role || "");
      // Intervals are admin-only to write: non-admins still see the
      // current values, but the inputs are greyed out and unchangeable
      // (the backend also rejects their PUT with 403).
      if (me.role !== "admin") {
        $("#set-sample").disabled = true;
        $("#set-report").disabled = true;
        var submit = $("#form-intervals button[type='submit']");
        if (submit) submit.disabled = true;
        var note = $("#intervals-note");
        if (note) note.style.display = "";
      }
    }).catch(function () { /* keep topbar email */ });
  }
  function bindSettings() {
    $all("#lang-sel button").forEach(function (b) {
      b.addEventListener("click", function () {
        window.I18N.setLang(b.getAttribute("data-lang"));
        renderSettings();
      });
    });
    $("#form-alerts").addEventListener("submit", function (ev) {
      ev.preventDefault();
      localStorage.setItem(ALERT_KEY, JSON.stringify({
        debounce_min: Number($("#set-debounce").value) || 3,
        dedup_min: Number($("#set-dedup").value) || 30,
        rate_per_min: Number($("#set-rate-min").value) || 10,
        rate_per_hour: Number($("#set-rate-hour").value) || 100
      }));
      toast(t("saved"));
    });
    $("#form-intervals").addEventListener("submit", function (ev) {
      ev.preventDefault();
      api("/api/settings/intervals", { method: "PUT", body: {
        sample_interval_sec: Number($("#set-sample").value),
        report_interval_sec: Number($("#set-report").value)
      } }).then(function (iv) {
        $("#set-sample").value = iv.sample_interval_sec;
        $("#set-report").value = iv.report_interval_sec;
        toast(t("saved"));
      }).catch(function (e) { toast(e.message); });
    });
  }

  /* ---------- init ---------- */
  function init() {
    window.I18N.applyI18n();
    bindAuth();
    bindSettings();
    $("#btn-add-server").addEventListener("click", openAddModal);
    $("#btn-refresh").addEventListener("click", loadOverview);
    $("#btn-show-deleted").addEventListener("click", function () {
      showDeleted = !showDeleted;
      $("#btn-show-deleted").textContent = t(showDeleted ? "hide_deleted" : "show_deleted");
      loadOverview();
    });
    $("#btn-back").addEventListener("click", function () { go("#/overview"); });
    $("#nav-overview").addEventListener("click", function () { go("#/overview"); });
    $("#nav-settings").addEventListener("click", function () { go("#/settings"); });
    document.addEventListener("visibilitychange", function () {
      if (!document.hidden) route(); // hidden-tab timers may be throttled; refresh on return
    });
    if (token()) {
      api("/api/auth/me").then(function (me) {
        $("#me-email").textContent = me.email || "";
      }).catch(function () { /* route() will show login on 401 from data calls */ });
    }
    // No route() here: applyI18n() above already rendered via
    // window.Argus.rerender(). Calling route() again would fetch the
    // overview twice and eat two playback points on startup.
  }
  window.Argus = { rerender: function () { route(); } };
  document.addEventListener("DOMContentLoaded", init);
})();
