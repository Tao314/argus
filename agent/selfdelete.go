// Self-delete: when the centre answers a report with action="delete",
// the Agent removes itself from the machine. Linux can unlink its own
// running binary; Windows cannot, so there the running process writes a
// small uninstall script that finishes the job after the Agent exits.
// Every step is best-effort: a failed step is logged by the caller, never
// allowed to stop the deletion.
package main

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
)

func runQuiet(name string, args ...string) {
	_ = exec.Command(name, args...).Run()
}

func removeIfExists(path string) {
	if path == "" {
		return
	}
	_ = os.RemoveAll(path)
}

// selfDelete removes the Agent: service, binary, config, spool and state.
// binaryPath is os.Executable() in production; a parameter so tests can
// point it at a disposable file instead of the test binary itself.
func selfDelete(cfg Config, configPath, binaryPath string) error {
	if runtime.GOOS == "windows" {
		return selfDeleteWindows(cfg, configPath, binaryPath)
	}
	return selfDeleteLinux(cfg, configPath, binaryPath)
}

func selfDeleteLinux(cfg Config, configPath, binaryPath string) error {
	const unit = "argus-agent.service"
	runQuiet("systemctl", "stop", unit)
	runQuiet("systemctl", "disable", unit)
	removeIfExists("/etc/systemd/system/" + unit)
	runQuiet("systemctl", "daemon-reload")
	// Config, spool and state first, binary last (Linux allows unlinking
	// a running binary; the process keeps running from the unlinked inode).
	removeIfExists(configPath)
	removeIfExists(filepath.Dir(configPath))
	removeIfExists(cfg.SpoolDir)
	removeIfExists(cfg.StateFile)
	if dir := filepath.Dir(cfg.StateFile); dir != "" && dir != cfg.SpoolDir {
		// Data dir (e.g. /var/lib/argus-agent): remove it if now empty.
		_ = os.Remove(dir)
	}
	removeIfExists(binaryPath)
	return nil
}

func selfDeleteWindows(cfg Config, configPath, binaryPath string) error {
	const svc = "ArgusAgent"
	runQuiet("sc.exe", "stop", svc)
	runQuiet("sc.exe", "delete", svc)
	// Files that are not locked go now; the running binary itself is
	// locked, so a small batch script finishes it after we exit.
	removeIfExists(configPath)
	removeIfExists(filepath.Dir(configPath))
	removeIfExists(cfg.SpoolDir)
	removeIfExists(cfg.StateFile)
	if dir := filepath.Dir(cfg.StateFile); dir != "" && dir != cfg.SpoolDir {
		_ = os.Remove(dir)
	}
	dataDir := filepath.Dir(cfg.SpoolDir)
	bat := filepath.Join(os.TempDir(), "argus-agent-uninstall.bat")
	var b strings.Builder
	b.WriteString("@echo off\r\n")
	// Wait for the Agent process to exit, then remove the rest.
	fmt.Fprintf(&b, "ping -n 4 127.0.0.1 >nul\r\n")
	fmt.Fprintf(&b, "del /f /q %q\r\n", binaryPath)
	if dataDir != "" {
		fmt.Fprintf(&b, "rd /s /q %q\r\n", dataDir)
	}
	binDir := filepath.Dir(binaryPath)
	if binDir != "" {
		fmt.Fprintf(&b, "rd /s /q %q\r\n", binDir)
	}
	b.WriteString("del %0\r\n")
	if err := os.WriteFile(bat, []byte(b.String()), 0600); err != nil {
		return err
	}
	// Detached: the script outlives this process.
	_ = exec.Command("cmd", "/C", "start", "", bat).Start()
	return nil
}
