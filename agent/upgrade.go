// Auto-upgrade: when the centre answers a report with a DesiredVersion
// newer than this binary, the Agent downloads the matching release
// binary, SHA-256 verifies it, swaps it in and exits — systemd
// (Restart=always, set by install.sh) brings the new version up.
// A bad upgrade rolls back: after 3 consecutive failed reports the
// Agent exits, and on the next start it restores the .bak binary and
// reports upgrade_failed once, so that version is never retried.
package main

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"time"
)

// releaseBase is the same repo + URL shape as install.sh, install.ps1
// and release-agent.sh: github.com/Tao314/argus/releases/download.
// The centre never sends a download URL; the Agent builds it from the
// desired version, so a compromised centre cannot redirect downloads.
const releaseBase = "https://github.com/Tao314/argus/releases/download"

func parseVersion(s string) []int {
	s = strings.TrimSpace(strings.TrimPrefix(s, "v"))
	parts := strings.Split(s, ".")
	out := make([]int, len(parts))
	for i, p := range parts {
		n, _ := strconv.Atoi(p)
		out[i] = n
	}
	return out
}

// compareVersions compares semantic versions ("v" prefix optional,
// missing parts count as 0): -1 if a < b, 0 if equal, +1 if a > b.
func compareVersions(a, b string) int {
	pa, pb := parseVersion(a), parseVersion(b)
	for i := 0; i < len(pa) || i < len(pb); i++ {
		var va, vb int
		if i < len(pa) {
			va = pa[i]
		}
		if i < len(pb) {
			vb = pb[i]
		}
		if va < vb {
			return -1
		}
		if va > vb {
			return 1
		}
	}
	return 0
}

// upgradeAssetName is the release asset for this platform, identical to
// the names release-agent.sh builds and install.sh / install.ps1 fetch.
func upgradeAssetName() (string, error) {
	switch runtime.GOOS + "/" + runtime.GOARCH {
	case "linux/amd64":
		return "argus-agent-linux-amd64", nil
	case "linux/arm64":
		return "argus-agent-linux-arm64", nil
	case "windows/amd64":
		return "argus-agent-windows-amd64.exe", nil
	case "darwin/amd64":
		return "argus-agent-darwin-amd64", nil
	case "darwin/arm64":
		return "argus-agent-darwin-arm64", nil
	}
	return "", fmt.Errorf("no release binary for %s/%s", runtime.GOOS, runtime.GOARCH)
}

func downloadURL(version string) (string, error) {
	asset, err := upgradeAssetName()
	if err != nil {
		return "", err
	}
	version = strings.TrimPrefix(strings.TrimSpace(version), "v")
	return fmt.Sprintf("%s/v%s/%s", releaseBase, version, asset), nil
}

func downloadFile(url, dest string) error {
	client := &http.Client{Timeout: 60 * time.Second}
	resp, err := client.Get(url)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("download %s: HTTP %d", url, resp.StatusCode)
	}
	f, err := os.Create(dest)
	if err != nil {
		return err
	}
	defer f.Close()
	if _, err := io.Copy(f, resp.Body); err != nil {
		return err
	}
	return f.Close()
}

// verifySHA256 checks file against a "<hash>  <name>" checksum file.
func verifySHA256(file, shaFile string) error {
	raw, err := os.ReadFile(shaFile)
	if err != nil {
		return err
	}
	want := strings.Fields(string(raw))
	if len(want) == 0 {
		return fmt.Errorf("empty checksum file %s", shaFile)
	}
	f, err := os.Open(file)
	if err != nil {
		return err
	}
	defer f.Close()
	sum := sha256.New()
	if _, err := io.Copy(sum, f); err != nil {
		return err
	}
	if got := hex.EncodeToString(sum.Sum(nil)); got != want[0] {
		return fmt.Errorf("SHA-256 mismatch: got %s, want %s", got, want[0])
	}
	return nil
}

// replaceBinary atomically swaps newPath over binPath. Linux allows
// renaming over a running binary; Windows does not, so there the live
// binary is moved aside first and restored if the swap fails.
func replaceBinary(newPath, binPath string) error {
	if runtime.GOOS == "windows" {
		old := binPath + ".old"
		if err := os.Rename(binPath, old); err != nil {
			return err
		}
		if err := os.Rename(newPath, binPath); err != nil {
			_ = os.Rename(old, binPath)
			return err
		}
		_ = os.Remove(old)
		return nil
	}
	return os.Rename(newPath, binPath)
}

func containsVersion(list []string, v string) bool {
	for _, item := range list {
		if item == v {
			return true
		}
	}
	return false
}

