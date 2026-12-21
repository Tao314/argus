package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"testing"
	"time"
)

func TestValidIntervals(t *testing.T) {
	for _, tc := range []struct {
		s, r int
		want bool
	}{
		{5, 60, true}, {2, 30, true}, {60, 300, true}, {7, 70, true},
		{1, 60, false}, {61, 60, false}, {5, 29, false}, {5, 301, false},
		{7, 50, false}, {0, 0, false}, {5, 0, false},
	} {
		if got := validIntervals(tc.s, tc.r); got != tc.want {
			t.Fatalf("validIntervals(%d,%d) = %v, want %v", tc.s, tc.r, got, tc.want)
		}
	}
}

func TestSaveConfigRoundTrip(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.json")
	cfg := defaultConfig()
	cfg.CentreURL = "https://example.invalid"
	cfg.AgentID = "agt_x"
	cfg.Token = "tok"
	cfg.SampleIntervalSec = 2
	cfg.ReportIntervalSec = 30
	if err := saveConfig(path, cfg); err != nil {
		t.Fatal(err)
	}
	back, err := loadConfig(path)
	if err != nil {
		t.Fatal(err)
	}
	if back.SampleIntervalSec != 2 || back.ReportIntervalSec != 30 ||
		back.Token != "tok" || back.AgentID != "agt_x" {
		t.Fatalf("round trip mismatch: %+v", back)
	}
	// saveToken must not clobber the intervals.
	if err := saveToken(path, "tok2"); err != nil {
		t.Fatal(err)
	}
	back, _ = loadConfig(path)
	if back.Token != "tok2" || back.SampleIntervalSec != 2 || back.ReportIntervalSec != 30 {
		t.Fatalf("saveToken clobbered intervals: %+v", back)
	}
}

func TestCollectorDoesNotCrash(t *testing.T) {
	c := newCollector()
	sample, failed, procs := c.sample()
	if sample.TS.IsZero() {
		t.Fatal("sample has no timestamp")
	}
	// On Linux the core collectors must work; failed modules (if any)
	// must be a small named subset, never a crash.
	for _, f := range failed {
		if f == "" {
			t.Fatalf("empty failed module name: %v", failed)
		}
	}
	if sample.CPU != nil && (*sample.CPU < 0 || *sample.CPU > 100) {
		t.Fatalf("cpu out of range: %v", *sample.CPU)
	}
	if sample.Mem != nil && (*sample.Mem < 0 || *sample.Mem > 100) {
		t.Fatalf("mem out of range: %v", *sample.Mem)
	}
	if len(procs) > 10 {
		t.Fatalf("too many processes: %d", len(procs))
	}
	// Second sample exercises the rate collectors (net/disk deltas).
	sample2, _, _ := c.sample()
	_ = sample2
}

func TestReportPayloadMatchesServerSchema(t *testing.T) {
	b := reportBatch{
		BatchID: newBatchID(), AgentVersion: "0.1.0", RestartCount: 1,
		Points:    []metricSample{{TS: time.Now().UTC(), Disks: []diskSample{}}},
		Processes: []processSample{{PID: 1, Name: "init", CPU: 0.1, MemMB: 2}},
	}
	data, err := json.Marshal(b)
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(data, &decoded); err != nil {
		t.Fatal(err)
	}
	for _, key := range []string{"batch_id", "agent_version", "restart_count", "spool_backlog", "points", "processes"} {
		if _, ok := decoded[key]; !ok {
			t.Fatalf("missing field %s in payload", key)
		}
	}
	pts := decoded["points"].([]any)
	point := pts[0].(map[string]any)
	if _, ok := point["ts"]; !ok {
		t.Fatal("point missing ts")
	}
	if _, err := time.Parse(time.RFC3339, point["ts"].(string)); err != nil {
		t.Fatalf("ts is not RFC3339: %v", err)
	}
	if b.BatchID == "" {
		t.Fatal("empty batch_id")
	}
}

func TestSpoolRoundTripAndPrune(t *testing.T) {
	dir := t.TempDir()
	sp, err := openSpool(dir)
	if err != nil {
		t.Fatal(err)
	}
	b := reportBatch{BatchID: newBatchID(), Points: []metricSample{{TS: time.Now().UTC(), Disks: []diskSample{}}}}
	if err := sp.save(b); err != nil {
		t.Fatal(err)
	}
	if sp.count() != 1 {
		t.Fatalf("count = %d, want 1", sp.count())
	}
	listed := sp.list()
	if len(listed) != 1 || listed[0].BatchID != b.BatchID {
		t.Fatalf("list mismatch: %+v", listed)
	}
	// Old file must be pruned, new one kept.
	old := filepath.Join(dir, "b_1_old.json")
	if err := os.WriteFile(old, []byte(`{"batch_id":"b_1_old","points":[]}`), 0600); err != nil {
		t.Fatal(err)
	}
	oldTime := time.Now().Add(-3 * time.Hour)
	if err := os.Chtimes(old, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}
	sp.prune(2 * time.Hour)
	if sp.count() != 1 {
		t.Fatalf("after prune count = %d, want 1", sp.count())
	}
	sp.remove(b.BatchID)
	if sp.count() != 0 {
		t.Fatal("remove did not clear spool")
	}
}

