// Argus Agent: Go single binary (CGO_ENABLED=0).
// Samples locally every 10s (default), reports one batch every 2 minutes (default)
// to the centre. Centre URL is NEVER hard-coded: it comes from the config
// file written by install.sh / install.ps1, or -centre flag, or the
// ARGUS_CENTRE_URL environment variable. No default domain exists.
package main

import (
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"log"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"github.com/shirou/gopsutil/v4/cpu"
	"github.com/shirou/gopsutil/v4/host"
	"github.com/shirou/gopsutil/v4/mem"
)

var version = "0.1.0" // set with -ldflags "-X main.version=x.y.z" at release time

// Config is written by the installer; the agent only reads it.
type Config struct {
	CentreURL         string `json:"centre_url"`
	AgentID           string `json:"agent_id"`
	Token             string `json:"token"`
	SampleIntervalSec int    `json:"sample_interval_sec"`
	ReportIntervalSec int    `json:"report_interval_sec"`
	SpoolDir          string `json:"spool_dir"`
	StateFile         string `json:"state_file"`
}

type State struct {
	RestartCount  int       `json:"restart_count"`
	LastReportAt  time.Time `json:"last_report_at"`
	LastReportOK  bool      `json:"last_report_ok"`
	LastReportErr string    `json:"last_report_err,omitempty"`
	FailedModules []string  `json:"failed_modules,omitempty"`
	// Auto-upgrade bookkeeping (Phase 6).
	ConsecutiveFailures   int       `json:"consecutive_report_failures"`
	UpgradeAt             time.Time `json:"upgrade_at,omitempty"`
	UpgradeFromVersion    string    `json:"upgrade_from_version,omitempty"`
	FailedUpgradeVersions []string  `json:"failed_upgrade_versions,omitempty"`
	// Version a rollback just reverted from; reported once as
	// upgrade_failed:<version> on the next successful report.
	UpgradeRolledBack string `json:"upgrade_rolled_back,omitempty"`
}

func defaultConfig() Config {
	return Config{
		CentreURL:         "",
		SampleIntervalSec: 10,
		ReportIntervalSec: 120,
		SpoolDir:          "/var/lib/argus-agent/spool",
		StateFile:         "/var/lib/argus-agent/state.json",
	}
}

func loadConfig(path string) (Config, error) {
	cfg := defaultConfig()
	data, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return cfg, nil
		}
		return cfg, err
	}
	if err := json.Unmarshal(data, &cfg); err != nil {
		return cfg, err
	}
	return cfg, nil
}

// saveConfig persists the whole config atomically (0600).
func saveConfig(path string, cfg Config) error {
	data, err := json.MarshalIndent(cfg, "", "  ")
	if err != nil {
		return err
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, data, 0600); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

// saveToken persists a newly issued persistent agent token atomically.
// The bootstrap token is one-time; the centre returns the persistent one
// in the first report response.
func saveToken(path, token string) error {
	cfg, err := loadConfig(path)
	if err != nil {
		return err
	}
	cfg.Token = token
	return saveConfig(path, cfg)
}

func loadState(path string) State {
	var st State
	data, err := os.ReadFile(path)
	if err == nil {
		_ = json.Unmarshal(data, &st)
	}
	return st
}

func saveState(path string, st State) {
	data, err := json.Marshal(st)
	if err != nil {
		return
	}
	_ = os.MkdirAll(filepath.Dir(path), 0755)
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, data, 0644); err != nil {
		return
	}
	_ = os.Rename(tmp, path)
}

func newBatchID() string {
	b := make([]byte, 8)
	_, _ = rand.Read(b)
	return fmt.Sprintf("b_%d_%s", time.Now().Unix(), hex.EncodeToString(b))
}