// shouldRollback decides, at startup, whether the current binary is a
// bad upgrade that must be rolled back to the .bak. Gated on UpgradeAt
// so a long-running healthy install never rolls back: only a binary
// installed by an upgrade, with 3 consecutive failed reports, or with
// no successful report in the 5 minutes since the upgrade.
func shouldRollback(st State, bakExists bool, now time.Time) bool {
	if !bakExists || st.UpgradeAt.IsZero() || st.UpgradeFromVersion == "" ||
		st.UpgradeFromVersion == version {
		return false
	}
	noSuccessSinceUpgrade := st.LastReportAt.IsZero() || st.LastReportAt.Before(st.UpgradeAt)
	return st.ConsecutiveFailures >= 3 ||
		(now.Sub(st.UpgradeAt) > 5*time.Minute && noSuccessSinceUpgrade)
}

// maybeRollback restores the pre-upgrade binary and exits so the service
// manager restarts the old version. It records the failed version (never
// retried automatically) and a pending upgrade_failed event that the old
// binary reports once it is back online.
func maybeRollback(st *State, statePath string) {
	bin, err := os.Executable()
	if err != nil {
		return
	}
	bak := bin + ".bak"
	if _, err := os.Stat(bak); err != nil {
		return
	}
	if !shouldRollback(*st, true, time.Now()) {
		return
	}
	log.Printf("upgrade to %s looks bad (%d consecutive report failures); rolling back to %s",
		version, st.ConsecutiveFailures, st.UpgradeFromVersion)
	if err := replaceBinary(bak, bin); err != nil {
		log.Printf("rollback failed: %v", err)
		return
	}
	if !containsVersion(st.FailedUpgradeVersions, version) {
		st.FailedUpgradeVersions = append(st.FailedUpgradeVersions, version)
	}
	st.UpgradeRolledBack = version
	st.UpgradeAt = time.Time{}
	st.ConsecutiveFailures = 0
	saveState(statePath, *st)
	log.Println("rolled back; exiting so the old version restarts")
	os.Exit(0)
}

// tryUpgrade downloads, verifies and installs the desired version, then
// exits so the service manager restarts the new binary. It only runs
// after a successful report, never at startup, and produces no extra
// traffic when no upgrade is wanted. A failed download or checksum
// leaves the current binary untouched.
func tryUpgrade(desired string, st *State, statePath string) {
	if desired == "" || compareVersions(desired, version) <= 0 {
		return
	}
	if containsVersion(st.FailedUpgradeVersions, desired) {
		log.Printf("not retrying failed upgrade to %s", desired)
		return
	}
	url, err := downloadURL(desired)
	if err != nil {
		log.Printf("upgrade: %v", err)
		return
	}
	bin, err := os.Executable()
	if err != nil {
		log.Printf("upgrade: cannot find own binary: %v", err)
		return
	}
	tmp, err := os.CreateTemp(filepath.Dir(bin), ".argus-agent-upgrade-*")
	if err != nil {
		log.Printf("upgrade: %v", err)
		return
	}
	tmpPath := tmp.Name()
	_ = tmp.Close()
	defer os.Remove(tmpPath)
	shaPath := tmpPath + ".sha256"
	defer os.Remove(shaPath)

	log.Printf("upgrading to %s from %s", desired, url)
	if err := downloadFile(url, tmpPath); err != nil {
		log.Printf("upgrade download failed, keeping %s: %v", version, err)
		return
	}
	if err := downloadFile(url+".sha256", shaPath); err != nil {
		log.Printf("upgrade: cannot fetch checksum, keeping %s: %v", version, err)
		return
	}
	if err := verifySHA256(tmpPath, shaPath); err != nil {
		log.Printf("upgrade: %v; keeping %s", err, version)
		return
	}
	// Back up the current binary first, then swap atomically.
	data, err := os.ReadFile(bin)
	if err != nil {
		log.Printf("upgrade: cannot back up current binary: %v", err)
		return
	}
	if err := os.WriteFile(bin+".bak", data, 0755); err != nil {
		log.Printf("upgrade: cannot write backup: %v", err)
		return
	}
	if err := os.Chmod(tmpPath, 0755); err != nil {
		log.Printf("upgrade: %v", err)
		return
	}
	if err := replaceBinary(tmpPath, bin); err != nil {
		log.Printf("upgrade: swap failed, keeping %s: %v", version, err)
		return
	}
	st.UpgradeAt = time.Now().UTC()
	st.UpgradeFromVersion = version
	st.ConsecutiveFailures = 0
	saveState(statePath, *st)
	// os.Exit skips defers, so clean the checksum file up explicitly.
	_ = os.Remove(shaPath)
	log.Printf("upgraded to %s; exiting so the new version restarts", desired)
	os.Exit(0)
}
