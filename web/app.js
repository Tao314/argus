/* Argus v1.0 web — pure static, no build, no CDN.
 * Real backend fields only (server/app.py):
 *  GET  /api/hosts            -> {hosts:[{agent_id,name,os,arch,status,metric_scope,
 *    cpu_pct,mem_pct,disk_pct,disk_mount,net_rx_mbps,net_tx_mbps,load1,load5,load15,
 *    uptime_sec,agent_version,last_report_at,last_report_ip,
 *    swap_pct,disk_read_mbps,disk_write_mbps,batch_id,
 *    points:[{ts,cpu_pct,mem_pct,disk_pct,disk_mount,net_rx_mbps,net_tx_mbps,
 *    load1,load5,load15,uptime_sec,swap_pct,disk_read_mbps,disk_write_mbps}],
 *    processes:[{pid,name,cpu_pct,mem_mb}]}], total}
 *    points = the latest report batch (<=12), oldest first; the overview
 *    plays it back so the cards look live between the Agent's reports
 *    (default 10 s sample, 120 s report, 12 real points per batch).
 *    The overview is one card per host (status strip + tinted header,
 *    name + specs, status badge, CPU / memory / disk columns, footer
 *    with network / Load / uptime / Agent) plus a collapsed extra layer
 *    (Swap, disk I/O, top process, Agent version, specs). The Agent
 *    never reports a total process count or cumulative traffic, so those
 *    are not shown.
 *    Playback is 1 s Catmull-Rom spline + small Ornstein-Uhlenbeck
 *    noise: between two adjacent real points the displayed value
 *    follows a smooth curve (not a straight line) with a slow
 *    mean-reverting wobble sized by each metric's own recent spread,
 *    so it moves like a real feed; a real point is always shown
 *    exactly when its time comes, the last real point is held when
 *    the batch runs out, and nothing is ever extrapolated.
 *    The 1 s movement is display interpolation only -- the real
 *    measurement is still one sample per sample interval (default 10 s).
 *    Load shows all three values.
 *    processes = Top processes of the latest batch (per-batch snapshot).
 *  GET  /api/hosts/{id}       -> {agent_id,name,os,arch,status,metric_scope,
 *    agent_version,restart_count,spool_backlog,last_report_at,
 *    last_report_ip,host_info:{hostname,cpu_model,cpu_cores,cpu_threads,
 *    cpu_mhz,mem_total_gb,swap_total_gb},
 *    cpu:{avg,max,latest,p95},
 *    latest:{cpu_pct,mem_pct,disk_pct,disk_mount,load1,load5,load15,uptime_sec}}
 *  GET  /api/hosts/{id}/history?range=3h -> {range,from,to,bucket_sec,
 *    points:[{ts,cpu_pct,cpu_user_pct,cpu_system_pct,steal_pct,iowait_pct,
 *    mem_pct,mem_used_gb,swap_pct,load1,load5,load15,net_rx_mbps,
 *    net_tx_mbps,disk_pct,disk_read_mbps,disk_write_mbps,ping_ms,
 *    ping_loss_pct}],
 *    mounts:[{mount,pct,used_gb,total_gb}],
 *    disk_mounts:[{mount,points:[{ts,pct}]}]}
 *    Bucketed averages (<=500 points). No stats: the stats table
 *    under the charts was removed 2026-11-30 and the backend stopped
 *    computing them 2026-12-01. History responses are cached
 *    server-side for 60 s per (host, range, latest batch).
 *    The detail page draws these static history curves; it never runs
 *    the 1 s interpolation — that lives only on the overview cards.
 *  POST /api/hosts            -> {agent_id,name,bootstrap_token,install_command}
 *  POST /api/hosts/{id}/reissue-install -> {agent_id,name,bootstrap_token,install_command}
 *  PUT  /api/hosts/{id}        {name} -> {agent_id,name} (rename)
 *  DELETE /api/hosts/{id}     -> {deleted:true, agent_id} (same for unknown ids)
 *  GET  /api/hosts?deleted=1  -> deleted hosts only (with deleted_at, cleanup_confirmed)
 *  POST /api/auth/send-code   {email,purpose:"register"|"change-email"} -> {sent:true}
 *  POST /api/auth/register    {email,code,password} -> {token,user}
 *  POST /api/auth/login       {email,password} -> {token,user}
 *  POST /api/auth/change-password {current_password,new_password} -> {ok:true}
 *  POST /api/auth/change-email {new_email,code} -> {id,email,role,created_at}
 *  GET  /api/auth/me          -> {id,email,role,created_at}
 *  GET  /api/settings/system  -> system settings + public_url (when enabled)
 *  PUT  /api/settings/system  (admin) -> updated system settings
 *  POST /api/settings/system/public/regenerate (admin) -> new public_url
 *  GET  /api/public/{token}/hosts -> public host rows (no login; status + basics only)
 *  GET  /public/{token}       -> this same page in public mode (no login, read-only)
 * NOTE: there is no GET /api/overview in app.py — the overview uses GET /api/hosts.
 * The detail page has no process-history endpoint; the process table
 * renders the latest batch snapshot only.
 */