// hostInfo mirrors server/schemas.py HostInfo: static facts about the
// machine, collected once at startup and sent with every report so the
// centre's Server Info is real data, never invented. A failure leaves
// the fields empty (the centre shows N/A); it never blocks reporting.
type hostInfo struct {
	Hostname        string  `json:"hostname,omitempty"`
	OS              string  `json:"os,omitempty"`
	Platform        string  `json:"platform,omitempty"`
	PlatformVersion string  `json:"platform_version,omitempty"`
	CPUModel        string  `json:"cpu_model,omitempty"`
	CPUCores        int     `json:"cpu_cores,omitempty"`
	CPUThreads      int     `json:"cpu_threads,omitempty"`
	CPUMhz          float64 `json:"cpu_mhz,omitempty"`
	MemTotalGB      float64 `json:"mem_total_gb,omitempty"`
	SwapTotalGB     float64 `json:"swap_total_gb,omitempty"`
}

func collectHostInfo() hostInfo {
	var hi hostInfo
	if info, err := host.Info(); err == nil {
		hi.Hostname = info.Hostname
		hi.OS = info.OS
		hi.Platform = info.Platform
		hi.PlatformVersion = info.PlatformVersion
	}
	if infos, err := cpu.Info(); err == nil && len(infos) > 0 {
		hi.CPUModel = infos[0].ModelName
		hi.CPUCores = int(infos[0].Cores)
		hi.CPUMhz = infos[0].Mhz
	}
	if n, err := cpu.Counts(true); err == nil {
		hi.CPUThreads = n
	}
	if vm, err := mem.VirtualMemory(); err == nil {
		hi.MemTotalGB = float64(vm.Total) / 1e9
	}
	if sw, err := mem.SwapMemory(); err == nil {
		hi.SwapTotalGB = float64(sw.Total) / 1e9
	}
	return hi
}

// reportBatch mirrors server/schemas.py ReportBatch.
type reportBatch struct {
	BatchID       string          `json:"batch_id"`
	AgentVersion  string          `json:"agent_version"`
	RestartCount  int             `json:"restart_count"`
	SpoolBacklog  int             `json:"spool_backlog"`
	HostInfo      hostInfo        `json:"host_info,omitempty"`
	Points        []metricSample  `json:"points"`
	Processes     []processSample `json:"processes"`
	FailedModules []string        `json:"failed_modules,omitempty"`
	// Upgrade event reported once after a rollback, e.g.
	// "upgrade_failed:0.2.0". Empty on a normal report.
	UpgradeStatus string `json:"upgrade_status,omitempty"`
}

type reportResponse struct {
	Accepted       bool   `json:"accepted"`
	Duplicate      bool   `json:"duplicate"`
	PointsStored   int    `json:"points_stored"`
	AgentToken     string `json:"agent_token"`
	DesiredVersion string `json:"desired_version"`
	Action         string `json:"action"` // "none" normally, "delete" = self-delete
	// Global intervals from the centre (0 = older centre, ignore).
	SampleIntervalSec int `json:"sample_interval_sec"`
	ReportIntervalSec int `json:"report_interval_sec"`
}

// validIntervals enforces the centre's rules: sample 2-60 s, report
// 30-300 s, report a whole multiple of sample. Anything else is
// ignored, never applied.
func validIntervals(sample, report int) bool {
	if sample < 2 || sample > 60 || report < 30 || report > 300 {
		return false
	}
	return report%sample == 0
}

// sendCleanupConfirm is the Agent's last message before self-deleting:
// it tells the centre it removed itself. Best effort only — a failure
// here must never block or retry the deletion.
func sendCleanupConfirm(cfg Config) {
	url := strings.TrimRight(cfg.CentreURL, "/") + "/api/hosts/" + cfg.AgentID + "/cleanup-confirm"
	req, err := http.NewRequest(http.MethodPost, url, nil)
	if err != nil {
		return
	}
	req.Header.Set("X-Agent-Token", cfg.Token)
	client := &http.Client{Timeout: 10 * time.Second}
	resp, err := client.Do(req)
	if err == nil {
		_ = resp.Body.Close()
	}
}

// handleDeleteAction runs when the centre answers a report with
// action="delete": confirm the cleanup, self-delete, then exit.
// It only returns when no deletion was requested.
func handleDeleteAction(cfg Config, configPath string, resp *reportResponse) {
	if resp == nil || resp.Action != "delete" {
		return
	}
	log.Println("centre asked this agent to delete itself; confirming and self-deleting")
	sendCleanupConfirm(cfg)
	bin, _ := os.Executable()
	if err := selfDelete(cfg, configPath, bin); err != nil {
		log.Printf("self-delete: %v", err)
	}
	os.Exit(0)
}

