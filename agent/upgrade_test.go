package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestCompareVersions(t *testing.T) {
	cases := []struct{ a, b string; want int }{
		{"0.1.0", "0.1.0", 0},
		{"v0.1.0", "0.1.0", 0},
		{"0.1.0", "0.2.0", -1},
		{"0.2.0", "0.1.0", 1},
		{"0.1.0", "0.1.1", -1},
		{"0.10.0", "0.9.0", 1},
		{"1.0", "1.0.0", 0},
		{"0.0.1", "0.1.0", -1},
		{"", "0.0.1", -1},
	}
	for _, c := range cases {
		if got := compareVersions(c.a, c.b); got != c.want {
			t.Fatalf("compareVersions(%q, %q) = %d, want %d", c.a, c.b, got, c.want)
		}
	}
}

func TestDownloadURLMatchesInstallScripts(t *testing.T) {
	// Same repo + shape as install.sh / install.ps1 / release-agent.sh:
	// releases/download/v<version>/argus-agent-<os>-<arch>[.exe].
	url, err := downloadURL("0.2.0")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(url, "https://github.com/Tao314/argus/releases/download/v0.2.0/argus-agent-") {
		t.Fatalf("unexpected download URL: %s", url)
	}
	// "v" prefix on the input version is tolerated, never doubled.
	url2, err := downloadURL("v0.2.0")
	if err != nil {
		t.Fatal(err)
	}
	if url != url2 {
		t.Fatalf("v-prefixed version changed the URL: %s vs %s", url, url2)
	}
	asset, err := upgradeAssetName()
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasSuffix(url, asset) {
		t.Fatalf("URL %s does not end with asset %s", url, asset)
	}
}

func TestVerifySHA256(t *testing.T) {
	dir := t.TempDir()
	file := filepath.Join(dir, "bin")
	if err := os.WriteFile(file, []byte("fake-binary"), 0755); err != nil {
		t.Fatal(err)
	}
	// Correct checksum (sha256 of "fake-binary").
	sha := filepath.Join(dir, "bin.sha256")
	if err := os.WriteFile(sha, []byte("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  bin\n"), 0644); err != nil {
		t.Fatal(err)
	}
	// Deliberately wrong on purpose: the well-known empty-string hash
	// must NOT match "fake-binary".
	if err := verifySHA256(file, sha); err == nil {
		t.Fatal("wrong checksum was accepted")
	}
	// A correct checksum is accepted (known pair: sha256("abc") =
	// ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad).
	good := filepath.Join(dir, "bin2.sha256")
	abc := filepath.Join(dir, "abc")
	if err := os.WriteFile(abc, []byte("abc"), 0644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(good, []byte("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  abc\n"), 0644); err != nil {
		t.Fatal(err)
	}
	if err := verifySHA256(abc, good); err != nil {
		t.Fatalf("correct checksum rejected: %v", err)
	}
}

func TestShouldRollback(t *testing.T) {
	now := time.Now()
	upgraded := State{
		UpgradeAt:           now.Add(-10 * time.Minute),
		UpgradeFromVersion:  "0.0.9",
		ConsecutiveFailures: 3,
		LastReportAt:        now.Add(-30 * time.Minute),
	}
	if !shouldRollback(upgraded, true, now) {
		t.Fatal("3 consecutive failures after an upgrade should roll back")
	}
	// No .bak, no rollback.
	if shouldRollback(upgraded, false, now) {
		t.Fatal("rolled back without a backup binary")
	}
	// Healthy install (no upgrade recorded) never rolls back.
	healthy := State{ConsecutiveFailures: 5, LastReportAt: now}
	if shouldRollback(healthy, true, now) {
		t.Fatal("healthy install rolled back")
	}
	// Upgraded 10 minutes ago, no successful report since: the 5-minute
	// rule fires even without 3 failures (e.g. process kept restarting).
	noReport := State{
		UpgradeAt:          now.Add(-10 * time.Minute),
		UpgradeFromVersion: "0.0.9",
		LastReportAt:       now.Add(-30 * time.Minute),
	}
	if !shouldRollback(noReport, true, now) {
		t.Fatal("no successful report within 5 minutes after upgrade should roll back")
	}
	// Upgraded 2 minutes ago, no report yet: too early to judge.
	fresh := State{
		UpgradeAt:          now.Add(-2 * time.Minute),
		UpgradeFromVersion: "0.0.9",
		LastReportAt:       now.Add(-30 * time.Minute),
	}
	if shouldRollback(fresh, true, now) {
		t.Fatal("rolled back only 2 minutes after upgrade")
	}
	// New version reporting fine: no rollback.
	working := State{
		UpgradeAt:          now.Add(-10 * time.Minute),
		UpgradeFromVersion: "0.0.9",
		LastReportAt:       now,
	}
	if shouldRollback(working, true, now) {
		t.Fatal("working upgrade rolled back")
	}
}