func TestReportActionDeleteParsing(t *testing.T) {
	for _, tc := range []struct {
		body string
		want string
	}{
		{`{"accepted":true,"action":"none"}`, "none"},
		{`{"accepted":false,"action":"delete"}`, "delete"},
		{`{"accepted":true}`, ""}, // older centre: no action field
	} {
		var r reportResponse
		if err := json.Unmarshal([]byte(tc.body), &r); err != nil {
			t.Fatal(err)
		}
		if r.Action != tc.want {
			t.Fatalf("body %s: action = %q, want %q", tc.body, r.Action, tc.want)
		}
	}
}

func TestSelfDeleteRemovesFiles(t *testing.T) {
	if runtime.GOOS != "linux" {
		t.Skip("Linux self-delete paths only; Windows uses an uninstall script")
	}
	dir := t.TempDir()
	cfgPath := filepath.Join(dir, "config.json")
	binPath := filepath.Join(dir, "argus-agent")
	spoolDir := filepath.Join(dir, "spool")
	stateFile := filepath.Join(dir, "state.json")
	for _, p := range []string{cfgPath, binPath, stateFile} {
		if err := os.WriteFile(p, []byte("x"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.MkdirAll(spoolDir, 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(spoolDir, "b_1.json"), []byte("{}"), 0600); err != nil {
		t.Fatal(err)
	}
	cfg := Config{SpoolDir: spoolDir, StateFile: stateFile}
	if err := selfDelete(cfg, cfgPath, binPath); err != nil {
		t.Fatalf("selfDelete: %v", err)
	}
	for _, p := range []string{cfgPath, binPath, spoolDir, stateFile} {
		if _, err := os.Stat(p); !os.IsNotExist(err) {
			t.Fatalf("%s still exists after self-delete", p)
		}
	}
}

func TestConfigLoadAndEnvOverride(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.json")
	cfg, err := loadConfig(path)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.SampleIntervalSec != 10 || cfg.ReportIntervalSec != 120 {
		t.Fatalf("defaults wrong: %+v", cfg)
	}
	if cfg.CentreURL != "" {
		t.Fatalf("centre must have no hard-coded default, got %q", cfg.CentreURL)
	}
	if err := os.WriteFile(path, []byte(`{"centre_url":"https://example.invalid","agent_id":"agt_x","token":"tok"}`), 0600); err != nil {
		t.Fatal(err)
	}
	cfg, err = loadConfig(path)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.CentreURL != "https://example.invalid" || cfg.AgentID != "agt_x" {
		t.Fatalf("config not loaded: %+v", cfg)
	}
	if err := saveToken(path, "tok2"); err != nil {
		t.Fatal(err)
	}
	cfg, _ = loadConfig(path)
	if cfg.Token != "tok2" || cfg.AgentID != "agt_x" {
		t.Fatalf("saveToken clobbered config: %+v", cfg)
	}
}

func TestIsExcludedDiskMount(t *testing.T) {
	// /snap 挂载常年 100%（Ubuntu snap 只读镜像），squashfs 同理；
	// 真实磁盘不受影响。
	cases := []struct {
		mount, fstype string
		excluded      bool
	}{
		{"/snap", "squashfs", true},
		{"/snap/core20/1234", "squashfs", true},
		{"/snap/snapd/999", "squashfs", true},
		{"/other", "squashfs", true},
		{"/", "ext4", false},
		{"/data", "xfs", false},
		{"/snapshot", "ext4", false},
		{"C:\\", "NTFS", false},
	}
	for _, c := range cases {
		if got := isExcludedDiskMount(c.mount, c.fstype); got != c.excluded {
			t.Errorf("isExcludedDiskMount(%q, %q) = %v, want %v", c.mount, c.fstype, got, c.excluded)
		}
	}
}

// Counter reset / interface removal must void that interval's rate,
// never underflow uint64 into a ~1e13 Mbps spike (s-cc2 2026-12-21).
func TestCounterRateMbps(t *testing.T) {
	// No baseline (first sample after Agent start): absent, even
	// though the cumulative counter is huge.
	if v := counterRateMbps(1<<40, 0, false, 10); v != nil {
		t.Fatalf("no-baseline rate = %v, want nil", *v)
	}
	// Normal delta: 12.5 MB in 10s = 10 Mbps.
	if v := counterRateMbps(12_500_000, 0, true, 10); v == nil || *v != 10 {
		t.Fatalf("normal rate = %v, want 10", v)
	}
	// Counter went down (veth removed / reset): absent, not wrapped.
	if v := counterRateMbps(1_000, 1<<40, true, 10); v != nil {
		t.Fatalf("reset rate = %v, want nil", *v)
	}
	// Idle counter: a real 0 is reported as 0.
	if v := counterRateMbps(5_000, 5_000, true, 10); v == nil || *v != 0 {
		t.Fatalf("idle rate = %v, want 0", v)
	}
	// Baseline legitimately 0 still works (old "last != 0" check
	// would have skipped or misjudged this).
	if v := counterRateMbps(0, 0, true, 10); v == nil || *v != 0 {
		t.Fatalf("zero-baseline rate = %v, want 0", v)
	}
}