func sendBatch(cfg Config, batch reportBatch) (*reportResponse, error) {
	data, err := json.Marshal(batch)
	if err != nil {
		return nil, err
	}
	url := strings.TrimRight(cfg.CentreURL, "/") + "/api/hosts/" + cfg.AgentID + "/report"
	req, err := http.NewRequest(http.MethodPost, url, bytes.NewReader(data))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("X-Agent-Token", cfg.Token)
	client := &http.Client{Timeout: 30 * time.Second}
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("centre returned HTTP %d", resp.StatusCode)
	}
	var out reportResponse
	if err := json.NewDecoder(resp.Body).Decode(&out); err != nil {
		return nil, err
	}
	return &out, nil
}

func main() {
	configPath := flag.String("config", "/etc/argus-agent/config.json", "agent config file")
	centreFlag := flag.String("centre", "", "centre URL (overrides config/env)")
	agentIDFlag := flag.String("agent-id", "", "agent id (overrides config)")
	tokenFlag := flag.String("token", "", "bootstrap or agent token (overrides config)")
	once := flag.Bool("once", false, "collect one batch and report once, then exit")
	showVersion := flag.Bool("version", false, "print version and exit")
	flag.Parse()

	if *showVersion {
		fmt.Println("argus-agent", version)
		return
	}

	cfg, err := loadConfig(*configPath)
	if err != nil {
		log.Fatalf("load config: %v", err)
	}
	// Precedence: flag > environment > config file. No hard-coded default.
	if *centreFlag != "" {
		cfg.CentreURL = *centreFlag
	} else if v := os.Getenv("ARGUS_CENTRE_URL"); v != "" {
		cfg.CentreURL = v
	}
	if *agentIDFlag != "" {
		cfg.AgentID = *agentIDFlag
	}
	if *tokenFlag != "" {
		cfg.Token = *tokenFlag
	}
	if cfg.CentreURL == "" || cfg.AgentID == "" || cfg.Token == "" {
		log.Fatal("centre_url, agent_id and token are all required: " +
			"set them in the config file, with -centre/-agent-id/-token, " +
			"or ARGUS_CENTRE_URL; no default centre exists")
	}
	if !validIntervals(cfg.SampleIntervalSec, cfg.ReportIntervalSec) {
		log.Printf("invalid intervals in config (sample=%d report=%d), using defaults 10/120",
			cfg.SampleIntervalSec, cfg.ReportIntervalSec)
		cfg.SampleIntervalSec = 10
		cfg.ReportIntervalSec = 120
	}

	state := loadState(cfg.StateFile)
	// A bad upgrade is rolled back here, before any sampling: the old
	// binary is restored and the process exits to restart it.
	maybeRollback(&state, cfg.StateFile)
	state.RestartCount++
	saveState(cfg.StateFile, state)

	spool, err := openSpool(cfg.SpoolDir)
	if err != nil {
		log.Fatalf("open spool: %v", err)
	}
	spool.prune(2 * time.Hour)

	collector := newCollector()
	hi := collectHostInfo()
	sig := make(chan os.Signal, 1)
	signal.Notify(sig, syscall.SIGINT, syscall.SIGTERM)

	// Tickers are rebuilt when the centre sends new intervals (see
	// flush below). select re-reads the channel operands every
	// iteration, so swapping the tickers is safe.
	var sampleTick, reportTick *time.Ticker
	startTickers := func() {
		if sampleTick != nil {
			sampleTick.Stop()
		}
		if reportTick != nil {
			reportTick.Stop()
		}
		sampleTick = time.NewTicker(time.Duration(cfg.SampleIntervalSec) * time.Second)
		reportTick = time.NewTicker(time.Duration(cfg.ReportIntervalSec) * time.Second)
	}
	startTickers()
	defer func() {
		if sampleTick != nil {
			sampleTick.Stop()
		}
		if reportTick != nil {
			reportTick.Stop()
		}
	}()

	var points []metricSample
	var failed []string
	var lastProcesses []processSample

	flush := func() {
		if len(points) == 0 {
			return
		}
		batch := reportBatch{
			BatchID:       newBatchID(),
			AgentVersion:  version,
			RestartCount:  state.RestartCount,
			SpoolBacklog:  spool.count(),
			HostInfo:      hi,
			Points:        points,
			Processes:     lastProcesses,
			FailedModules: failed,
		}
		if state.UpgradeRolledBack != "" {
			// Report the rollback once, on the next successful report.
			batch.UpgradeStatus = "upgrade_failed:" + state.UpgradeRolledBack
		}
		// Retry spooled batches first (oldest first, idempotent by batch_id).
		for _, old := range spool.list() {
			resp, err := sendBatch(cfg, old)
			if err != nil {
				log.Printf("spool retry failed: %v", err)
				state.ConsecutiveFailures++
				break
			}
			handleDeleteAction(cfg, *configPath, resp)
			spool.remove(old.BatchID)
		}
		resp, err := sendBatch(cfg, batch)
		if err != nil {
			log.Printf("report failed, spooling batch %s: %v", batch.BatchID, err)
			_ = spool.save(batch)
			state.LastReportOK = false
			state.LastReportErr = err.Error()
			state.ConsecutiveFailures++
			if state.ConsecutiveFailures >= 3 && !state.UpgradeAt.IsZero() &&
				state.UpgradeFromVersion != "" && state.UpgradeFromVersion != version {
				// New version cannot report: exit so the service manager
				// restarts us and the startup rollback check can fire.
				saveState(cfg.StateFile, state)
				log.Printf("new version %s failed %d reports in a row; exiting for rollback check", version, state.ConsecutiveFailures)
				os.Exit(0)
			}
		} else {
			handleDeleteAction(cfg, *configPath, resp)
			if resp.AgentToken != "" {
				cfg.Token = resp.AgentToken
				if err := saveToken(*configPath, resp.AgentToken); err != nil {
					log.Printf("save issued token: %v", err)
				}
			}
			// Centre-sent intervals: apply them now, persist locally so
			// a restart keeps them. Invalid values (or an older centre
			// sending 0) are ignored, never applied.
			if validIntervals(resp.SampleIntervalSec, resp.ReportIntervalSec) &&
				(resp.SampleIntervalSec != cfg.SampleIntervalSec ||
					resp.ReportIntervalSec != cfg.ReportIntervalSec) {
				next := cfg
				next.SampleIntervalSec = resp.SampleIntervalSec
				next.ReportIntervalSec = resp.ReportIntervalSec
				if err := saveConfig(*configPath, next); err != nil {
					log.Printf("save intervals: %v", err)
				} else {
					cfg = next
					log.Printf("intervals updated by centre: sample=%ds report=%ds",
						cfg.SampleIntervalSec, cfg.ReportIntervalSec)
					startTickers()
				}
			}
			state.LastReportAt = time.Now().UTC()
			state.LastReportOK = true
			state.LastReportErr = ""
			state.ConsecutiveFailures = 0
			if state.UpgradeRolledBack != "" {
				// The rollback event was just delivered; do not repeat it.
				state.UpgradeRolledBack = ""
			}
			log.Printf("reported batch %s: %d points stored", batch.BatchID, resp.PointsStored)
			// Upgrade only after a successful report, never at startup.
			tryUpgrade(resp.DesiredVersion, &state, cfg.StateFile)
		}
		state.FailedModules = failed
		saveState(cfg.StateFile, state)
		points = nil
	}

	// Warm-up sample so CPU percentages have a baseline.
	sample, f, procs := collector.sample()
	points = append(points, sample)
	failed = f
	lastProcesses = procs

	for {
		select {
		case <-sig:
			log.Println("shutting down")
			return
		case <-sampleTick.C:
			sample, f, procs := collector.sample()
			points = append(points, sample)
			failed = f
			lastProcesses = procs
		case <-reportTick.C:
			flush()
			if *once {
				return
			}
		}
	}
}
