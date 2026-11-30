// File spool: failed report batches are kept as one JSON file each,
// retried oldest-first on the next report cycle. Retention 2 hours;
// older batches are dropped, newest are kept. Batch IDs are unique, so
// a retried batch is idempotent at the centre.
package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"sort"
	"time"
)

type spool struct {
	dir string
}

func openSpool(dir string) (*spool, error) {
	if err := os.MkdirAll(dir, 0755); err != nil {
		return nil, err
	}
	return &spool{dir: dir}, nil
}

func (s *spool) path(batchID string) string {
	return filepath.Join(s.dir, batchID+".json")
}

func (s *spool) save(batch reportBatch) error {
	data, err := json.Marshal(batch)
	if err != nil {
		return err
	}
	return os.WriteFile(s.path(batch.BatchID), data, 0600)
}

func (s *spool) list() []reportBatch {
	entries, err := os.ReadDir(s.dir)
	if err != nil {
		return nil
	}
	var names []string
	for _, e := range entries {
		if filepath.Ext(e.Name()) == ".json" {
			names = append(names, e.Name())
		}
	}
	sort.Strings(names) // batch IDs start with a timestamp, so this is oldest-first
	var out []reportBatch
	for _, name := range names {
		data, err := os.ReadFile(filepath.Join(s.dir, name))
		if err != nil {
			continue
		}
		var b reportBatch
		if err := json.Unmarshal(data, &b); err != nil {
			continue
		}
		out = append(out, b)
	}
	return out
}

func (s *spool) remove(batchID string) {
	_ = os.Remove(s.path(batchID))
}

func (s *spool) count() int {
	entries, err := os.ReadDir(s.dir)
	if err != nil {
		return 0
	}
	n := 0
	for _, e := range entries {
		if filepath.Ext(e.Name()) == ".json" {
			n++
		}
	}
	return n
}

// prune drops batches older than maxAge, keeping the newest ones.
func (s *spool) prune(maxAge time.Duration) {
	cutoff := time.Now().Add(-maxAge)
	entries, err := os.ReadDir(s.dir)
	if err != nil {
		return
	}
	for _, e := range entries {
		if filepath.Ext(e.Name()) != ".json" {
			continue
		}
		info, err := e.Info()
		if err == nil && info.ModTime().Before(cutoff) {
			_ = os.Remove(filepath.Join(s.dir, e.Name()))
		}
	}
}