(function () {
  "use strict";
  var t = function (k) { return window.I18N.t(k); };
  var TOKEN_KEY = "argus_token";
  // Public mode: the page was opened at /public/<token> (no login).
  // Only status + basic metrics are shown, read-only: no detail page,
  // no expand layer, no management buttons.
  var publicMode = false;
  var publicToken = "";
  // Fetch interval, in ms. Follows the centre's sample interval
  // (GET /api/hosts returns it); defaults to the 10 s sample interval.
  var pollMs = 2000; // ss mechanism: poll every 2 s
  // Display tick, in ms: interpolation is evaluated once a second
  // (Tristan 2026-12-24: digits move every second, integer labels,
  // bar .6s ease; 10 fps flickered, 2 s-only felt static). The 2 s
  // poll still fetches new real points.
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
  // Key ("hosts" / "deleted" / "public") whose data is currently
  // rendered in the overview DOM; "" = nothing real rendered yet
  // (first load, loading, or error). Until it matches the current
  // view's key, the overview shows a loading state — never the
  // placeholder 0s from index.html, which read as "all hosts gone"
  // during the 23 s cold load on 2026-12-24.
  var overviewRenderedKey = "";
  var overviewNeedsPaint = false; // grid just rebuilt: paint once after syncPlayback
  var playback = {}; // agent_id -> {batchId, points, idx, step, sampleSec, host}
  var detailSig = ""; // agent_id + status + batch_id + tab + range; rebuild detail only when it changes
  var currentDetailId = null;
  var showDeleted = false;
  var expandedHosts = {}; // agent_id -> true while its extra layer is open
  var detailTab = "all"; // all/cpu/ram/net/disk/misc; one shared range for all tabs (see detailRangeValue)
  // History cache: agent_id + ":" + range -> {batch_id, hist}. A
  // range already fetched re-renders instantly; a new batch (the
  // poll sees a different batch_id in /api/hosts) refetches. The
  // cache is small and in-memory only: switching hosts or reloading
  // the page starts fresh. detailData/detailRow are the last full
  // loadDetail result, so a range/tab click needs only the history
  // request instead of all three.
  var detailHistCache = {};
  var detailData = null, detailRow = null;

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
      var m = String(cmd).match(/curl -fsSL (\S+?)\/install-sh\.sh/);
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
  // In-flight GET /api/hosts list requests, by path. The overview
  // poll, a manual refresh (visibility return, nav, retry) and the
  // detail/settings pages all read the same list; while one request
  // is in flight they share it instead of stacking duplicates on a
  // cold backend (2026-12-24: three concurrent /api/hosts during a
  // 23 s cold load). The entry is dropped as soon as the request
  // settles, so the next poll always fetches fresh data. Normal and
  // deleted lists are different paths and never share.
  var hostsInflight = {};
  function isHostsListPath(path) {
    return path === "/api/hosts" || path === "/api/hosts?deleted=1" ||
      /^\/api\/public\/[A-Za-z0-9_-]+\/hosts$/.test(path);
  }
  function api(path, opts) {
    opts = opts || {};
    var method = opts.method || "GET";
    var dedupeKey = (method === "GET" && isHostsListPath(path)) ? path : null;
    if (dedupeKey && hostsInflight[dedupeKey]) return hostsInflight[dedupeKey];
    var headers = { "Content-Type": "application/json" };
    var tk = token();
    if (tk) headers["Authorization"] = "Bearer " + tk;
    // Hosts-list reads time out after 20 s instead of leaving the
    // overview on "loading" forever (2026-12-24 cold overview took
    // ~60 s); the poll retries on its next tick. Other calls keep
    // the browser default (install/report actions may be slow).
    var ctrl = null, timer = null;
    if (dedupeKey && typeof AbortController !== "undefined") {
      ctrl = new AbortController();
      timer = setTimeout(function () { ctrl.abort(); }, 20000);
    }
    var p = fetch(path, {
      method: method,
      headers: headers,
      signal: ctrl ? ctrl.signal : undefined,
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
      if (e && e.name === "AbortError") throw new Error(t("network_error"));
      if (e instanceof TypeError) throw new Error(t("network_error"));
      throw e;
    });
    if (timer) p.then(function () { clearTimeout(timer); },
                       function () { clearTimeout(timer); });
    if (dedupeKey) {
      hostsInflight[dedupeKey] = p;
      // Registered before any caller handler, so a load triggered
      // from a caller's .then starts a fresh request, not this one.
      var clearInflight = function () {
        if (hostsInflight[dedupeKey] === p) delete hostsInflight[dedupeKey];
      };
      p.then(clearInflight, clearInflight);
    }
    return p;
  }

  /* ---------- views / routing ---------- */
  var VIEWS = ["login", "overview", "detail", "settings"];
  function show(view) {
    VIEWS.forEach(function (v) {
      var el = $("#view-" + v);
      if (el) el.style.display = v === view ? "" : "none";
    });
    // Public mode has no login and no topbar (no nav / logout).
    $("#topbar").style.display = (view === "login" || publicMode) ? "none" : "";
    var page = document.querySelector(".page");
    // Detail charts use the wider 1440px layout (§16); the overview
    // cards use 1320px; other views stay 1080px.
    if (page) page.classList.toggle("detail-page", view === "detail");
    if (page) page.classList.toggle("overview-page", view === "overview");
    currentView = view;
    stopPoll(); stopDisplay();
    if (view === "overview") { pollMs = 2000; startDisplay();
      if (publicMode) { loadPublic(); restartPoll(loadPublic); }
      else { loadOverview(); restartPoll(loadOverview); }
    }
    if (view === "detail" && currentDetailId) { pollMs = 10000; loadDetail(); restartPoll(loadDetail); }
    // Detail never starts the 1 s display timer: its history curves
    // are static and only change when a new report batch arrives.
    if (view === "settings") renderSettings();
  }
  function stopPoll() { if (pollTimer) { clearInterval(pollTimer); pollTimer = null; } }
  function restartPoll(fn) { stopPoll(); pollTimer = setInterval(fn, pollMs); }
  function stopDisplay() { if (displayTimer) { clearTimeout(displayTimer); displayTimer = null; } }
  // Strict 1 s cadence (Tristan 2026-12-24: digits seemed not to move
  // once a second): align to the wall-clock second boundary with a
  // self-correcting timeout chain -- setInterval drifts and its phase
  // is arbitrary, so ticks landed at uneven-feeling moments. The
  // display tick is the ONLY painter of live values; the 2 s poll
  // only stores fresh real points (see syncPlayback), otherwise its
  // async arrival painted off-phase between ticks.
  function startDisplay() {
    stopDisplay();
    var delay = DISPLAY_MS - (Date.now() % DISPLAY_MS);
    displayTimer = setTimeout(function tick() {
      displayTick();
      displayTimer = setTimeout(tick, DISPLAY_MS - (Date.now() % DISPLAY_MS));
    }, delay);
  }
  // The centre may change the sample interval from the settings page;
  // the fetch interval follows it. An illegal or missing value keeps
  // the 10 s default.
  function applyPollInterval(sample, fn) {
    sampleSec = (sample >= 2 && sample <= 60) ? sample : 10;
    // Poll rate is fixed at 2 s (ss mechanism), not sample-driven.
  }
  function go(hash) { location.hash = hash; }
  function route() {
    // Public page: /public/<token> opens the overview read-only,
    // without login. The hash is ignored there.
    var pm = window.location.pathname.match(/^\/public\/([A-Za-z0-9_-]+)$/);
    if (pm) {
      publicMode = true; publicToken = pm[1];
      show("overview"); return;
    }
    if (!token()) { show("login"); return; }
    var h = (location.hash || "#/overview").replace(/^#\/?/, "");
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
  function fmtPct(v) { return v == null ? "N/A" : v.toFixed(1) + "%"; }
  function fmtPctInt(v) { return v == null ? "N/A" : Math.round(v) + "%"; }
  function fmtNum(v, unit) {
    if (v == null) return "N/A";
    // Axis labels must stay short: 400000000 -> "400M", never a
    // nine-digit string squeezing the chart (2026-12-21 spike).
    if (Math.abs(v) >= 100000) {
      return new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 }).format(v) + (unit || "");
    }
    return (Math.round(v * 100) / 100) + (unit || "");
  }
  function fmtUptime(sec) {
    if (sec == null) return "N/A";
    var d = Math.floor(sec / 86400), h = Math.floor(sec % 86400 / 3600), m = Math.floor(sec % 3600 / 60);
    if (t("app_name") === "Argus" && document.documentElement.lang === "en") {
      return (d ? d + "d " : "") + h + "h " + m + "m";
    }
    return (d ? d + "天 " : "") + h + "小时 " + m + "分钟";
  }
  // Compact uptime for the overview table: "19d 1h", "1h 52m", "52m".
  function fmtUptimeShort(sec) {
    if (sec == null) return "N/A";
    var d = Math.floor(sec / 86400), h = Math.floor(sec % 86400 / 3600), m = Math.floor(sec % 3600 / 60);
    if (d) return d + "d " + h + "h";
    if (h) return h + "h " + m + "m";
    return m + "m";
  }
  // Disk I/O, one item: "读 1.2 MB/s 写 0.8 MB/s" (stored in Mbps).
  function diskIoText(r, w) {
    if (r == null && w == null) return "N/A";
    return t("disk_read") + " " + fmtMBps(r) + "  " + t("disk_write") + " " + fmtMBps(w);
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
  // Per-bar color follows its own value against the ss.tao314.top
  // thresholds (Tristan 2026-12-25): <60% green, 60-90% yellow,
  // >=90% red. These are display colors, NOT alert rules.
  function barClass(v, status) {
    if (status === "Offline") return "off";
    if (v == null) return "";
    if (v >= 90) return "crit";
    if (v >= 60) return "warn";
    return "";
  }
  // Classification looks at CPU ONLY (Tristan 2026-12-25): the
  // mobile table shows CPU alone, so the stat counts must match
  // what is visible there -- memory/disk yellows do not count.
  // Same口径 desktop and mobile: CPU >=90 Abnormal, >=60 Warning,
  // else Normal, Offline separate.
  function liveStatus(vals, hostStatus) {
    if (hostStatus === "Offline") return "Offline";
    var v = vals.cpu_pct;
    if (v != null && v >= 90) return "Critical";
    if (v != null && v >= 60) return "Warning";
    return "Normal";
  }
  // Sole writer of the four category counts. Called from the 1 s
  // tick with the SAME interpolated values that paint the bars in
  // that tick, so counts and bar colors can never disagree (the
  // old code counted raw latest values in renderOverview while
  // bars showed interpolated ones -- 4 yellow bars, Warning=3).
  function paintStatCounts(counts) {
    var m = { Normal: "#stat-normal", Warning: "#stat-warning",
      Critical: "#stat-abnormal", Offline: "#stat-offline" };
    Object.keys(m).forEach(function (k) {
      var e = $(m[k]);
      if (e && e.textContent !== String(counts[k])) e.textContent = counts[k];
    });
  }

  /* ---------- auth ---------- */
  function setToken(tk) { if (tk) localStorage.setItem(TOKEN_KEY, tk); }
  function logout() {
    localStorage.removeItem(TOKEN_KEY);
    // The next login must not inherit this user's rendered overview:
    // force the loading state until its own first load returns.
    overviewRenderedKey = ""; overviewSig = "";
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
      api("/api/auth/send-code", { method: "POST", body: { email: email, purpose: "register", setup_token: $("#reg-setup").value.trim() } })
        .then(function () { toast(t("code_sent")); cooldown = 60; tickCodeBtn(); })
        .catch(function (e) { showAuthError(e.message); });
    });
    regForm.addEventListener("submit", function (ev) {
      ev.preventDefault(); showAuthError("");
      var btn = $("#btn-register"); btn.disabled = true;
      api("/api/auth/register", { method: "POST", body: {
        email: $("#reg-email").value.trim(),
        code: $("#reg-code").value.trim(),
        setup_token: $("#reg-setup").value.trim(),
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
  function overviewKey() {
    return publicMode ? "public" : (showDeleted ? "deleted" : "hosts");
  }
  // Stat cards + server count show "–" until real data is rendered:
  // a 0 here would claim "no hosts" while the first load is still
  // in flight (or failed), which is exactly the 2026-12-24 report.
  function setStatsPlaceholder() {
    ["#stat-total", "#stat-normal", "#stat-warning", "#stat-abnormal", "#stat-offline", "#hosts-count"]
      .forEach(function (s) { var e = $(s); if (e) e.textContent = "–"; });
  }
  function renderOverviewLoading() {
    setStatsPlaceholder();
    overviewSig = "";
    var grid = $("#hosts-grid");
    if (grid) {
      grid.innerHTML = '<div class="card empty" role="status" aria-busy="true">' +
        esc(t("loading")) + "</div>";
    }
  }
  function renderOverviewError(msg, retryFn) {
    setStatsPlaceholder();
    overviewSig = "";
    var grid = $("#hosts-grid");
    if (!grid) return;
    grid.innerHTML = '<div class="card empty" role="alert">' + esc(msg) +
      '<div style="margin-top:12px"><button class="btn btn-secondary btn-sm" id="overview-retry">' +
      esc(t("retry")) + "</button></div></div>";
    var btn = $("#overview-retry", grid);
    if (btn) btn.addEventListener("click", retryFn);
  }
  function loadOverview() {
    var key = overviewKey();
    // First load for this view (or a switch to the deleted view):
    // show loading instead of stale/placeholder numbers. When this
    // view's data is already on screen, a poll/manual refresh keeps
    // it visible and only swaps in the new data when it arrives.
    if (overviewRenderedKey !== key) renderOverviewLoading();
    api("/api/hosts" + (showDeleted ? "?deleted=1" : "")).then(function (data) {
      if (key !== overviewKey()) return; // view switched mid-flight; stale
      overviewRenderedKey = key;
      applyPollInterval(data.sample_interval_sec, loadOverview);
      renderOverview(data.hosts || [], showDeleted);
      syncPlayback(data.hosts || []);
    }).catch(function (e) {
      if (e.status === 401) { logout(); return; }
      if (key !== overviewKey()) return;
      // Nothing real on screen yet: error + retry. With data on
      // screen, keep it (the poll retries on its own) and just toast.
      if (overviewRenderedKey !== key) renderOverviewError(e.message, loadOverview);
      else toast(e.message);
    });
  }
  // Public overview: same cards, read-only, no login. Rows carry the
  // latest batch's points (same shape as the overview), so
  // syncPlayback plays them back at 1 s exactly like the logged-in
  // overview; offline cards keep last-known values and never play.
  // A dead link shows one plain error, never a login form.
  function loadPublic() {
    var key = overviewKey();
    if (overviewRenderedKey !== key) renderOverviewLoading();
    api("/api/public/" + encodeURIComponent(publicToken) + "/hosts").then(function (data) {
      if (key !== overviewKey()) return;
      overviewRenderedKey = key;
      applyPollInterval(data.sample_interval_sec, loadPublic);
      renderOverview(data.hosts || [], false);
      syncPlayback(data.hosts || []);
    }).catch(function () {
      if (key !== overviewKey()) return;
      // A dead link is terminal, not transient: stop polling and
      // offer a manual retry (which restarts the poll on success).
      stopPoll();
      overviewRenderedKey = "";
      renderOverviewError(t("public_invalid"), function () {
        loadPublic(); restartPoll(loadPublic);
      });
    });
  }
  // Network rate text for the card footer: "↓ 12.4 ↑ 2.1 Mbps", or
  // N/A when nothing was reported. The unit lives inside the text so
  // the 1 s tick can replace the whole span without leaving a stray
  // "Mbps" behind a N/A.
  function netText(rx, tx) {
    return (rx == null && tx == null)
      ? "N/A"
      : "↓ " + fmtNum(rx) + " ↑ " + fmtNum(tx) + " Mbps";
  }
  // Overview table (desktop full columns, mobile slim columns):
  // bytes like the reference layout — 59B, 7K, 19.7M, 14.97T.
  function fmtBytes(n) {
    if (n == null || isNaN(n)) return "—";
    var u = ["B", "K", "M", "G", "T", "P"], i = 0, v = Math.abs(n);
    while (v >= 1024 && i < u.length - 1) { v /= 1024; i += 1; }
    var s = i === 0 ? String(Math.round(v))
      : (v >= 100 ? v.toFixed(0) : v >= 10 ? v.toFixed(1) : v.toFixed(2)).replace(/\.?0+$/, "");
    return s + u[i];
  }
  function netRateText(rxMbps, txMbps) {
    if (rxMbps == null && txMbps == null) return "—";
    var b = function (m) { return m == null ? "—" : fmtBytes(m * 1e6 / 8); };
    return b(rxMbps) + " | " + b(txMbps);
  }
  function trafficText(h) {
    if (h.net_rx_bytes == null && h.net_tx_bytes == null) return "—";
    return fmtBytes(h.net_rx_bytes) + " | " + fmtBytes(h.net_tx_bytes);
  }
  function fmtUptimeTable(sec) {
    if (sec == null) return "—";
    var d = Math.floor(sec / 86400), h = Math.floor(sec % 86400 / 3600),
        m = Math.floor(sec % 3600 / 60), s = Math.floor(sec % 60);
    if (document.documentElement.lang === "en") {
      if (d) return d + "d";
      if (h) return h + "h " + m + "m";
      return m + "m";
    }
    if (d) return d + " 天";
    if (h) return h + " 小时 " + m + " 分";
    if (m) return m + " 分";
    return s + " 秒";
  }
  function systemText(h) {
    var s = h.os_distro || h.os || "";
    if (h.metric_scope === "container") s += (s ? " · " : "") + t("scope_container_short");
    return s || "—";
  }
  function pctCell(field, value, status) {
    var pct = value == null ? 0 : Math.max(0, Math.min(100, value));
    var label = value == null ? (status === "Offline" ? t("pill_offline") : "—") : fmtPct(value);
    return '<div class="pctbar ' + barClass(value, status) + '">' +
      '<i data-bar="' + field + '" style="width:' + pct + '%"></i>' +
      '<span data-field="' + field + '">' + label + "</span></div>";
  }
  function overviewTableHTML(hosts) {
    var head = "<thead><tr>" +
      "<th>" + esc(t("th_status")) + "</th><th>" + esc(t("th_node")) + "</th>" +
      '<th class="col-desk">' + esc(t("th_system")) + "</th>" +
      "<th>" + esc(t("th_location")) + "</th>" +
      '<th class="col-desk">' + esc(t("th_uptime")) + "</th>" +
      '<th class="col-desk">' + esc(t("th_load")) + "</th>" +
      "<th>" + esc(t("th_net")) + "</th>" +
      '<th class="col-desk">' + esc(t("th_traffic")) + "</th>" +
      '<th>CPU</th><th class="col-desk">' + esc(t("memory")) + "</th>" +
      '<th class="col-desk">' + esc(t("th_disk")) + "</th></tr></thead>";
    var rows = hosts.map(function (h) {
      var off = h.status === "Offline";
      var pill = off
        ? '<span class="pill pill-off" data-field="pill">' + esc(t("pill_offline")) + "</span>"
        : '<span class="pill pill-on" data-field="pill">' + esc(t("pill_online")) + "</span>";
      return '<tr class="host-row-el' + (off ? " offline" : "") + '" data-id="' + esc(h.agent_id) + '">' +
        "<td>" + pill + "</td>" +
        '<td class="td-name" title="' + esc(h.name) + '">' + esc(h.name) + "</td>" +
        '<td class="col-desk" data-field="tsys">' + esc(systemText(h)) + "</td>" +
        "<td data-field=\"tloc\">" + esc(h.location || "—") + "</td>" +
        '<td class="col-desk"><span data-field="tuptime">' + esc(off ? "—" : fmtUptimeTable(h.uptime_sec)) + "</span></td>" +
        '<td class="col-desk"><span data-field="tload">' + (off || h.load1 == null ? "—" : fmtNum(h.load1)) + "</span></td>" +
        '<td class="td-net"><span data-field="tnet">' + esc(off ? "—" : netRateText(h.net_rx_mbps, h.net_tx_mbps)) + "</span></td>" +
        '<td class="col-desk td-net" data-field="ttraffic">' + esc(trafficText(h)) + "</td>" +
        "<td>" + pctCell("cpu", off ? null : h.cpu_pct, h.status) + "</td>" +
        '<td class="col-desk">' + pctCell("mem", off ? null : h.mem_pct, h.status) + "</td>" +
        '<td class="col-desk">' + pctCell("disk", off ? null : h.disk_pct, h.status) + "</td></tr>";
    }).join("");
    return '<div class="card overview-table-wrap"><table class="overview-table">' +
      head + "<tbody>" + rows + "</tbody></table></div>";
  }
  // One metric column of a host card: label above, big value, 6px bar
  // below. The three columns share the row equally (flex:1, min-width:0
  // in CSS), so a label or a value can never paint over its neighbours
  // — the old mobile table's 56px fixed columns did exactly that.
  // The <i> keeps the 100 ms linear width transition from style.css
  // (.bar > i); the offline bar (.bar.off) has transition:none.
  function metricBlock(field, value, status, label, tail) {
    var pct = value == null ? 0 : Math.max(0, Math.min(100, value));
    return '<div class="hc-metric"><span class="hm-label">' + esc(label) + "</span>" +
      '<span class="hm-value-row"><span class="hm-value" data-field="' + field + '">' + fmtPct(value) + "</span>" +
      (tail || "") + "</span>" +
      '<div class="bar ' + barClass(value, status) + '"><i data-bar="' + field + '" style="width:' + pct + '%"></i></div></div>';
  }
  // Card header spec line: "Linux · 2 vCPU · 4 GB". Unknown parts are
  // omitted, never shown as N/A; an empty spec drops the whole line.
  function specText(h) {
    var parts = [];
    if (h.os_distro || h.os) parts.push(h.os_distro || h.os);
    if (h.cpu_cores) parts.push(h.cpu_cores + " vCPU");
    if (h.mem_total_gb) parts.push(fmtNum(h.mem_total_gb, " GB"));
    if (h.metric_scope === "container") parts.push(t("scope_container"));
    return parts.join(" · ");
  }
  // Expandable extra layer (Swap, disk I/O, top process, Agent,
  // specs). Items with no data are omitted, never zero-filled or
  // shown as N/A placeholders. Swap and disk I/O tick every second;
  // the rest is per-batch / per-host data, refreshed on new batches.
  function extraRowHTML(h) {
    var items = [];
    if (h.swap_pct != null) {
      var sw = fmtPct(h.swap_pct);
      if (h.swap_total_gb) sw += " · " + fmtNum(h.swap_pct / 100 * h.swap_total_gb, " / ") + fmtNum(h.swap_total_gb, " GB");
      items.push('<span class="x-item">Swap <b><span data-field="swap">' + esc(sw) + "</span></b></span>");
    }
    if (h.disk_read_mbps != null || h.disk_write_mbps != null) {
      items.push('<span class="x-item">' + esc(t("disk_read")) + "/" + esc(t("disk_write")) + ' <b><span data-field="diskio">' + esc(diskIoText(h.disk_read_mbps, h.disk_write_mbps)) + "</span></b></span>");
    }
    if (h.agent_version) items.push('<span class="x-item">Agent <b>' + esc(h.agent_version) + "</b></span>");
    var cpuSpec = (h.cpu_cores ? h.cpu_cores + " / " : "") + (h.cpu_model || "");
    if (cpuSpec) items.push('<span class="x-item">' + esc(t("cpu_cores")) + " <b>" + esc(cpuSpec) + "</b></span>");
    if (h.mem_total_gb) items.push('<span class="x-item">' + esc(t("mem_total")) + " <b>" + fmtNum(h.mem_total_gb, " GB") + "</b></span>");
    if (h.disk_total_gb) items.push('<span class="x-item">' + esc(t("disk_total")) + " <b>" + fmtNum(h.disk_total_gb, " GB") + "</b></span>");
    var sys = (h.os_distro || h.os || "") + (h.arch ? " · " + h.arch : "");
    if (sys) items.push('<span class="x-item">' + esc(sys) + "</span>");
    var acts = '<span class="x-actions">' +
      '<button class="btn btn-secondary btn-xs" data-act="reissue">' + esc(t("reissue_install")) + "</button>" +
      '<button class="btn btn-danger btn-xs" data-act="delete">' + esc(t("delete_host")) + "</button></span>";
    return items.join("") + acts;
  }
  function renderOverview(hosts, deletedView) {
    $("#stat-total").textContent = hosts.length;
    // Category counts are NOT written here for the live view: the
    // 1 s tick owns them, classifying the same interpolated CPU
    // values it paints (see paintStatCounts). Writing raw-value
    // counts on the 2 s poll disagreed with the bars between
    // ticks. Deleted view is static (no tick), so count it here
    // from the same raw values its cards show; empty likewise.
    if (deletedView || !hosts.length) {
      var counts = { Normal: 0, Warning: 0, Critical: 0, Offline: 0 };
      hosts.forEach(function (h) { counts[liveStatus(h, h.status)] += 1; });
      paintStatCounts(counts);
    }
    var oh = $("#overview-hint"), dh = $("#deleted-hint");
    if (oh) oh.style.display = deletedView ? "none" : "";
    if (dh) dh.style.display = deletedView ? "" : "none";
    var hc = $("#hosts-count");
    if (hc) hc.textContent = hosts.length;
    var grid = $("#hosts-grid");
    if (!hosts.length) {
      grid.innerHTML = '<div class="card empty">' + esc(deletedView ? t("deleted_empty") : t("no_hosts")) + "</div>";
      overviewSig = ""; playback = {};
      return;
    }
    // Rebuild the cards only when the host set or a status changes.
    // (Order-insensitive: within one status the backend order moves
    // with last_report_at, and that must not reshuffle the cards.)
    // Otherwise the 1 s display tick only updates numbers in place, so
    // the cards never flicker or jump while the values move.
    // Row order is FIXED once rendered (backend abnormal-first at
    // first paint): status flips must not reshuffle rows live.
    var sig = hosts.map(function (h) { return h.agent_id; }).sort().join("|") +
      (deletedView ? "|del" : "");
    if (sig === overviewSig && grid.children.length) {
      if (!deletedView) hosts.forEach(function (h) {
        var row = gridCard(h.agent_id); if (!row) return;
        var off = h.status === "Offline";
        row.classList.toggle("offline", off);
        var pill = row.querySelector('[data-field="pill"]');
        if (pill) {
          var pc = "pill " + (off ? "pill-off" : "pill-on");
          if (pill.className !== pc) pill.className = pc;
          var pt = off ? t("pill_offline") : t("pill_online");
          if (pill.textContent !== pt) pill.textContent = pt;
        }
        [["tsys", systemText(h)], ["tloc", h.location || "—"], ["ttraffic", trafficText(h)]].forEach(function (kv) {
          var el = row.querySelector('[data-field="' + kv[0] + '"]');
          if (el && el.textContent !== kv[1]) el.textContent = kv[1];
        });
      });
      return;
    }
    overviewSig = sig;
    if (!deletedView) {
      overviewNeedsPaint = true;
      grid.innerHTML = overviewTableHTML(hosts);
      $all(".host-row-el", grid).forEach(function (el) {
        el.addEventListener("click", function () {
          if (publicMode) return;
          go("#/hosts/" + encodeURIComponent(el.getAttribute("data-id")));
        });
      });
      return;
    }
    // One card per host (design mockup: status strip + tinted header,
    // name + specs, status badge, CPU / memory / disk columns, footer
    // with network / Load / uptime / Agent). Colors are Argus scheme A
    // only — the mockup's vivid red / yellow / green are not copied.
    // The backend already sorts abnormal-first (Offline > Critical >
    // Warning > Normal). Reissue / delete live in the expand layer
    // (and on the detail page), not as small buttons on the card.
    grid.innerHTML = hosts.map(function (h) {
      var off = h.status === "Offline";
      var cls = STATUS_CLASS[h.status] || "offline";
      var badge = deletedView
        ? '<span class="badge badge-offline"><i class="bi">⊘</i>' + esc(t("deleted_badge")) + "</span>"
        : statusBadge(h.status);
      var spec = specText(h);
      if (h.last_report_ip) {
        spec += (spec ? " · " : "") +
          '<span class="hc-ip mono" data-copy="' + esc(h.last_report_ip) + '" title="' + esc(h.last_report_ip) + '">' +
          esc(h.last_report_ip) + "</span>";
      }
      if (deletedView) {
        spec += (spec ? "<br>" : "") +
          esc(h.cleanup_confirmed ? t("cleanup_confirmed") : t("cleanup_pending")) +
          (h.deleted_at ? " · " + esc(fmtTime(h.deleted_at)) : "");
      }
      var expanded = !!expandedHosts[h.agent_id];
      return '<article class="host-card st-' + cls + (off ? " offline" : "") + (expanded ? " expanded" : "") +
        '" data-id="' + esc(h.agent_id) + '">' +
        '<div class="hc-top" aria-hidden="true"></div>' +
        '<div class="hc-head"><div class="hc-title">' +
        '<b class="hc-name" title="' + esc(h.name) + '">' + esc(h.name) + "</b>" +
        (spec ? '<div class="hc-spec">' + spec + "</div>" : "") +
        "</div>" + badge +
        (deletedView || publicMode ? "" :
          '<button class="expand-btn" data-act="expand" aria-expanded="' + (expanded ? "true" : "false") +
          '" aria-label="' + esc(t("expand_extra")) + '">⌄</button>') +
        "</div>" +
        '<div class="hc-metrics">' +
        metricBlock("cpu", h.cpu_pct, h.status, t("cpu")) +
        metricBlock("mem", h.mem_pct, h.status, t("memory")) +
        metricBlock("disk", h.disk_pct, h.status, t("disk")) +
        "</div>" +
        '<div class="hc-foot">' +
        '<span class="hf-item"><span data-field="net">' + esc(netText(h.net_rx_mbps, h.net_tx_mbps)) + "</span></span>" +
        '<span class="hf-item">' + esc(t("load")) + ' <span data-field="load1">' + fmtNum(h.load1) + "</span> / " +
        '<span data-field="load5">' + fmtNum(h.load5) + "</span> / " +
        '<span data-field="load15">' + fmtNum(h.load15) + "</span></span>" +
        // Uptime starts a new footer line on mobile: the first line
        // (network + Load) was crowded while the second line held only
        // uptime. Desktop keeps the single-line footer.
        '<span class="hf-break"></span>' +
        '<span class="hf-item">' + esc(t("uptime")) + ' <span data-field="uptime">' + fmtUptimeShort(h.uptime_sec) + "</span></span>" +
        // Online cards show no last-report age (offline badge covers
        // it); offline cards keep Last Seen as an absolute time.
        (off ? '<span class="hf-item">' + esc(t("last_seen")) + ' <span data-field="lastseen">' +
          esc(fmtTime(h.last_report_at)) + "</span></span>" : "") +
        "</div>" +
        // Public mode: no expand layer (it holds reissue / delete),
        // so there is nothing to expand into.
        (deletedView || publicMode ? "" :
          '<div class="hc-extra' + (expanded ? " open" : "") + '">' + extraRowHTML(h) + "</div>") +
        "</article>";
    }).join("");
    $all(".host-card", grid).forEach(function (el) {
      el.addEventListener("click", function (e) {
        if (publicMode) return; // public page is read-only: no detail page
        if (e.target.closest("button") || e.target.closest("[data-copy]")) return; // expand / IP copy handle themselves
        if (showDeleted) return; // deleted hosts have no detail page
        go("#/hosts/" + encodeURIComponent(el.getAttribute("data-id")));
      });
      var xb = el.querySelector('[data-act="expand"]');
      if (xb) xb.addEventListener("click", function (e) {
        e.stopPropagation();
        toggleExtra(el.getAttribute("data-id"));
      });
    });
    $all("[data-copy]", grid).forEach(function (el) {
      el.addEventListener("click", function (e) {
        e.stopPropagation();
        var ip = el.getAttribute("data-copy");
        if (!ip) return;
        copyText(ip).then(function () { toast(t("copied")); }, function () {});
      });
    });
    $all(".hc-extra [data-act]", grid).forEach(function (btn) {
      btn.addEventListener("click", function (e) {
        e.stopPropagation();
        var card = btn.closest(".host-card");
        var id = card ? card.getAttribute("data-id") : null;
        if (!id) return;
        if (btn.getAttribute("data-act") === "reissue") openReissueModal(id);
        else openDeleteModal(id);
      });
    });
  }
  // Expand / collapse one host's extra layer. Expanding never moves
  // the card, never changes the sort order, and the state survives the
  // next rebuild (renderOverview re-applies it from expandedHosts).
  function toggleExtra(agentId) {
    var card = gridCard(agentId);
    if (!card) return;
    var extra = card.querySelector(".hc-extra");
    if (!extra) return;
    var open = !extra.classList.contains("open");
    if (open) { expandedHosts[agentId] = true; extra.classList.add("open"); card.classList.add("expanded"); }
    else { delete expandedHosts[agentId]; extra.classList.remove("open"); card.classList.remove("expanded"); }
    var xb = card.querySelector('[data-act="expand"]');
    if (xb) xb.setAttribute("aria-expanded", open ? "true" : "false");
  }

  /* ---------- interpolated playback (overview + public) ----------
   * The Agent samples every sample interval (default 10 s) but reports
   * one batch per report interval (default 120 s), so without playback
   * the numbers would only move once per batch. The backend returns the
   * latest batch's real points; the frontend plays them back at
   * display-frame rate (DISPLAY_MS) so bars glide like a live feed.
   * Playback is Catmull-Rom spline + Ornstein-Uhlenbeck noise, NOT
   * linear: a straight line between two real points moves at a dead
   * constant speed and looks fake. The spline (4 points, endpoints
   * clamped) eases in and out of each real point, and a slow
   * mean-reverting (OU) wobble is added on top — white noise would
   * jitter every second and look faker. The wobble's size comes from
   * each metric's own recent spread (std dev over the batch): CPU /
   * Load / network get a visible wobble, memory / disk barely move,
   * because their real values barely move. The wobble is capped at
   * 20% of the current segment's real-point difference (or 20% of the
   * local std dev when the segment is flat), so it never fakes a spike.
   * This is DISPLAY interpolation only: the real measurement is still
   * one sample per sample interval. A real point is always shown
   * exactly when its time comes (step boundary, no noise added); when
   * the batch runs out we hold the last real point -- never extrapolate
   * past the data. A new batch restarts playback from its first real
   * point and resets the wobble, so a late batch snaps to real values
   * at once: no drift, no accumulated error. Offline cards/hosts never
   * play: they keep last-known values. Percentages are clamped to
   * [0, 100], rates and loads to >= 0; uptime is never wobbled.
   * Network is interpolated as the per-sample rate (the backend stores
   * rates, not cumulative counters). Missing values stay N/A: a null
   * endpoint falls back to the other endpoint, never to a faked 0.
   * Fetching (every sample interval) only brings new batches; the 1 s
   * display timer does all the moving. Polling keeps running in a
   * background tab; browsers may throttle hidden-tab timers, so we
   * refresh immediately on visibility return. */
  function lerpNum(a, b, frac) {
    if (a == null) return b;
    if (b == null) return a;
    return a + (b - a) * frac;
  }
  // Standard normal sample (Box-Muller); drives the OU wobble below.
  function randn() {
    var u = 0, v = 0;
    while (u === 0) u = Math.random();
    while (v === 0) v = Math.random();
    return Math.sqrt(-2 * Math.log(u)) * Math.cos(2 * Math.PI * v);
  }
  // Catmull-Rom spline through p1 -> p2, shaped by neighbours p0/p3.
  // t = 0 gives exactly p1, t = 1 exactly p2; nulls fall back to linear.
  function catmullRom(p0, p1, p2, p3, t) {
    if (p1 == null) return p2;
    if (p2 == null) return p1;
    if (p0 == null || p3 == null) return lerpNum(p1, p2, t);
    var t2 = t * t, t3 = t2 * t;
    return 0.5 * ((2 * p1) + (-p0 + p2) * t +
      (2 * p0 - 5 * p1 + 4 * p2 - p3) * t2 +
      (-p0 + 3 * p1 - 3 * p2 + p3) * t3);
  }
  // Metrics the spline plays, with their clamp after the wobble.
  // uptime_sec is splined but never wobbled (it only ever grows).
  var PLAY_METRICS = [
    { k: "cpu_pct", clamp: "pct" }, { k: "mem_pct", clamp: "pct" },
    { k: "disk_pct", clamp: "pct" }, { k: "net_rx_mbps", clamp: "min0" },
    { k: "net_tx_mbps", clamp: "min0" }, { k: "load1", clamp: "min0" },
    { k: "load5", clamp: "min0" }, { k: "load15", clamp: "min0" },
    { k: "swap_pct", clamp: "pct" }, { k: "disk_read_mbps", clamp: "min0" },
    { k: "disk_write_mbps", clamp: "min0" }
  ];
  // Per-metric std dev over the batch's real points: the wobble's σ.
  // Nulls skipped; too few points -> 0 (no wobble).
  function batchSigma(points) {
    var sig = {};
    PLAY_METRICS.forEach(function (m) {
      var vals = [];
      points.forEach(function (p) { if (p[m.k] != null) vals.push(p[m.k]); });
      if (vals.length < 2) { sig[m.k] = 0; return; }
      var mean = vals.reduce(function (a, b) { return a + b; }, 0) / vals.length;
      var v = vals.reduce(function (a, b) { return a + (b - mean) * (b - mean); }, 0) / vals.length;
      sig[m.k] = Math.sqrt(v);
    });
    return sig;
  }
  function interpPoint(pm1, p0, p1, p2, frac) {
    // Smoothstep easing between the two real points only: no spline
    // overshoot, no direction reversals (ss-style ease glide).
    var e = frac * frac * (3 - 2 * frac);
    var pt = { disk_mount: p0.disk_mount };
    PLAY_METRICS.forEach(function (m) {
      pt[m.k] = lerpNum(p0[m.k], p1[m.k], e);
    });
    pt.uptime_sec = lerpNum(p0.uptime_sec, p1.uptime_sec, e);
    return pt;
  }
  // OU wobble, stepped by dt seconds per call (one display frame).
  // ou[k] mean-reverts to 0 with rate OU_THETA; diffusion is sized
  // so its stationary std is σ at any frame rate. Clamped to 20% of
  // max(|segment diff|, σ): never a fake spike.
  var OU_THETA = 0.7;
  // Sparse-mode wobble scale per metric: CPU/network visibly alive,
  // memory/disk/load only a smooth small drift. Sigma itself comes
  // from the metric's recent real points and the cap below bounds it.
  var SPARSE_NOISE_SCALE = {
    cpu_pct: 1, net_rx_mbps: 1, net_tx_mbps: 1,
    disk_read_mbps: 0.8, disk_write_mbps: 0.8,
    mem_pct: 0.3, disk_pct: 0.2, swap_pct: 0.3,
    load1: 0.35, load5: 0.25, load15: 0.2
  };
  function applyNoise(st, pt, p0, p1) {
    // No synthetic wobble: ss-style calm. Values move only between
    // real points; fake jitter made digits dance (Tristan, 12-24).
    return pt;
  }
  // The point to display right now, without stepping: the next real
  // point exactly at its boundary, a splined + wobbled point in
  // between, or the last real point once the batch runs out.
  function currentPoint(st) {
    var n = st.points.length;
    if (st.idx >= n - 1) return st.points[n - 1];
    var frac = st.step / st.sampleSec;
    if (frac === 0) return st.points[st.idx];
    var pm1 = st.points[st.idx - 1] || st.points[st.idx];
    var p2 = st.points[st.idx + 2] || st.points[st.idx + 1];
    var pt = interpPoint(pm1, st.points[st.idx], st.points[st.idx + 1], p2, frac);
    return applyNoise(st, pt, st.points[st.idx], st.points[st.idx + 1]);
  }

  // Sparse hosts (sh client: one point per 30 s report) have no batch
  // segment to play back. They use delayed interpolation instead:
  // the display clock runs one segment (last point gap, ~30 s)
  // behind real time, so the value shown is always between the last
  // two real points, moving every second and passing exactly through
  // each real point. Never extrapolates past the latest point; if a
  // report is late the display holds the latest real value.
  // clockOffsetMs (agent ts minus centre receipt time) keeps the
  // display aligned even if the agent clock skews from the browser.
  function pointMs(p) { var t = Date.parse(p.ts); return isNaN(t) ? null : t; }
  function isSparse(pts) {
    if (pts.length < 2) return pts.length === 1;
    var gaps = [];
    for (var i = 1; i < pts.length; i++) {
      var a = pointMs(pts[i - 1]), b = pointMs(pts[i]);
      if (a != null && b != null && b > a) gaps.push(b - a);
    }
    if (!gaps.length) return false;
    gaps.sort(function (x, y) { return x - y; });
    var median = gaps[Math.floor(gaps.length / 2)];
    return median > sampleSec * 1500;
  }
  function sparsePoint(st) {
    var pts = st.points, n = pts.length;
    if (n < 2) return pts[0];
    var tLast = pointMs(pts[n - 1]), tPrev = pointMs(pts[n - 2]);
    if (tLast == null || tPrev == null) return pts[n - 1];
    var gap = Math.min(300000, Math.max(5000, tLast - tPrev));
    var target = Date.now() + (st.clockOffsetMs || 0) - gap;
    if (target <= pointMs(pts[0])) return pts[0];
    if (target >= tLast) return pts[n - 1];
    var i = n - 2;
    while (i > 0 && pointMs(pts[i]) > target) i--;
    var t0 = pointMs(pts[i]), t1 = pointMs(pts[i + 1]);
    if (t0 == null || t1 == null || t1 <= t0) return pts[i + 1];
    var frac = (target - t0) / (t1 - t0);
    if (frac <= 0) return pts[i];
    if (frac >= 1) return pts[i + 1];
    var pm1 = pts[i - 1] || pts[i];
    var p2 = pts[i + 2] || pts[i + 1];
    var pt = interpPoint(pm1, pts[i], pts[i + 1], p2, frac);
    // Wobble fades to zero at segment boundaries so the display
    // passes exactly through each real point.
    var noisy = applyNoise(st, Object.assign({}, pt), pts[i], pts[i + 1]);
    var fade = Math.sin(Math.PI * frac);
    PLAY_METRICS.forEach(function (m) {
      if (pt[m.k] != null && noisy[m.k] != null) {
        pt[m.k] = pt[m.k] + (noisy[m.k] - pt[m.k]) * fade;
      }
    });
    return pt;
  }
  // Advance one display frame (step is fractional seconds into the
  // current segment), then return the point to display.
  function advanceState(st) {
    if (st.sparse) return sparsePoint(st);
    var n = st.points.length;
    if (st.idx < n - 1) {
      st.step += DISPLAY_MS / 1000;
      while (st.step >= st.sampleSec && st.idx < n - 1) {
        st.idx += 1; st.step -= st.sampleSec;
      }
      if (st.idx >= n - 1) st.step = 0;
    }
    return currentPoint(st);
  }
  function displayTick() {
    // Overview only: the detail page is static history and never ticks.
    if (currentView === "overview") overviewTick();
  }
  var lastHosts = [];
  function overviewTick() {
    if (showDeleted) return;
    var nowMs = Date.now();
    var counts = { Normal: 0, Warning: 0, Critical: 0, Offline: 0 };
    lastHosts.forEach(function (h) {
      var vals = interpValues(h, nowMs);
      counts[liveStatus(vals, h.status)] += 1;
      var card = gridCard(h.agent_id);
      if (card) paintValues(card, vals, h);
    });
    if (lastHosts.length) paintStatCounts(counts);
  }
  // Interpolated display values between two REAL points (Tristan,
  // 2026-12-24): ss-like effect -- integer labels that change
  // gradually, bar gliding with .6s ease, no stripes -- but our
  // real points are 30 s apart, so the display clock lags one
  // segment behind and linearly interpolates between the two
  // bracketing real points. Catmull-Rom + light OU wobble (see
  // below), never extrapolates past the latest point (a late
  // report just holds the latest value). Evaluated every second
  // by the display tick; the 2 s poll fetches new real points.
  var INTERP_FIELDS = ["cpu_pct", "mem_pct", "disk_pct", "net_rx_mbps",
    "net_tx_mbps", "load1", "load5", "load15", "swap_pct",
    "disk_read_mbps", "disk_write_mbps"];
  function interpValues(h, nowMs) {
    var pts = (h.points || []).filter(function (p) { return p && p.ts; });
    if (pts.length < 2 || h.status === "Offline") return h;
    var ts = pts.map(function (p) { return Date.parse(p.ts); });
    if (ts.some(isNaN)) return h;
    var seg = (ts[ts.length - 1] - ts[ts.length - 2]) / 1000;
    if (!(seg >= 5 && seg <= 300)) seg = 30;
    var t = nowMs - seg * 1000;
    if (t >= ts[ts.length - 1]) return h;
    var i = 0;
    while (i < ts.length - 2 && t > ts[i + 1]) i += 1;
    if (t <= ts[0]) i = 0;
    var span = ts[i + 1] - ts[i];
    var f = span > 0 ? Math.max(0, Math.min(1, (t - ts[i]) / span)) : 1;
    var out = Object.assign({}, h);
    // Catmull-Rom through bracketing points (exact at real points)
    // + OU wobble, enlarged (Tristan 2026-12-24: restrained wobble
    // still looked fake): sigma from recent real points with a
    // per-metric floor so even stable hosts visibly breathe, scale
    // above the original full value, faded to zero at segment ends,
    // capped at 60% -- alive like real 1 s sampling.
    var pm1 = pts[i - 1] || pts[i], p2 = pts[i + 2] || pts[i + 1];
    var sig = batchSigma(pts);
    if (!h._ou) h._ou = {};
    var dt = h._ouT ? Math.min(5, Math.max(0.1, (nowMs - h._ouT) / 1000)) : 1;
    h._ouT = nowMs;
    var fade = Math.sin(Math.PI * f);
    INTERP_FIELDS.forEach(function (k) {
      var a = pts[i][k], b = pts[i + 1][k];
      if (a == null || b == null) { out[k] = f < 1 ? a : b; return; }
      var v = catmullRom(pm1[k], a, b, p2[k], f);
      var scale = (SPARSE_NOISE_SCALE[k] || 0.3) * 2.4;
      var floor = { cpu_pct: 2.5, mem_pct: 0.7, disk_pct: 0.2,
        swap_pct: 0.35, load1: 0.09 }[k] || 0;
      var base = Math.max(sig[k] || 0, floor);
      var sigma = base * scale;
      if (sigma > 0 && fade > 0) {
        var ou = h._ou[k] || 0;
        ou += -OU_THETA * ou * dt + sigma * Math.sqrt(2 * OU_THETA * dt) * randn();
        var cap = 0.6 * Math.max(Math.abs(b - a), base);
        ou = Math.max(-cap, Math.min(cap, ou));
        h._ou[k] = ou;
        v += ou * fade;
      }
      if (/_pct$/.test(k)) v = Math.max(0, Math.min(100, v));
      else v = Math.max(0, v);
      out[k] = v;
    });
    return out;
  }
  function syncPlayback(hosts) {
    // Store only -- never paint here. The poll resolves at arbitrary
    // phase (fetch latency), and painting on arrival broke the strict
    // 1 s display cadence (two paints close together, then a gap).
    // The aligned display tick paints within a second; the table's
    // first paint already carries values from renderOverview.
    // Carry the OU wobble state across polls: each poll brings fresh
    // host objects, and losing _ou/_ouT reset the wobble every 2 s.
    var prev = {};
    lastHosts.forEach(function (h) { prev[h.agent_id] = h; });
    hosts.forEach(function (h) {
      var p = prev[h.agent_id];
      if (p && p._ou) { h._ou = p._ou; h._ouT = p._ouT; }
    });
    lastHosts = hosts;
    // First paint after a grid rebuild: paint bars + counts from
    // one interpolated snapshot at once, instead of leaving raw
    // table values beside last tick's counts until the next
    // aligned tick. Polls without a rebuild never paint here.
    if (overviewNeedsPaint) { overviewNeedsPaint = false; overviewTick(); }
  }

  /* ---------- detail: history charts (static) ----------
   * Per ~/workspace/argus-detail-design.md (ChatGPT, 2026-11-30): the
   * detail page shows HISTORY, never a live tick. Curves are drawn
   * once from the real points the history endpoint returns; numbers
   * only change when a new report batch arrives. No 1 s interpolation,
   * no moving dot, no process sliding — the overview card (and the
   * public card, which plays the same latest batch) is the only
   * place that moves every second. Missing stretches break the line
   * (never bridged, never zero-filled); unsupported metrics are not
   * shown at all. Offline keeps its history; the page is not greyed.
   * One shared range for all tabs/charts (Tristan 2026-11-30: the
   * time setting applies to every chart, axes stay in sync). */
  var DETAIL_TABS = ["all", "cpu", "ram", "net", "disk", "misc"];
  var RANGES = ["3h", "6h", "12h", "24h", "72h", "7d", "15d", "30d", "3m", "6m", "1y", "3y", "6y"];
  var detailRangeValue = "24h"; // single shared range, not per-tab
  var serverInfoCollapsed = true;
  function detailRange() { return detailRangeValue; }
  // §18 unified chart palette (muted, Argus palette A family).
  var CHART_COLORS = {
    cpu: "#5879A8", user: "#8A6FA8", system: "#4D8C83",
    iowait: "#B08A4E", steal: "#B66B7B", mem: "#8A6FA8",
    swap: "#B66B7B", rx: "#4D8C83", tx: "#B66B7B",
    disk: "#B08A4E", read: "#5879A8", write: "#B66B7B",
    load1: "#6B7280", load5: "#5879A8", load15: "#8A6FA8",
    ping: "#738B58"
  };
  var CHART_W = 600, CHART_H = 200, CHART_PL = 46, CHART_PR = 10, CHART_PT = 10, CHART_PB = 22;
  // X-axis labels adapt to the range (§7): short ranges HH:MM, 12h/24h
  // hours, 72h/7d date + hour, 15d–6m date, 1y–6y month.
  function fmtAxisTime(range, ts) {
    var d = new Date(ts);
    if (isNaN(d.getTime())) return "";
    var p = function (n) { return (n < 10 ? "0" : "") + n; };
    if (range === "1h" || range === "3h" || range === "6h") return p(d.getHours()) + ":" + p(d.getMinutes());
    if (range === "12h" || range === "24h") return p(d.getHours()) + ":00";
    if (range === "72h" || range === "7d") return (d.getMonth() + 1) + "/" + d.getDate() + " " + p(d.getHours()) + ":00";
    if (range === "15d" || range === "30d" || range === "3m" || range === "6m") return (d.getMonth() + 1) + "/" + d.getDate();
    return d.getFullYear() + "-" + p(d.getMonth() + 1);
  }
  // Net values are stored in Mbps (megabits/s); one chart, one unit.
  // Tier up instead of printing ever-longer numbers in Gbps.
  function bitsUnit(maxV) {
    if (maxV >= 1000000) return { div: 1000000, unit: " Tbps" };
    if (maxV >= 1000) return { div: 1000, unit: " Gbps" };
    if (maxV >= 1) return { div: 1, unit: " Mbps" };
    return { div: 0.001, unit: " Kbps" };
  }
  function bitsFmt(maxV) {
    var u = bitsUnit(maxV);
    return function (v) { return v == null ? "N/A" : fmtNum(v / u.div, u.unit); };
  }
  // Disk I/O is stored in Mbps (megabits); the design shows MB/s,
  // tiering to GB/s so fast arrays do not print five-digit MB/s.
  function fmtMBps(v) {
    if (v == null) return "N/A";
    var mb = v / 8;
    return mb >= 1000 ? fmtNum(mb / 1000, " GB/s") : fmtNum(mb, " MB/s");
  }
  // Nice ceiling for axis tops: 1/1.5/2/2.5/3/4/5/6/8/10 x power of 10.
  function niceCeil(x) {
    if (!(x > 0)) return 1;
    var exp = Math.floor(Math.log10(x));
    var f = x / Math.pow(10, exp);
    var nf = f <= 1 ? 1 : f <= 1.5 ? 1.5 : f <= 2 ? 2 : f <= 2.5 ? 2.5 :
      f <= 3 ? 3 : f <= 4 ? 4 : f <= 5 ? 5 : f <= 6 ? 6 : f <= 8 ? 8 : 10;
    return nf * Math.pow(10, exp);
  }
  // SVG history chart: one polyline per line, nulls break the line
  // (a missing stretch is a gap, never bridged), light area fill under
  // each line. The Y axis auto-scales to the data: top = nice ceiling
  // of the 99th percentile with headroom. A spike only slightly above
  // that top gets its head shown (the axis is raised to fit it, up to
  // 2x the p99 top) instead of being flattened at the top edge; only
  // an extreme outlier (>2x) stays clamped, and then its true value
  // is labelled at the peak — the stats table under the chart was
  // removed, so the label is the only place the true max is visible.
  // A leading stretch with no data at all is shaded and
  // labelled, never silently empty.
  // Sizing (axis text must never stretch): the SVG is drawn with a
  // viewBox matching the container's real pixel size (measured after
  // insertion, see fitCharts) and NO preserveAspectRatio="none" — the
  // old 600x200 viewBox stretched to full width squashed the axis
  // labels ~1.8x horizontally on desktop. vw/vh default to the
  // 600x200 fallback used before insertion. Lines may carry
  // axis: "right" for a second (right) Y axis — left and right tops
  // are scaled independently from each line group's own p99, and
  // extra.rightFmt formats the right ticks. Axis paddings are sized
  // from the longest tick label (~6.6px/char at 11px font + gap):
  // the old fixed 46px left padding clipped wide labels ("38 MB/s"
  // lost its left half). Geometry is exposed on chartSVG._geom so
  // chartCard/fitCharts/tooltip use the same pl/pr.
  function chartSVG(hist, lines, fmtVal, pct, vw, vh, extra) {
    vw = vw || CHART_W;
    vh = vh || CHART_H;
    extra = extra || {};
    var rightFmt = extra.rightFmt || null;
    var rawPts = (hist && hist.points) || [];
    // Display thinning (Hetrix-like): the backend buckets history to
    // 120 s (one point per 2 min), so short ranges already arrive
    // smooth; for very long ranges the backend widens buckets to keep
    // <=500 points, and drawing still caps at ~180 points here so the
    // five lines read as smooth layered bands instead of a comb. Stats
    // table and tooltip keep the unthinned points and true values —
    // this is display aggregation, never invented data.
    var pts = rawPts;
    if (rawPts.length > 180) {
      var binSize = Math.ceil(rawPts.length / 180);
      var thinned = [];
      for (var b = 0; b < rawPts.length; b += binSize) {
        var bin = rawPts.slice(b, b + binSize);
        var avg = { ts: bin[0].ts };
        Object.keys(bin[0]).forEach(function (k) {
          if (k === "ts") return;
          var sum = 0, n = 0;
          bin.forEach(function (p) {
            if (typeof p[k] === "number" && p[k] != null) { sum += p[k]; n++; }
          });
          avg[k] = n ? sum / n : null;
        });
        thinned.push(avg);
      }
      pts = thinned;
    }
    if (!pts.length) return "";
    var from = new Date(hist.from).getTime(), to = new Date(hist.to).getTime();
    if (!(to > from)) return "";
    // Split lines by axis; each axis scales from its own data.
    var leftLines = [], rightLines = [];
    lines.forEach(function (ln) { (ln.axis === "right" ? rightLines : leftLines).push(ln); });
    function collect(ls) {
      var v = [];
      ls.forEach(function (ln) {
        pts.forEach(function (p) { if (p[ln.key] != null) v.push(p[ln.key]); });
      });
      return v;
    }
    var leftVals = collect(leftLines), rightVals = collect(rightLines);
    // No left data but right data: draw the right series on the
    // single (left) axis instead of an empty chart.
    var rightOnly = !leftVals.length && rightVals.length > 0;
    if (rightOnly) { leftLines = rightLines; leftVals = rightVals; rightLines = []; rightVals = []; }
    if (!leftVals.length) return "";
    function axisTop(vals, isPct) {
      var s = vals.slice().sort(function (a, b) { return a - b; });
      var p99 = s[Math.min(s.length - 1, Math.floor(0.99 * (s.length - 1)))];
      var mx = s[s.length - 1];
      function clampTop(t) { return isPct ? Math.min(100, Math.max(5, t)) : t; }
      var base = clampTop(niceCeil(Math.max(p99 * 1.15, mx * 0.05)));
      var top = base, clipped = false;
      if (mx > base) {
        // Peak just above the p99 top: raise the axis so the head is
        // fully visible (niceCeil of max, with headroom). Only an
        // extreme outlier (>2x the p99 top) keeps the p99 top, and
        // its true value is labelled at the peak instead.
        if (mx <= 2 * base) top = clampTop(niceCeil(mx * 1.15));
        else clipped = true;
      }
      return { top: top, max: mx, clipped: clipped };
    }
    var topLInfo = axisTop(leftVals, pct);
    var topL = topLInfo.top;
    var topRInfo = rightVals.length ? axisTop(rightVals, false) : { top: 0, max: 0, clipped: false };
    var topR = topRInfo.top;
    var hasRight = rightVals.length > 0;
    var leftFmt = rightOnly ? (rightFmt || fmtVal) : fmtVal;
    function tickLabels(top, fmt) {
      return [0, top / 3, 2 * top / 3, top].map(function (v) { return fmt(v); });
    }
    var leftLabels = tickLabels(topL, leftFmt);
    var maxL = 0;
    leftLabels.forEach(function (s) { maxL = Math.max(maxL, String(s).length); });
    var pl = Math.max(CHART_PL, Math.ceil(maxL * 6.6) + 10);
    var pr = CHART_PR;
    var rightLabels = [];
    if (hasRight) {
      rightLabels = tickLabels(topR, rightFmt || fmtVal);
      var maxR = 0;
      rightLabels.forEach(function (s) { maxR = Math.max(maxR, String(s).length); });
      pr = Math.max(52, Math.ceil(maxR * 6.6) + 10);
    }
    chartSVG._geom = { pl: pl, pr: pr };
    function X(ts) { return pl + (new Date(ts).getTime() - from) / (to - from) * (vw - pl - pr); }
    function Y(v, axis) {
      var top = axis === "right" ? topR : topL;
      v = Math.max(0, Math.min(v, top));
      return CHART_PT + (1 - v / top) * (vh - CHART_PT - CHART_PB);
    }
    var ticks = [0, topL / 3, 2 * topL / 3, topL];
    var out = '<svg class="chart-svg" viewBox="0 0 ' + vw + " " + vh + '">';
    // Leading no-data stretch: shade it and label it, so an empty
    // left side reads as "no data yet", not a broken chart.
    var firstTs = new Date(pts[0].ts).getTime();
    if (firstTs - from > (to - from) * 0.05) {
      var gx1 = X(pts[0].ts);
      if (gx1 - pl > 8) {
        out += '<rect x="' + pl + '" y="' + CHART_PT + '" width="' + (gx1 - pl).toFixed(1) + '" height="' + (vh - CHART_PT - CHART_PB) + '" fill="#F5F6F8"/>';
        if (gx1 - pl > 70) {
          out += '<text x="' + ((pl + gx1) / 2).toFixed(1) + '" y="' + (CHART_PT + 16) + '" text-anchor="middle" font-size="11" fill="#98A2B3">' + esc(t("no_data")) + '</text>';
        }
      }
    }
    ticks.forEach(function (tv) {
      var y = Y(tv, "left");
      out += '<line x1="' + pl + '" y1="' + y.toFixed(1) + '" x2="' + (vw - pr) + '" y2="' + y.toFixed(1) + '" stroke="#EAECF0" stroke-width="1"/>';
      out += '<text x="' + (pl - 6) + '" y="' + (y + 4).toFixed(1) + '" text-anchor="end" font-size="11" fill="#98A2B3">' + esc(leftFmt(tv)) + "</text>";
    });
    // Right-axis ticks: short tick marks + labels at the right edge,
    // no second set of gridlines (they would cross the left grid).
    if (hasRight) {
      [0, topR / 3, 2 * topR / 3, topR].forEach(function (tv, i) {
        var y = Y(tv, "right");
        out += '<line x1="' + (vw - pr) + '" y1="' + y.toFixed(1) + '" x2="' + (vw - pr + 4) + '" y2="' + y.toFixed(1) + '" stroke="#EAECF0" stroke-width="1"/>';
        out += '<text x="' + (vw - pr + 6) + '" y="' + (y + 4).toFixed(1) + '" text-anchor="start" font-size="11" fill="#98A2B3">' + esc(rightLabels[i]) + "</text>";
      });
    }
    [0, 1 / 3, 2 / 3, 1].forEach(function (f) {
      var ts = new Date(from + f * (to - from)).toISOString();
      var anchor = f === 0 ? "start" : f === 1 ? "end" : "middle";
      out += '<text x="' + X(ts).toFixed(1) + '" y="' + (vh - 6) + '" text-anchor="' + anchor + '" font-size="11" fill="#98A2B3">' + esc(fmtAxisTime(detailRange(), ts)) + "</text>";
    });
    // Area fills first (all lines), then the lines themselves on top,
    // so overlapping fills never cover a line.
    var fills = "", strokes = "";
    var baseY = Y(0, "left").toFixed(1);
    lines.forEach(function (ln) {
      var run = [], firstX = 0, lastX = 0;
      function flush() {
        if (run.length > 1) {
          fills += '<polygon data-key="' + ln.key + '" points="' + run.join(" ") + " " + lastX + "," + baseY + " " + firstX + "," + baseY + '" fill="' + ln.color + '" fill-opacity="0.10" stroke="none"/>';
          strokes += '<polyline data-key="' + ln.key + '" points="' + run.join(" ") + '" fill="none" stroke="' + ln.color + '" stroke-width="1"/>';
        } else if (run.length === 1) strokes += '<circle data-key="' + ln.key + '" cx="' + run[0].split(",")[0] + '" cy="' + run[0].split(",")[1] + '" r="2" fill="' + ln.color + '"/>';
        run = [];
      }
      pts.forEach(function (p) {
        var v = p[ln.key];
        if (v == null) { flush(); return; }
        var x = X(p.ts).toFixed(1);
        if (!run.length) firstX = x;
        lastX = x;
        run.push(x + "," + Y(v, ln.axis).toFixed(1));
      });
      flush();
    });
    out += fills + strokes;
    // Clipped extreme peaks: label the true max just below the top
    // edge so a flattened spike does not read as "max == axis top".
    // data-key matches the line, so a legend toggle hides the label
    // with its line. The value is the max of the drawn (thinned)
    // points, consistent with the axis itself.
    function peakLabel(info, axisLines, fmt) {
      if (!info.clipped) return "";
      var best = null;
      axisLines.forEach(function (ln) {
        pts.forEach(function (p) {
          if (p[ln.key] != null && (best == null || p[ln.key] > best.v)) best = { v: p[ln.key], ts: p.ts, ln: ln };
        });
      });
      if (!best) return "";
      var x = Math.max(pl + 26, Math.min(vw - pr - 26, X(best.ts)));
      return '<text class="chart-peak" data-key="' + best.ln.key + '" x="' + x.toFixed(1) + '" y="' + (CHART_PT + 13) + '" text-anchor="middle" font-size="11" font-weight="600" fill="' + best.ln.color + '">' + esc(fmt(best.v)) + "</text>";
    }
    out += peakLabel(topLInfo, leftLines, leftFmt);
    if (hasRight) out += peakLabel(topRInfo, rightLines, rightFmt || fmtVal);
    out += '<line class="chart-cross" x1="0" y1="' + CHART_PT + '" x2="0" y2="' + (vh - CHART_PB) + '" stroke="#98A2B3" stroke-width="1" style="display:none"/></svg>';
    return out;
  }
  // Lines with no data at all in this range are dropped (unsupported
  // metric: not shown, never zero-filled). Partial data keeps the line.
  function linesWithData(hist, lines) {
    var pts = (hist && hist.points) || [];
    return lines.filter(function (ln) {
      return pts.some(function (p) { return p[ln.key] != null; });
    });
  }
  // Per-chart hidden lines, page session only (reset on every detail
  // render entry): keyed by the chart's line signature.
  var chartHidden = {};
  function chartSig(lines) {
    return lines.map(function (ln) { return ln.key; }).join("|");
  }
  // Legend: color block + name only (no numbers — the stats table
  // below the chart was removed 2026-11-30). Multi-line legends are
  // clickable toggles: click hides/shows that line (dimmed +
  // struck-through when off). Single-line legends are static.
  function legendHTML(hist, lines, fmtVal) {
    var toggleable = lines.length > 1;
    var hidden = chartHidden[chartSig(lines)] || {};
    return '<div class="legend">' + lines.map(function (ln) {
      var off = hidden[ln.key] ? ' off' : '';
      var key = toggleable ? ' data-key="' + ln.key + '"' : '';
      return '<span class="legend-item' + off + '"' + key + '><i style="background:' + ln.color + '"></i>' +
        '<span class="legend-label">' + esc(ln.label) + "</span></span>";
    }).join("") + "</div>";
  }
  // Apply the stored hidden state to a rendered card's DOM: dim the
  // legend item and hide the line + its fill. Runs after every render
  // (and after fitCharts replaces the <svg> on resize).
  function applyLegendState(card) {
    if (!card) return;
    var svg = card.querySelector("svg");
    $all(".legend-item[data-key]", card).forEach(function (item) {
      var key = item.getAttribute("data-key");
      var sig = $all(".legend-item[data-key]", card).map(function (el) {
        return el.getAttribute("data-key");
      }).join("|");
      var off = !!(chartHidden[sig] && chartHidden[sig][key]);
      item.classList.toggle("off", off);
      if (svg) $all('[data-key="' + key + '"]', svg).forEach(function (el) {
        el.style.display = off ? "none" : "";
      });
    });
  }
  function applyAllLegendStates() {
    $all("#detail-body section.card").forEach(applyLegendState);
  }
  // Legend click toggles one line (state kept for this page session).
  function bindLegendToggles() {
    $all("#detail-body .legend-item[data-key]").forEach(function (item) {
      if (item._toggleBound) return;
      item._toggleBound = true;
      item.addEventListener("click", function () {
        var card = item.closest("section.card");
        if (!card) return;
        var keys = $all(".legend-item[data-key]", card).map(function (el) {
          return el.getAttribute("data-key");
        });
        var sig = keys.join("|");
        var key = item.getAttribute("data-key");
        chartHidden[sig] = chartHidden[sig] || {};
        chartHidden[sig][key] = !chartHidden[sig][key];
        applyLegendState(card);
      });
    });
    applyAllLegendStates();
  }
  // One chart card: title + chart + legend only. The Current/Average/
  // Max stats table was removed 2026-11-30 (Tristan: keep only the
  // legend); the backend stopped computing stats 2026-12-01. No data
  // at all in this range -> title + light empty state, never a fake curve.
  function chartCard(title, hist, lines, fmtVal, opts) {
    opts = opts || {};
    var live = linesWithData(hist, lines);
    var body;
    if (!live.length) {
      body = '<p class="na">' + esc(t("na_chart")) + "</p>";
    } else {
      // Per-line formatter (tooltip uses ln.fmt so right-axis lines
      // show MB/s, not %); geometry from chartSVG._geom so the
      // tooltip and resize re-render use the same paddings.
      live.forEach(function (ln) {
        ln.fmt = ln.axis === "right" ? (opts.rightFmt || fmtVal) : fmtVal;
      });
      var svg = chartSVG(hist, live, fmtVal, !!opts.pct, undefined, undefined, { rightFmt: opts.rightFmt || null });
      var g = chartSVG._geom || { pl: CHART_PL, pr: CHART_PR };
      CHART_LINES.push({ lines: live, fmt: fmtVal, hist: hist, pct: !!opts.pct, rightFmt: opts.rightFmt || null, pl: g.pl, pr: g.pr });
      body = '<div class="chart-wrap">' + svg +
        '<div class="chart-tip"></div></div>' +
        legendHTML(hist, live, fmtVal);
      if (opts.note) body += '<div class="muted" style="margin-top:4px">' + esc(opts.note) + "</div>";
    }
    return '<section class="card"><h2>' + esc(title) + "</h2>" + body + "</section>";
  }
  function cpuChart(hist) {
    return chartCard(t("chart_cpu"), hist, [
      { key: "cpu_pct", label: t("cpu"), color: CHART_COLORS.cpu },
      { key: "cpu_user_pct", label: t("cpu_user"), color: CHART_COLORS.user },
      { key: "cpu_system_pct", label: t("cpu_system"), color: CHART_COLORS.system },
      { key: "iowait_pct", label: t("iowait"), color: CHART_COLORS.iowait },
      { key: "steal_pct", label: t("steal"), color: CHART_COLORS.steal }
    ], fmtPct, { pct: true, fmtKey: "pct" });
  }
  function memSwapChart(hist, hostInfo) {
    // Merged 2026-11-30: Memory and Swap were two cards, now one
    // chart, one line each (same pattern as diskChart). No
    // Buffered/Cached: the Agent does not collect them, never
    // fabricated. linesWithData drops the Swap line when the host
    // has no Swap configured (or no Swap points in range); the
    // memory line is always shown when it has data. No note line:
    // the chart shows the legend only, no current values.
    return chartCard(t("chart_mem"), hist, [
      { key: "mem_pct", label: t("memory"), color: CHART_COLORS.mem },
      { key: "swap_pct", label: t("swap"), color: CHART_COLORS.swap }
    ], fmtPct, { pct: true, fmtKey: "pct" });
  }
  function netChart(hist) {
    var max = 0;
    (hist.points || []).forEach(function (p) {
      [p.net_rx_mbps, p.net_tx_mbps].forEach(function (v) {
        if (v != null && v > max) max = v;
      });
    });
    return chartCard(t("chart_net"), hist, [
      { key: "net_rx_mbps", label: t("net_rx"), color: CHART_COLORS.rx },
      { key: "net_tx_mbps", label: t("net_tx"), color: CHART_COLORS.tx }
    ], bitsFmt(max), { fmtKey: "bits" });
  }
  function diskChart(hist) {
    // Merged 2026-11-30: Disk Usage and Disk I/O were two cards, now
    // one dual-axis chart — usage % (left axis, one line per mount)
    // and I/O read/write rates (right axis). Same bucket alignment
    // as the old per-mount merge: per-mount MIN(ts) inside a bucket
    // can differ by seconds, so merge by bucket key, not by exact
    // timestamp. Falls back to the worst-mount series when the host
    // has no per-mount history (older Agent); linesWithData drops
    // the I/O lines when the host reports no I/O, leaving a plain
    // single-axis usage chart (and vice versa).
    var mounts = (hist && hist.disk_mounts) || [];
    var bucketMs = (hist.bucket_sec || 120) * 1000;
    var byBucket = {};
    var order = [];
    var palette = ["#B08A4E", "#5879A8", "#4D8C83", "#8A6FA8", "#B66B7B", "#738B58"];
    function put(ts, key, val) {
      if (val == null) return;
      var b = Math.floor(new Date(ts).getTime() / bucketMs);
      if (!byBucket[b]) { byBucket[b] = { ts: ts }; order.push(b); }
      else if (ts < byBucket[b].ts) byBucket[b].ts = ts;
      byBucket[b][key] = val;
    }
    var lines = [];
    if (mounts.length) {
      mounts.forEach(function (dm, mi) {
        (dm.points || []).forEach(function (p) { put(p.ts, "disk_" + mi, p.pct); });
        lines.push({ key: "disk_" + mi, label: dm.mount, color: palette[mi % palette.length] });
      });
    } else {
      (hist.points || []).forEach(function (p) { put(p.ts, "disk_pct", p.disk_pct); });
      lines.push({ key: "disk_pct", label: t("disk"), color: CHART_COLORS.disk });
    }
    (hist.points || []).forEach(function (p) {
      put(p.ts, "disk_read_mbps", p.disk_read_mbps);
      put(p.ts, "disk_write_mbps", p.disk_write_mbps);
    });
    lines.push(
      { key: "disk_read_mbps", label: t("disk_read"), color: CHART_COLORS.read, axis: "right" },
      { key: "disk_write_mbps", label: t("disk_write"), color: CHART_COLORS.write, axis: "right" }
    );
    order.sort(function (a, b) { return a - b; });
    var merged = { points: order.map(function (b) { return byBucket[b]; }),
                   from: hist.from, to: hist.to };
    return chartCard(t("disk"), merged, lines, fmtPct, { pct: true, fmtKey: "pct", rightFmt: fmtMBps });
  }
  function loadChart(hist, isWin) {
    if (isWin) return "";
    return chartCard(t("chart_load"), hist, [
      { key: "load1", label: t("load1"), color: CHART_COLORS.load1 },
      { key: "load5", label: t("load5"), color: CHART_COLORS.load5 },
      { key: "load15", label: t("load15"), color: CHART_COLORS.load15 }
    ], function (v) { return fmtNum(v); }, { fmtKey: "num" });
  }
  function mountsTable(hist) {
    var mounts = (hist && hist.mounts) || [];
    if (!mounts.length) return '<p class="na">' + esc(t("na_disk_list")) + "</p>";
    return '<div class="table-wrap"><table><thead><tr><th>' + esc(t("mount")) + "</th><th class='num'>" + esc(t("total")) + "</th><th class='num'>" + esc(t("used")) + "</th><th class='num'>" + esc(t("available")) + "</th><th class='num'>" + esc(t("disk")) + "</th></tr></thead><tbody>" +
      mounts.map(function (m) {
        var avail = (m.total_gb != null && m.used_gb != null) ? m.total_gb - m.used_gb : null;
        return "<tr><td>" + esc(m.mount) + "</td><td class='num'>" + fmtNum(m.total_gb, " GB") + "</td><td class='num'>" + fmtNum(m.used_gb, " GB") + "</td><td class='num'>" + fmtNum(avail, " GB") + "</td><td class='num'>" + fmtPct(m.pct) + "</td></tr>";
      }).join("") + "</tbody></table></div>";
  }
  // Hover / touch tooltip: time + every line's value at the nearest
  // real point, with a vertical guide line. Display only — it never
  // invents values between points.
  function bindChartTips() {
    $all(".chart-wrap").forEach(function (wrap) {
      var data = wrap._chart;
      if (!data || !data.hist || !data.hist.points || !data.hist.points.length) return;
      var svg = wrap.querySelector("svg");
      var tip = wrap.querySelector(".chart-tip");
      var cross = wrap.querySelector(".chart-cross");
      if (!svg || !tip || !cross) return;
      if (svg._tipsBound) return;
      svg._tipsBound = true;
      var fmtVal = data.fmt || fmtNum;
      var vw = data.vw || CHART_W;
      var pl = data.pl || CHART_PL, pr = data.pr || CHART_PR;
      function showTip(clientX) {
        var rect = svg.getBoundingClientRect();
        var from = new Date(data.hist.from).getTime(), to = new Date(data.hist.to).getTime();
        var frac = Math.max(0, Math.min(1, ((clientX - rect.left) / rect.width * vw - pl) / (vw - pl - pr)));
        var target = from + frac * (to - from);
        var best = 0, bestD = Infinity;
        data.hist.points.forEach(function (p, i) {
          var dd = Math.abs(new Date(p.ts).getTime() - target);
          if (dd < bestD) { bestD = dd; best = i; }
        });
        var p = data.hist.points[best];
        var x = pl + (new Date(p.ts).getTime() - from) / (to - from) * (vw - pl - pr);
        cross.setAttribute("x1", x.toFixed(1));
        cross.setAttribute("x2", x.toFixed(1));
        cross.style.display = "";
        tip.innerHTML = "<b>" + esc(fmtTime(p.ts)) + "</b><br>" + data.lines.map(function (ln) {
          var v = p[ln.key];
          var f = ln.fmt || fmtVal;
          return esc(ln.label) + ": " + esc(v == null ? "—" : f(v));
        }).join("<br>");
        tip.style.display = "block";
        tip.style.left = Math.max(0, Math.min(rect.width - tip.offsetWidth, (clientX - rect.left) + 12)) + "px";
        tip.style.top = "8px";
      }
      svg.addEventListener("mousemove", function (e) { showTip(e.clientX); });
      svg.addEventListener("mouseleave", function () { tip.style.display = "none"; cross.style.display = "none"; });
      svg.addEventListener("touchmove", function (e) { if (e.touches[0]) showTip(e.touches[0].clientX); }, { passive: true });
    });
  }
  // Attach the backing data to each rendered chart (for the tooltip);
  // called once per render, after innerHTML is set.
  function wireChartTips(hist) {
    $all("#detail-body .chart-wrap").forEach(function (wrap, i) {
      var entry = CHART_LINES[i] || { lines: [], fmt: fmtNum, hist: hist };
      wrap._chart = { hist: entry.hist || hist, lines: entry.lines, fmt: entry.fmt, pl: entry.pl, pr: entry.pr };
    });
  }
  // Re-render each chart SVG with a viewBox matching its real pixel
  // size, so axis text is never stretched (see chartSVG). Runs
  // synchronously right after innerHTML (before paint, no flash) and
  // again on window resize (debounced). Replacing the <svg> drops its
  // tooltip listeners, so bindChartTips must run after this.
  var chartResizeBound = false;
  function fitCharts() {
    $all("#detail-body .chart-wrap").forEach(function (wrap, i) {
      var entry = CHART_LINES[i];
      if (!entry || !entry.hist) return;
      var svg = wrap.querySelector("svg");
      if (!svg) return;
      var w = Math.round(wrap.clientWidth);
      var h = Math.round(svg.getBoundingClientRect().height);
      if (!(w > 0) || !(h > 0)) return;
      if (wrap._chart) wrap._chart.vw = w;
      if (svg.getAttribute("viewBox") === "0 0 " + w + " " + h) return;
      var html = chartSVG(entry.hist, entry.lines, entry.fmt, !!entry.pct, w, h, { rightFmt: entry.rightFmt });
      if (!html) return;
      var tmp = document.createElement("div");
      tmp.innerHTML = html;
      if (tmp.firstChild) svg.parentNode.replaceChild(tmp.firstChild, svg);
      if (wrap._chart && chartSVG._geom) { wrap._chart.pl = chartSVG._geom.pl; wrap._chart.pr = chartSVG._geom.pr; }
    });
  }
  function bindChartResize() {
    if (chartResizeBound) return;
    chartResizeBound = true;
    var rt = null;
    window.addEventListener("resize", function () {
      clearTimeout(rt);
      rt = setTimeout(function () { fitCharts(); bindChartTips(); applyAllLegendStates(); }, 150);
    });
  }
  var CHART_LINES = []; // lines per rendered chart, in render order
  function updateDetail(d, row, hist) {
    var sig = (d.agent_id || "") + ":" + d.status + ":" + (row && row.batch_id || "") + ":" + detailTab + ":" + detailRange();
    if (sig !== detailSig) {
      detailSig = sig;
      renderDetail(d, row, hist);
    }
    // Same batch/tab/range: nothing on the detail page moves until a
    // new report batch arrives (then the signature changes and the
    // page rebuilds from real points).
  }
  function setMetric(card, field, value, status) {
    var v = card.querySelector('[data-field="' + field + '"]');
    if (v) {
      var inTable = v.closest && v.closest(".pctbar");
      // Table labels: integer %, updated at most once a second
      // (ss-style: digits change on refresh, never per frame).
      {
        var txt = inTable
          ? (value == null ? (status === "Offline" ? t("pill_offline") : "—") : fmtPct(value))
          : fmtPct(value);
        if (v.textContent !== txt) v.textContent = txt;
      }
    }
    var bar = card.querySelector('[data-bar="' + field + '"]');
    if (bar) {
      var w = Math.round(value == null ? 0 : Math.max(0, Math.min(100, value))) + "%";
      if (bar.style.width !== w) bar.style.width = w;
      var bc = barClass(value, status);
      if (bar._bc !== bc) {
        bar._bc = bc;
        var pc = bar.parentElement;
        pc.classList.remove("warn", "crit", "off");
        if (bc) pc.classList.add(bc);
      }
    }
  }
  // A host card holds all of its fields in one <article>, so the 1 s
  // tick updates every match inside it (each data-field occurs once).
  function hostRows(card) {
    return [card];
  }
  function setFieldAll(rows, field, text) {
    rows.forEach(function (r) {
      $all('[data-field="' + field + '"]', r).forEach(function (el) {
        if (el.textContent !== text) el.textContent = text;
      });
    });
  }
  function paintValues(card, vals, h) {
    var rows = hostRows(card);
    setMetric(card, "cpu", vals.cpu_pct, h.status);
    setMetric(card, "mem", vals.mem_pct, h.status);
    setMetric(card, "disk", vals.disk_pct, h.status);
    // Card color follows live CPU only (same口径 as stat counts)
    // on every 1 s tick: crossing 60% / 90% recolors at once.
    var ls = liveStatus(vals, h.status);
    if (card._liveStatus !== ls) {
      card._liveStatus = ls;
      var lcls = STATUS_CLASS[ls] || "offline";
      card.className = card.className.replace(/st-(normal|warning|critical|offline)/, "st-" + lcls);
      var b = card.querySelector(".hc-head .badge");
      if (b) b.outerHTML = statusBadge(ls);
    }
    // Bars + pct labels paint every display frame (10 fps); the
    // text fields below only change once a second -- at frame rate
    // the digits would flicker unreadably.
    setFieldAll(rows, "net", netText(vals.net_rx_mbps, vals.net_tx_mbps));
    setFieldAll(rows, "tnet", h.status === "Offline" ? "—" : netRateText(vals.net_rx_mbps, vals.net_tx_mbps));
    setFieldAll(rows, "tload", h.status === "Offline" || vals.load1 == null ? "—" : fmtNum(vals.load1));
    setFieldAll(rows, "tuptime", h.status === "Offline" ? "—" :
      fmtUptimeTable(vals.uptime_sec != null ? vals.uptime_sec : h.uptime_sec));
    // Load 1 / 5 / 15 move together; a missing one shows N/A, never 0.
    ["load1", "load5", "load15"].forEach(function (k) {
      setFieldAll(rows, k, fmtNum(vals[k]));
    });
    setFieldAll(rows, "uptime", fmtUptimeShort(vals.uptime_sec != null ? vals.uptime_sec : h.uptime_sec));
    // Last Seen (offline card footer only): absolute time.
    rows.forEach(function (r) {
      $all('[data-field="lastseen"]', r).forEach(function (ls) {
        ls.textContent = fmtTime(h.last_report_at);
      });
    });
    // Extra layer: Swap (with used/total when the total is known) and
    // disk I/O update on every 1 s tick; top process is per-batch.
    if (vals.swap_pct != null) {
      var sw = fmtPct(vals.swap_pct);
      if (h.swap_total_gb) sw += " · " + fmtNum(vals.swap_pct / 100 * h.swap_total_gb, " / ") + fmtNum(h.swap_total_gb, " GB");
      setFieldAll(rows, "swap", sw);
    }
    setFieldAll(rows, "diskio", diskIoText(vals.disk_read_mbps, vals.disk_write_mbps));
  }
  function gridCard(agentId) {
    var grid = $("#hosts-grid");
    return grid ? grid.querySelector('[data-id="' + agentId + '"]') : null;
  }
  /* ---------- detail ---------- */
  // Full detail load (entering the page, and the 10 s poll): detail
  // + overview rows first, then history only when the cached range
  // is missing or a new batch arrived. The poll used to re-fetch
  // history every 10 s even when nothing changed.
  function loadDetail() {
    var id = currentDetailId;
    var range = detailRange();
    Promise.all([api("/api/hosts/" + encodeURIComponent(id)), api("/api/hosts")])
      .then(function (res) {
        applyPollInterval(res[1].sample_interval_sec, loadDetail);
        var row = (res[1].hosts || []).filter(function (h) { return h.agent_id === id; })[0];
        detailData = res[0]; detailRow = row;
        var cached = detailHistCache[id + ":" + range];
        if (cached && row && cached.batch_id === row.batch_id) {
          updateDetail(res[0], row, cached.hist);
          return;
        }
        return api("/api/hosts/" + encodeURIComponent(id) + "/history?range=" + range)
          .then(function (hist) {
            detailHistCache[id + ":" + range] = { batch_id: row ? row.batch_id : "", hist: hist };
            if (Object.keys(detailHistCache).length > 24) detailHistCache = {};
            updateDetail(res[0], row, hist);
          });
      }).catch(function (e) {
        if (e.status === 401) { logout(); return; }
        if (e.status === 404) { go("#/overview"); return; }
        var c = $("#detail-body");
        if (c) c.innerHTML = '<div class="card empty">' + esc(e.message) + "</div>";
      });
  }
  // Range/tab click: only the history request. A cached range
  // re-renders at once; otherwise the old charts stay on screen
  // with a small loading cue on the clicked button, and the new
  // charts replace them when the data arrives — the page is never
  // blanked while waiting.
  function loadHistoryOnly() {
    var id = currentDetailId;
    var range = detailRange();
    var cached = detailHistCache[id + ":" + range];
    if (cached && detailData && detailRow && cached.batch_id === detailRow.batch_id) {
      updateDetail(detailData, detailRow, cached.hist);
      return;
    }
    if (!detailData) { loadDetail(); return; }
    var btn = document.querySelector('#detail-range button[data-range="' + range + '"]');
    if (btn) { btn.disabled = true; btn.textContent = range + " …"; }
    var rangeAtFetch = range;
    api("/api/hosts/" + encodeURIComponent(id) + "/history?range=" + range)
      .then(function (hist) {
        detailHistCache[id + ":" + rangeAtFetch] = { batch_id: detailRow ? detailRow.batch_id : "", hist: hist };
        if (Object.keys(detailHistCache).length > 24) detailHistCache = {};
        // A later click may already have moved on: still cache, but
        // only render when this response matches the current range.
        if (detailRange() === rangeAtFetch) updateDetail(detailData, detailRow, hist);
      }).catch(function (e) {
        if (e.status === 401) { logout(); return; }
        if (e.status === 404) { go("#/overview"); return; }
        if (btn) { btn.disabled = false; btn.textContent = rangeAtFetch; }
        toast(e.message);
      });
  }
  // Server Info (§4): one card, four groups, label above value,
  // collapsed by default, expand via the header. Values are the
  // Agent's real reported fields; anything unknown shows N/A, except
  // MHz which is hidden when unknown. Offline keeps last-known info
  // and does not grey the page.
  function serverInfoCard(d, row, hist) {
    var hi = d.host_info || {};
    var L = d.latest || {};
    var sysTime = (row && row.points && row.points.length)
      ? row.points[row.points.length - 1].ts : d.last_report_at;
    var diskTotal = 0;
    (hist.mounts || []).forEach(function (m) { if (m.total_gb) diskTotal += m.total_gb; });
    function field(label, value) {
      if (value == null || value === "") value = "N/A";
      return "<div><div class='k'>" + esc(label) + "</div><div class='v'>" + esc(value) + "</div></div>";
    }
    var groups =
      '<div class="si-group"><h3>' + esc(t("si_status")) + "</h3><div class='kv'>" +
      field(t("last_update"), fmtTime(d.last_report_at)) +
      field(t("system_time"), fmtTime(sysTime)) +
      field(t("hostname"), hi.hostname || null) +
      field(t("agent_version"), d.agent_version || null) +
      "</div></div>" +
      '<div class="si-group"><h3>' + esc(t("si_system")) + "</h3><div class='kv'>" +
      field(t("os_arch"), (d.os_distro || d.os || "") + (d.arch ? " / " + d.arch : "") || null) +
      field(t("uptime"), fmtUptime(L.uptime_sec)) +
      field(t("ip_address"), d.last_report_ip || null) +
      field(t("cpu_model"), hi.cpu_model || null) +
      "</div></div>" +
      '<div class="si-group"><h3>' + esc(t("si_cpu")) + "</h3>" +
      (hi.cpu_model ? "<div class='si-full'>" + esc(hi.cpu_model) + "</div>" : "") +
      "<div class='kv'>" +
      (hi.cpu_mhz ? field(t("cpu_mhz"), fmtNum(hi.cpu_mhz, " MHz")) : "") +
      field(t("cores"), hi.cpu_cores ? String(hi.cpu_cores) : null) +
      field(t("threads"), hi.cpu_threads ? String(hi.cpu_threads) : null) +
      "</div></div>" +
      '<div class="si-group"><h3>' + esc(t("si_resources")) + "</h3><div class='kv'>" +
      field(t("cpu_usage"), fmtPct(L.cpu_pct)) +
      field(t("load"), fmtNum(L.load1)) +
      field(t("mem_total"), hi.mem_total_gb ? fmtNum(hi.mem_total_gb, " GB") : null) +
      field(t("swap_total"), hi.swap_total_gb ? fmtNum(hi.swap_total_gb, " GB") : null) +
      field(t("disk_total"), diskTotal ? fmtNum(diskTotal, " GB") : null) +
      "</div></div>";
    return '<section class="card"><div class="si-head" id="si-head"><h2>' + esc(t("server_info")) +
      ' <span class="muted" style="font-weight:400;font-size:12px">' + esc(t("server_info_sub")) + "</span></h2>" +
      '<span class="si-chevron">' + (serverInfoCollapsed ? "▸" : "▾") + "</span></div>" +
      '<div id="si-body" style="' + (serverInfoCollapsed ? "display:none" : "") + '">' + groups +
      '<div class="row" style="margin-top:12px">' +
      '<button class="btn btn-secondary btn-sm" id="btn-restart">' + esc(t("restart_agent")) + "</button>" +
      '<button class="btn btn-tertiary" id="btn-logs">' + esc(t("view_logs")) + "</button>" +
      '<button class="btn btn-tertiary" id="btn-mute">' + esc(t("mute_alerts")) + "</button>" +
      '<button class="btn btn-secondary btn-sm" id="btn-reissue">' + esc(t("reissue_install")) + "</button>" +
      '<button class="btn btn-danger btn-sm" id="btn-delete-host">' + esc(t("delete_host")) + "</button>" +
      "</div></div></section>";
  }
  function detailTabsHTML() {
    return '<span class="selector" id="detail-tabs">' + DETAIL_TABS.map(function (tb) {
      return '<button data-tab="' + tb + '" class="' + (detailTab === tb ? "active" : "") + '">' + esc(t("tab_" + tb)) + "</button>";
    }).join("") + "</span>";
  }
  function detailRangeHTML() {
    return '<span class="selector" id="detail-range">' + RANGES.map(function (r) {
      return '<button data-range="' + r + '" class="' + (detailRange() === r ? "active" : "") + '">' + esc(r) + "</button>";
    }).join("") + "</span>";
  }
  function bindDetailTabs() {
    $all("#detail-tabs button").forEach(function (b) {
      b.addEventListener("click", function () {
        detailTab = b.getAttribute("data-tab");
        detailSig = ""; // rebuild with the same shared range
        loadHistoryOnly();
      });
    });
    $all("#detail-range button").forEach(function (b) {
      b.addEventListener("click", function () {
        detailRangeValue = b.getAttribute("data-range");
        detailSig = "";
        loadHistoryOnly();
      });
    });
    var head = $("#si-head");
    if (head) head.addEventListener("click", function () {
      serverInfoCollapsed = !serverInfoCollapsed;
      var body = $("#si-body"), ch = head.querySelector(".si-chevron");
      if (body) body.style.display = serverInfoCollapsed ? "none" : "";
      if (ch) ch.textContent = serverInfoCollapsed ? "▸" : "▾";
    });
  }
  function renderDetail(d, row, hist) {
    CHART_LINES = [];
    var L = d.latest || {};
    var hi = d.host_info || {};
    var isWin = (d.os || "").toLowerCase().indexOf("win") !== -1;
    $("#detail-name").textContent = d.name || d.agent_id;
    $("#detail-status").innerHTML = statusBadge(d.status);
    var sub = [d.last_report_ip, (d.os_distro || d.os || "") + (d.arch ? " · " + d.arch : ""),
               d.agent_version ? "Agent " + d.agent_version : ""].filter(function (x) { return x; });
    $("#detail-sub").textContent = sub.join("  ·  ");
    var charts = "";
    if (detailTab === "all") {
      // §17 fixed order: CPU, Memory+Swap (one chart), Network,
      // Disk (usage + I/O, one dual-axis chart), Load (Misc).
      charts = cpuChart(hist) + memSwapChart(hist, hi) +
        netChart(hist) + diskChart(hist) +
        loadChart(hist, isWin);
    } else if (detailTab === "cpu") {
      charts = cpuChart(hist);
    } else if (detailTab === "ram") {
      charts = memSwapChart(hist, hi);
    } else if (detailTab === "net") {
      charts = netChart(hist);
    } else if (detailTab === "disk") {
      charts = diskChart(hist) +
        '<section class="card"><h2>' + esc(t("mounts")) + "</h2>" + mountsTable(hist) + "</section>";
    } else if (detailTab === "misc") {
      charts = loadChart(hist, isWin) +
        '<section class="card"><h2>' + esc(t("sec_uptime")) + "</h2>" +
        '<div class="kv">' +
        "<div><div class='k'>" + esc(t("uptime")) + "</div><div class='v'>" + fmtUptime(L.uptime_sec) + "</div></div>" +
        "<div><div class='k'>" + esc(t("agent_version")) + "</div><div class='v'>" + esc(d.agent_version || "N/A") + "</div></div>" +
        "<div><div class='k'>" + esc(t("restart_count")) + "</div><div class='v'>" + (d.restart_count == null ? "N/A" : d.restart_count) + "</div></div>" +
        "<div><div class='k'>" + esc(t("spool")) + "</div><div class='v'>" + (d.spool_backlog == null ? "N/A" : d.spool_backlog) + "</div></div>" +
        "</div>" +
        '<p class="na" style="margin-top:8px">' + esc(t("na_events")) + "</p></section>";
    }
    var offlineNote = d.status === "Offline"
      ? '<p class="na">⚠ ' + esc(t("offline_note")) + " · " + esc(t("last_seen")) + ": " + fmtTime(d.last_report_at) + "</p>"
      : "";
    $("#detail-body").innerHTML = offlineNote + serverInfoCard(d, row, hist) +
      '<div class="tab-bar">' + detailTabsHTML() + "</div>" +
      '<div class="tab-bar">' + detailRangeHTML() + "</div>" +
      charts;
    bindDetailActions(d);
    bindDetailTabs();
    wireChartTips(hist);
    fitCharts();
    bindChartResize();
    bindChartTips();
    bindLegendToggles();
  }
  function bindDetailActions(d) {
    $("#btn-restart").addEventListener("click", function () { openConfirm(d); });
    $("#btn-logs").addEventListener("click", function () { toast(t("coming_soon")); });
    $("#btn-mute").addEventListener("click", function () { toast(t("mute_note")); });
    $("#btn-reissue").addEventListener("click", function () { openReissueModal(d.agent_id); });
    $("#btn-delete-host").addEventListener("click", function () { openDeleteModal(d.agent_id, d.name); });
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
        name: name, os: "Linux", arch: $("#add-arch", back).value,
        cpu_cores: 0, mem_total_gb: 0, metric_scope: "host"
      } }).then(function (data) {
        addState.result = data; addState.step = 2; renderAddStep(back);
        toast(t("host_added"));
      }).catch(function (e) { errEl.textContent = e.message; })
        .finally(function () { btn.disabled = false; });
    } else if (addState.step === 2) {
      addState.step = 3; renderAddStep(back);
    } else {
      back.remove();
      // The modal is opened from Settings now: finish on the overview
      // so the new host is visible. (From anywhere else, just reload.)
      if (currentView === "settings") { go("#/overview"); } else { loadOverview(); }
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
  // Settings page, three groups: servers / system / account.
  // Alert frequency, alert conditions, monitoring toggles and the
  // mail frequency now live in the backend (GET/PUT
  // /api/settings/system); the old localStorage copy is gone — a
  // browser that still has it simply ignores it.
  function renderSettingsHosts(hosts) {
    var box = $("#settings-host-list");
    if (!box) return;
    if (!hosts.length) {
      box.innerHTML = '<p class="na">' + esc(t("settings_servers_empty")) + "</p>";
      return;
    }
    box.innerHTML = hosts.map(function (h) {
      var spec = specText(h);
      return '<div class="host-row" data-id="' + esc(h.agent_id) + '">' +
        '<span class="hr-name">' + esc(h.name) + "</span>" +
        statusBadge(h.status) +
        (spec ? '<span class="hr-meta">' + spec + "</span>" : "") +
        (h.location ? '<span class="hr-meta">' + esc(h.location) + "</span>" : "") +
        '<span class="hr-spacer"></span>' +
        '<span class="hr-actions">' +
        '<button class="btn btn-secondary btn-xs" data-act="rename">' + esc(t("rename")) + "</button>" +
        '<button class="btn btn-secondary btn-xs" data-act="reissue">' + esc(t("reissue_install")) + "</button>" +
        '<button class="btn btn-danger btn-xs" data-act="delete">' + esc(t("delete_host")) + "</button>" +
        "</span></div>";
    }).join("");
    $all(".host-row", box).forEach(function (row) {
      var id = row.getAttribute("data-id");
      var nameEl = row.querySelector(".hr-name");
      $all("[data-act]", row).forEach(function (btn) {
        btn.addEventListener("click", function () {
          var act = btn.getAttribute("data-act");
          if (act === "rename") {
            var hh = hosts.filter(function (x) { return x.agent_id === id; })[0];
            openRenameModal(id, nameEl ? nameEl.textContent : "", hh ? (hh.location || "") : "");
          }
          else if (act === "reissue") openReissueModal(id);
          else openDeleteModal(id, nameEl ? nameEl.textContent : "");
        });
      });
    });
  }
  function fillSystemSettings(s) {
    $("#set-mail-freq").value = s.mail_freq_min;
    $("#set-debounce").value = s.alert_debounce_min;
    $("#set-dedup").value = s.alert_dedup_min;
    $("#set-rate-min").value = s.alert_rate_per_min;
    $("#set-rate-hour").value = s.alert_rate_per_hour;
    $("#set-cpu-warn").value = s.alert_cpu_warn;
    $("#set-cpu-crit").value = s.alert_cpu_crit;
    $("#set-mem-warn").value = s.alert_mem_warn;
    $("#set-mem-crit").value = s.alert_mem_crit;
    $("#set-disk-warn").value = s.alert_disk_warn;
    $("#set-disk-crit").value = s.alert_disk_crit;
    $("#mon-cpu").checked = !!s.monitor_cpu;
    $("#mon-mem").checked = !!s.monitor_mem;
    $("#mon-disk").checked = !!s.monitor_disk;
    $("#mon-net").checked = !!s.monitor_net;
    $("#mon-load").checked = !!s.monitor_load;
    var on = !!s.public_enabled;
    $("#public-toggle").checked = on;
    $("#public-link-wrap").style.display = on && s.public_url ? "" : "none";
    $("#public-off-hint").style.display = on ? "none" : "";
    if (s.public_url) $("#public-link").textContent = s.public_url;
  }
  function renderSettings() {
    var sd = $("#btn-show-deleted-settings");
    if (sd) sd.textContent = t(showDeleted ? "hide_deleted" : "show_deleted");
    api("/api/hosts").then(function (data) {
      renderSettingsHosts(data.hosts || []);
    }).catch(function () { /* list stays empty */ });
    api("/api/settings/system").then(fillSystemSettings).catch(function () { /* keep defaults */ });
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
      // System settings are admin-only to write: non-admins still see
      // the current values, but the controls are greyed out (the
      // backend also rejects their PUT with 403).
      if (me.role !== "admin") {
        $all("#view-settings [data-admin-only] input, #view-settings [data-admin-only] select, #view-settings [data-admin-only] button").forEach(function (el) { el.disabled = true; });
        var note = $("#sys-admin-note");
        if (note) note.style.display = "";
        $("#set-sample").disabled = true;
        $("#set-report").disabled = true;
        var submit = $("#form-intervals button[type='submit']");
        if (submit) submit.disabled = true;
        var inote = $("#intervals-note");
        if (inote) inote.style.display = "";
      }
    }).catch(function () { /* keep topbar email */ });
  }
  /* Rename: small modal with one input; 1-64 chars, enforced by the
     backend too. */
  function openRenameModal(agentId, name, location) {
    var back = document.createElement("div");
    back.className = "modal-backdrop";
    back.innerHTML = '<div class="modal" role="dialog"><h2>' + esc(t("rename_title")) + "</h2>" +
      '<div class="field"><label>' + esc(t("rename_name")) + '</label><input id="rn-name" maxlength="64" value="' + esc(name) + '"></div>' +
      '<div class="field"><label>' + esc(t("location_label")) + '</label><input id="rn-location" maxlength="64" value="' + esc(location || "") + '"></div>' +
      '<div class="err" id="rn-err"></div>' +
      '<div class="modal-actions"><button class="btn btn-secondary" id="rn-cancel">' + esc(t("cancel")) + '</button>' +
      '<button class="btn btn-primary" id="rn-ok">' + esc(t("save")) + "</button></div></div>";
    document.body.appendChild(back);
    function close() { back.remove(); }
    $("#rn-cancel", back).addEventListener("click", close);
    back.addEventListener("click", function (e) { if (e.target === back) close(); });
    $("#rn-ok", back).addEventListener("click", function () {
      var btn = $("#rn-ok", back); btn.disabled = true;
      var v = $("#rn-name", back).value.trim();
      api("/api/hosts/" + encodeURIComponent(agentId), { method: "PUT", body: { name: v, location: $("#rn-location", back).value.trim() } })
        .then(function () { close(); toast(t("rename_ok")); renderSettings(); })
        .catch(function (e) { btn.disabled = false; $("#rn-err", back).textContent = e.message; });
    });
  }
  function putSystem(body) {
    return api("/api/settings/system", { method: "PUT", body: body });
  }
  function bindSettings() {
    // Add-server lives here now (moved off the overview header): the
    // same 3-step modal, opened from Settings.
    $("#btn-add-server-settings").addEventListener("click", openAddModal);
    // The show-deleted switch lives here too: flip the flag and jump
    // to the overview so the user sees the result right away.
    $("#btn-show-deleted-settings").addEventListener("click", function () {
      showDeleted = !showDeleted;
      $("#btn-show-deleted-settings").textContent = t(showDeleted ? "hide_deleted" : "show_deleted");
      go("#/overview");
    });
    $all("#lang-sel button").forEach(function (b) {
      b.addEventListener("click", function () {
        window.I18N.setLang(b.getAttribute("data-lang"));
        renderSettings();
      });
    });
    // Public status page: toggle, copy link, regenerate.
    $("#public-toggle").addEventListener("change", function () {
      putSystem({ public_enabled: $("#public-toggle").checked })
        .then(function (s) { fillSystemSettings(s); toast(t("saved")); })
        .catch(function (e) { toast(e.message); renderSettings(); });
    });
    $("#btn-copy-public").addEventListener("click", function () {
      copyText($("#public-link").textContent).then(function () { toast(t("copied")); })
        .catch(function () { toast(t("copy_failed")); });
    });
    $("#btn-regen-public").addEventListener("click", function () {
      api("/api/settings/system/public/regenerate", { method: "POST", body: {} })
        .then(function (s) { fillSystemSettings(s); toast(t("saved")); })
        .catch(function (e) { toast(e.message); });
    });
    // Notification mail + alert frequency (backend-stored now).
    $("#form-alerts").addEventListener("submit", function (ev) {
      ev.preventDefault();
      putSystem({
        mail_freq_min: Number($("#set-mail-freq").value) || 30,
        alert_debounce_min: Number($("#set-debounce").value) || 0,
        alert_dedup_min: Number($("#set-dedup").value) || 0,
        alert_rate_per_min: Number($("#set-rate-min").value) || 10,
        alert_rate_per_hour: Number($("#set-rate-hour").value) || 100
      }).then(function (s) { fillSystemSettings(s); toast(t("saved")); })
        .catch(function (e) { toast(e.message); });
    });
    // Alert conditions (config storage only; no evaluation engine yet).
    $("#form-alert-conditions").addEventListener("submit", function (ev) {
      ev.preventDefault();
      putSystem({
        alert_cpu_warn: Number($("#set-cpu-warn").value),
        alert_cpu_crit: Number($("#set-cpu-crit").value),
        alert_mem_warn: Number($("#set-mem-warn").value),
        alert_mem_crit: Number($("#set-mem-crit").value),
        alert_disk_warn: Number($("#set-disk-warn").value),
        alert_disk_crit: Number($("#set-disk-crit").value)
      }).then(function (s) { fillSystemSettings(s); toast(t("saved")); })
        .catch(function (e) { toast(e.message); });
    });
    // Monitoring content (config storage only; Agent toggles not yet).
    $("#form-monitor").addEventListener("submit", function (ev) {
      ev.preventDefault();
      putSystem({
        monitor_cpu: $("#mon-cpu").checked,
        monitor_mem: $("#mon-mem").checked,
        monitor_disk: $("#mon-disk").checked,
        monitor_net: $("#mon-net").checked,
        monitor_load: $("#mon-load").checked
      }).then(function (s) { fillSystemSettings(s); toast(t("saved")); })
        .catch(function (e) { toast(e.message); });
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
    // Account: change password.
    $("#form-change-password").addEventListener("submit", function (ev) {
      ev.preventDefault();
      var errEl = $("#pw-err"); errEl.textContent = "";
      var cur = $("#set-pw-current").value;
      var nw = $("#set-pw-new").value;
      if (nw !== $("#set-pw-confirm").value) { errEl.textContent = t("password_mismatch"); return; }
      api("/api/auth/change-password", { method: "POST", body: {
        current_password: cur, new_password: nw
      } }).then(function () {
        $("#set-pw-current").value = ""; $("#set-pw-new").value = ""; $("#set-pw-confirm").value = "";
        toast(t("password_changed"));
      }).catch(function (e) { errEl.textContent = e.message; });
    });
    // Account: change email (code goes to the NEW address).
    var emailCd = 0, emailCdTimer = null;
    function tickChangeCodeBtn() {
      var b = $("#btn-send-change-code");
      if (emailCd <= 0) { b.disabled = false; b.textContent = t("send_code"); return; }
      b.disabled = true; b.textContent = t("send_code_wait").replace("{n}", emailCd);
      emailCd -= 1;
      emailCdTimer = setTimeout(tickChangeCodeBtn, 1000);
    }
    $("#btn-send-change-code").addEventListener("click", function () {
      var email = $("#set-email-new").value.trim();
      if (!email) { $("#email-err").textContent = t("new_email"); return; }
      $("#email-err").textContent = "";
      api("/api/auth/send-code", { method: "POST", body: { email: email, purpose: "change-email" } })
        .then(function () { toast(t("code_sent")); emailCd = 60; tickChangeCodeBtn(); })
        .catch(function (e) { $("#email-err").textContent = e.message; });
    });
    $("#form-change-email").addEventListener("submit", function (ev) {
      ev.preventDefault();
      var errEl = $("#email-err"); errEl.textContent = "";
      api("/api/auth/change-email", { method: "POST", body: {
        new_email: $("#set-email-new").value.trim(),
        code: $("#set-email-code").value.trim()
      } }).then(function (me) {
        $("#me-email").textContent = me.email || "";
        $("#set-account").textContent = (me.email || "") + " · " + t("role") + ": " + (me.role || "");
        $("#set-email-new").value = ""; $("#set-email-code").value = "";
        toast(t("email_changed"));
      }).catch(function (e) { errEl.textContent = e.message; });
    });
    if (emailCdTimer) clearTimeout(emailCdTimer);
  }

  /* ---------- init ---------- */
  function init() {
    window.I18N.applyI18n();
    bindAuth();
    bindSettings();
    $("#btn-back").addEventListener("click", function () { go("#/overview"); });
    $("#brand").addEventListener("click", function () { go("#/overview"); });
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

