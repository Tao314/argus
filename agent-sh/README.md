# Argus Agent (sh)

Lightweight Linux client: POSIX sh (BusyBox ash compatible), no
resident process, no binary. Two cron entries offset by 30 seconds
run it; each run collects one point, reports it, and exits.

Install from the centre's add-host page (one-time token per host):

```sh
curl -fsSL <centre>/install-sh.sh | sh -s -- --centre <centre> <agent-id> <token>
```

- Collects CPU (total/user/system/steal/iowait), memory/swap, load
  1/5/15, network rx/tx (default-route interface only), disk usage
  per mount (snap/pseudo filesystems excluded) and disk I/O (whole
  disks only), uptime, and static host info. No Top processes.
- Counter decrease (reset/wrap/reboot) makes that rate null for one
  point; the baseline updates and the next point recovers.
- Failed reports spool to disk (bounded, ~2h) and flush on later runs.
- Auto-update: the report response carries the centre's script
  version + SHA-256; a newer script is downloaded from
  `<centre>/agent.sh`, verified, syntax-checked and atomically
  swapped in with a `.bak` kept for rollback. Versions only move up.
- Config is a `KEY=VALUE` file (mode 600): `centre_url`, `agent_id`,
  `token`, `state_dir`, `spool_dir`. Path via `$ARGUS_AGENT_CONFIG`
  or `/etc/argus-agent/config`.
