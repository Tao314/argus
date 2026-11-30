/* Argus v1.0 web — pure static, no build, no CDN.
 * Real backend fields only (server/app.py):
 *  GET  /api/hosts            -> {hosts:[{agent_id,name,os,arch,status,metric_scope,
 *    cpu_pct,mem_pct,disk_pct,disk_mount,net_rx_mbps,net_tx_mbps,load1,
 *    uptime_sec,agent_version,last_report_at}], total}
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
  var POLL_MS = 5000;
  var STATUS_ORDER = { Offline: 0, Critical: 1, Warning: 2, Normal: 3 };
  var STATUS_ICON = { Normal: "✓", Warning: "⚠", Critical: "✖", Offline: "⊘" };
  var STATUS_CLASS = { Normal: "normal", Warning: "warning", Critical: "critical", Offline: "offline" };
  var pollTimer = null;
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
    stopPoll();
    if (view === "overview") { loadOverview(); pollTimer = setInterval(loadOverview, POLL_MS); }
    if (view === "detail" && currentDetailId) { loadDetail(); pollTimer = setInterval(loadDetail, POLL_MS); }
    if (view === "settings") renderSettings();
  }
  function stopPoll() { if (pollTimer) { clearInterval(pollTimer); pollTimer = null; } }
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
      renderOverview(data.hosts || [], showDeleted);
    }).catch(function (e) {
      if (e.status === 401) { logout(); return; }
      var c = $("#hosts-grid");
      if (c) c.innerHTML = '<div class="card empty">' + esc(e.message) + "</div>";
    });
  }
  function metricBar(label, value, status, extra) {
    var pct = value == null ? 0 : Math.max(0, Math.min(100, value));
    return '<div class="metric"><div class="metric-label"><span>' + esc(label) + (extra ? " · " + esc(extra) : "") +
      '</span><span class="metric-value">' + fmtPct(value) + "</span></div>" +
      '<div class="bar ' + barClass(value, status) + '"><i style="width:' + pct + '%"></i></div></div>';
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
      return;
    }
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
          ? '<div class="muted" style="margin-top:4px">⚠ ' + esc(t("last_known")) + " · " + esc(t("last_seen")) + ": " + fmtTime(h.last_report_at) + "</div>"
          : '<div class="muted" style="margin-top:4px">' + esc(t("last_seen")) + ": " + fmtTime(h.last_report_at) + "</div>") +
          '<div class="row" style="margin-top:10px">' +
          '<button class="btn btn-secondary btn-sm" data-act="reissue">' + esc(t("reissue_install")) + "</button>" +
          '<button class="btn btn-danger btn-sm" data-act="delete">' + esc(t("delete_host")) + "</button></div>";
      return '<article class="card host-card' + (off ? " offline" : "") + '" data-id="' + esc(h.agent_id) + '">' +
        '<div class="row-between"><b>' + esc(h.name) + "</b>" + badge + "</div>" +
        '<div class="muted">' + esc(h.os || "") + (h.arch ? " · " + esc(h.arch) : "") + scope + "</div>" +
        metricBar(t("cpu"), h.cpu_pct, h.status) +
        metricBar(t("memory"), h.mem_pct, h.status) +
        metricBar(t("disk"), h.disk_pct, h.status, h.disk_mount ? t("disk_worst") + " " + h.disk_mount : "") +
        '<div class="metric"><div class="metric-label"><span>' + esc(t("network")) + '</span><span class="metric-value">' + esc(net) + "</span></div></div>" +
        '<div class="metric"><div class="metric-label"><span>' + esc(t("load1")) + '</span><span class="metric-value">' + fmtNum(h.load1) + "</span></div></div>" +
        '<div class="muted" style="margin-top:8px">' + esc(t("uptime")) + ": " + fmtUptime(h.uptime_sec) +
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

  /* ---------- detail ---------- */
  function loadDetail() {
    var id = currentDetailId;
    Promise.all([api("/api/hosts/" + encodeURIComponent(id)), api("/api/hosts")])
      .then(function (res) {
        renderDetail(res[0], (res[1].hosts || []).filter(function (h) { return h.agent_id === id; })[0]);
      }).catch(function (e) {
        if (e.status === 401) { logout(); return; }
        if (e.status === 404) { go("#/overview"); return; }
        var c = $("#detail-body");
        if (c) c.innerHTML = '<div class="card empty">' + esc(e.message) + "</div>";
      });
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
      "<div><div class='k muted'>" + esc(t("cpu")) + "</div><div class='stat-num'>" + fmtPct(L.cpu_pct) + "</div></div>" +
      "<div><div class='k muted'>" + esc(t("memory")) + "</div><div class='stat-num'>" + fmtPct(L.mem_pct) + "</div></div>" +
      "<div><div class='k muted'>" + esc(t("disk")) + (L.disk_mount ? " · " + esc(L.disk_mount) : "") + "</div><div class='stat-num'>" + fmtPct(L.disk_pct) + "</div></div>" +
      "<div><div class='k muted'>" + esc(t("network")) + "</div><div class='stat-num' style='font-size:15px'>" +
        ((row && (row.net_rx_mbps != null || row.net_tx_mbps != null))
          ? "↓ " + fmtNum(row.net_rx_mbps, " Mbps") + "  ↑ " + fmtNum(row.net_tx_mbps, " Mbps") : "N/A") + "</div></div>" +
      "<div><div class='k muted'>" + esc(t("load")) + " 1/5/15</div><div class='stat-num' style='font-size:15px'>" +
        fmtNum(L.load1) + " / " + fmtNum(L.load5) + " / " + fmtNum(L.load15) + "</div></div>" +
      "<div><div class='k muted'>" + esc(t("uptime")) + "</div><div class='stat-num' style='font-size:15px'>" + fmtUptime(L.uptime_sec) + "</div></div>" +
      "</div></section>" +

      '<section class="card"><div class="row-between"><h2>' + esc(t("sec_cpu")) + "</h2>" +
      rangeSelector() + "</div>" +
      metricBar(t("cpu"), L.cpu_pct, d.status) +
      '<div class="kv" style="margin-top:8px">' +
      "<div><div class='k'>" + esc(t("current")) + "</div><div class='v'>" + fmtPct(d.cpu ? d.cpu.latest : L.cpu_pct) + "</div></div>" +
      "<div><div class='k'>" + esc(t("avg")) + "</div><div class='v'>" + fmtPct(d.cpu ? d.cpu.avg : null) + "</div></div>" +
      "<div><div class='k'>" + esc(t("max")) + "</div><div class='v'>" + fmtPct(d.cpu ? d.cpu.max : null) + "</div></div>" +
      "<div><div class='k'>" + esc(t("p95")) + "</div><div class='v'>" + fmtPct(d.cpu ? d.cpu.p95 : null) + "</div></div>" +
      "</div>" +
      '<p class="na" style="margin-top:8px">' + esc(t("na_history")) + "</p>" +
      '<div class="muted">' + esc(t("load")) + ": " + fmtNum(L.load1) + " / " + fmtNum(L.load5) + " / " + fmtNum(L.load15) + "</div>" +
      '<p class="na">' + esc(isWin ? t("na_load_win") : (L.load1 == null ? t("na_load") : "")) + esc(t("na_steal")) + "</p>" +
      "</section>" +

      '<section class="card"><h2>' + esc(t("sec_mem")) + "</h2>" +
      metricBar(t("memory"), L.mem_pct, d.status) +
      '<div class="muted" style="margin-top:8px">' + esc(t("memory")) + ": " + fmtPct(L.mem_pct) + "</div>" +
      '<p class="na">' + esc(t("na_swap")) + "</p></section>" +

      '<section class="card"><h2>' + esc(t("sec_disk")) + "</h2>" +
      metricBar(t("disk"), L.disk_pct, d.status, L.disk_mount || "") +
      '<p class="na" style="margin-top:8px">' + esc(t("na_disk_list")) + "</p></section>" +

      '<section class="card"><h2>' + esc(t("sec_net")) + "</h2>" +
      '<p class="na">' + esc(t("na_net")) + " " + esc(t("na_ping")) + "</p></section>" +

      '<section class="card"><h2>' + esc(t("sec_proc")) + "</h2>" +
      '<div class="table-wrap"><table><thead><tr><th class="num">' + esc(t("pid")) + "</th><th>" + esc(t("proc_name")) + "</th><th class='num'>" + esc(t("proc_cpu")) + "</th><th class='num'>" + esc(t("proc_mem")) + "</th></tr></thead>" +
      "<tbody><tr><td colspan='4' class='muted'>" + esc(t("na_processes")) + "</td></tr></tbody></table></div></section>" +

      '<section class="card"><h2>' + esc(t("sec_uptime")) + "</h2>" +
      '<div class="kv">' +
      "<div><div class='k'>" + esc(t("uptime")) + "</div><div class='v'>" + fmtUptime(L.uptime_sec) + "</div></div>" +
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
    $all("#lang-sel button").forEach(function (b) {
      b.classList.toggle("active", b.getAttribute("data-lang") === window.I18N.lang());
    });
    api("/api/auth/me").then(function (me) {
      $("#me-email").textContent = me.email || "";
      $("#set-account").textContent = (me.email || "") + " · " + t("role") + ": " + (me.role || "");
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
    if (token()) {
      api("/api/auth/me").then(function (me) {
        $("#me-email").textContent = me.email || "";
      }).catch(function () { /* route() will show login on 401 from data calls */ });
    }
    route();
  }
  window.Argus = { rerender: function () { route(); } };
  document.addEventListener("DOMContentLoaded", init);
})();
