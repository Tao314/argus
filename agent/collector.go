// Collectors. Each collector runs isolated: a failure is recorded in
// failedModules and the metric is left nil — one bad module must never
// crash the whole agent. Missing metrics are reported as absent, never
// faked as 0 (Windows has no Load/Steal/IOWait, macOS has no Steal).
package main

import (
	"sort"
	"strings"
	"time"

	"github.com/shirou/gopsutil/v4/cpu"
	"github.com/shirou/gopsutil/v4/disk"
	"github.com/shirou/gopsutil/v4/host"
	"github.com/shirou/gopsutil/v4/load"
	"github.com/shirou/gopsutil/v4/mem"
	"github.com/shirou/gopsutil/v4/net"
	"github.com/shirou/gopsutil/v4/process"
)

// metricSample mirrors server/schemas.py MetricSample (JSON field names).
type metricSample struct {
	TS            time.Time    `json:"ts"`
	CPU           *float64     `json:"cpu_pct,omitempty"`
	CPUUser       *float64     `json:"cpu_user_pct,omitempty"`
	CPUSystem     *float64     `json:"cpu_system_pct,omitempty"`
	Mem           *float64     `json:"mem_pct,omitempty"`
	MemUsedGB     *float64     `json:"mem_used_gb,omitempty"`
	Swap          *float64     `json:"swap_pct,omitempty"`
	Load1         *float64     `json:"load1,omitempty"`
	Load5         *float64     `json:"load5,omitempty"`
	Load15        *float64     `json:"load15,omitempty"`
	Steal         *float64     `json:"steal_pct,omitempty"`
	IOWait        *float64     `json:"iowait_pct,omitempty"`
	NetRxMbps     *float64     `json:"net_rx_mbps,omitempty"`
	NetTxMbps     *float64     `json:"net_tx_mbps,omitempty"`
	DiskReadMbps  *float64     `json:"disk_read_mbps,omitempty"`
	DiskWriteMbps *float64     `json:"disk_write_mbps,omitempty"`
	UptimeSec     *int64       `json:"uptime_sec,omitempty"`
	Disks         []diskSample `json:"disks"`
}

type diskSample struct {
	Mount   string  `json:"mount"`
	Pct     float64 `json:"pct"`
	UsedGB  float64 `json:"used_gb"`
	TotalGB float64 `json:"total_gb"`
}

// isExcludedDiskMount：snap / squashfs 只读镜像挂载不算真实磁盘。
// Ubuntu 的 /snap 挂载常年 100%，参与“最满挂载点”会让磁盘恒显
// 100%。中心端同时按挂载路径过滤，老 Agent 上报的也能滤掉。
func isExcludedDiskMount(mount, fstype string) bool {
	return mount == "/snap" || strings.HasPrefix(mount, "/snap/") || fstype == "squashfs"
}

type processSample struct {
	PID   int32   `json:"pid"`
	Name  string  `json:"name"`
	CPU   float64 `json:"cpu_pct"`
	MemMB float64 `json:"mem_mb"`
}

type collector struct {
	lastNetRx, lastNetTx        uint64
	lastDiskRead, lastDiskWrite uint64
	lastSampleAt                time.Time
	// Previous cpu.Times snapshot: User/System/Steal/IOWait are
	// per-interval deltas, so the first sample has no delta to
	// report and leaves them nil (never a faked 0).
	lastTimes    cpu.TimesStat
	hasLastTimes bool
}

func newCollector() *collector { return &collector{} }

func f64(v float64) *float64 { return &v }

// run isolates one collector: panic/error -> module name in failed list.
func (c *collector) run(failed *[]string, name string, fn func() error) {
	defer func() {
		if r := recover(); r != nil {
			*failed = append(*failed, name)
		}
	}()
	if err := fn(); err != nil {
		*failed = append(*failed, name)
	}
}

func (c *collector) sample() (metricSample, []string, []processSample) {
	var failed []string
	now := time.Now().UTC()
	s := metricSample{TS: now, Disks: []diskSample{}}
	interval := 10.0
	if !c.lastSampleAt.IsZero() {
		interval = now.Sub(c.lastSampleAt).Seconds()
		if interval <= 0 {
			interval = 10
		}
	}
	c.lastSampleAt = now

	c.run(&failed, "cpu", func() error {
		pcts, err := cpu.Percent(0, false)
		if err != nil {
			return err
		}
		if len(pcts) > 0 {
			s.CPU = f64(pcts[0])
		}
		return nil
	})
	c.run(&failed, "cpu_times", func() error {
		times, err := cpu.Times(false)
		if err != nil {
			return err
		}
		if len(times) == 0 {
			return nil
		}
		cur := times[0]
		total := func(t cpu.TimesStat) float64 {
			return t.User + t.System + t.Idle + t.Nice +
				t.Iowait + t.Irq + t.Softirq + t.Steal
		}
		if c.hasLastTimes {
			// Per-interval shares from the deltas since the last
			// sample: the cumulative totals alone would be a
			// lifetime average that barely moves.
			dTotal := total(cur) - total(c.lastTimes)
			if dTotal > 0 {
				s.Steal = f64((cur.Steal - c.lastTimes.Steal) / dTotal * 100)
				s.IOWait = f64((cur.Iowait - c.lastTimes.Iowait) / dTotal * 100)
				s.CPUUser = f64((cur.User - c.lastTimes.User) / dTotal * 100)
				s.CPUSystem = f64((cur.System - c.lastTimes.System) / dTotal * 100)
			}
		}
		c.lastTimes = cur
		c.hasLastTimes = true
		return nil
	})
	c.run(&failed, "memory", func() error {
		vm, err := mem.VirtualMemory()
		if err != nil {
			return err
		}
		s.Mem = f64(vm.UsedPercent)
		s.MemUsedGB = f64(float64(vm.Used) / 1e9)
		if sw, err := mem.SwapMemory(); err == nil {
			s.Swap = f64(sw.UsedPercent)
		}
		return nil
	})
	c.run(&failed, "load", func() error {
		avg, err := load.Avg()
		if err != nil {
			return err
		}
		s.Load1 = f64(avg.Load1)
		s.Load5 = f64(avg.Load5)
		s.Load15 = f64(avg.Load15)
		return nil
	})
	c.run(&failed, "disk", func() error {
		parts, err := disk.Partitions(false)
		if err != nil {
			return err
		}
		for _, p := range parts {
			// Snap / squashfs 只读镜像挂载不算真实磁盘：Ubuntu 的
			// /snap 挂载常年 100%，参与“最满挂载点”会让磁盘恒显
			// 100%。中心端同时按挂载路径过滤（老 Agent 照常上报也
			// 能滤掉）。
			if isExcludedDiskMount(p.Mountpoint, p.Fstype) {
				continue
			}
			u, err := disk.Usage(p.Mountpoint)
			if err != nil || u.Total == 0 {
				continue
			}
			s.Disks = append(s.Disks, diskSample{
				Mount: p.Mountpoint, Pct: u.UsedPercent,
				UsedGB: float64(u.Used) / 1e9, TotalGB: float64(u.Total) / 1e9,
			})
		}
		return nil
	})
	c.run(&failed, "network", func() error {
		counters, err := net.IOCounters(false)
		if err != nil {
			return err
		}
		if len(counters) > 0 {
			if c.lastNetRx != 0 || c.lastNetTx != 0 {
				s.NetRxMbps = f64(float64(counters[0].BytesRecv-c.lastNetRx) * 8 / interval / 1e6)
				s.NetTxMbps = f64(float64(counters[0].BytesSent-c.lastNetTx) * 8 / interval / 1e6)
			}
			c.lastNetRx, c.lastNetTx = counters[0].BytesRecv, counters[0].BytesSent
		}
		return nil
	})
	c.run(&failed, "disk_io", func() error {
		counters, err := disk.IOCounters()
		if err != nil {
			return err
		}
		var r, w uint64
		for _, io := range counters {
			r += io.ReadBytes
			w += io.WriteBytes
		}
		if c.lastDiskRead != 0 || c.lastDiskWrite != 0 {
			s.DiskReadMbps = f64(float64(r-c.lastDiskRead) * 8 / interval / 1e6)
			s.DiskWriteMbps = f64(float64(w-c.lastDiskWrite) * 8 / interval / 1e6)
		}
		c.lastDiskRead, c.lastDiskWrite = r, w
		return nil
	})
	c.run(&failed, "uptime", func() error {
		up, err := host.Uptime()
		if err != nil {
			return err
		}
		u := int64(up)
		s.UptimeSec = &u
		return nil
	})

	var procs []processSample
	c.run(&failed, "processes", func() error {
		list, err := process.Processes()
		if err != nil {
			return err
		}
		for _, p := range list {
			cpuPct, _ := p.CPUPercent()
			memInfo, _ := p.MemoryInfo()
			name, _ := p.Name()
			var memMB float64
			if memInfo != nil {
				memMB = float64(memInfo.RSS) / 1e6
			}
			procs = append(procs, processSample{PID: p.Pid, Name: name, CPU: cpuPct, MemMB: memMB})
		}
		sort.Slice(procs, func(i, j int) bool { return procs[i].CPU > procs[j].CPU })
		if len(procs) > 10 {
			procs = procs[:10]
		}
		return nil
	})
	return s, failed, procs
}
