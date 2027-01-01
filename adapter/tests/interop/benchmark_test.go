package interop

import (
	"bufio"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"
)

var (
	runBenchmarks = flag.Bool("wg-bench", false, "run the requested WireGuard workloads")
	benchmarkDir  = flag.String("wg-out", "", "new or empty benchmark output directory")
	bulkStreams   = flag.Int("wg-streams", 1, "concurrent TCP streams per bulk transfer")
	monitoring    = flag.Bool("wg-monitoring", false, "print live adapter counters")
)

type workload struct {
	name                     string
	rtt                      time.Duration
	blocks, warmup, perBlock int
	interval                 time.Duration // zero for sequential probes
	flowTime                 time.Duration // nonzero for bulk transfers
}

const simulatedRTT = 50 * time.Millisecond

var workloads = []workload{
	{name: "warm", blocks: 20, warmup: 50, perBlock: 1000},
	{name: "rtt50", rtt: simulatedRTT, blocks: 10, warmup: 5, perBlock: 100},
	{name: "local_50hz", interval: 20 * time.Millisecond, blocks: 4, warmup: 50, perBlock: 250},
	{name: "rtt50_50hz", rtt: simulatedRTT, interval: 20 * time.Millisecond, blocks: 4, warmup: 50, perBlock: 250},
	{name: "rtt50_10hz", rtt: simulatedRTT, interval: 100 * time.Millisecond, blocks: 8, warmup: 5, perBlock: 125},
	{name: "bulk0", flowTime: 15 * time.Second},
	{name: "bulk50", rtt: simulatedRTT, flowTime: 110 * time.Second},
	{name: "local_50hz_repeat", interval: 20 * time.Millisecond, blocks: 4, warmup: 50, perBlock: 250},
}

func selectWorkloads(names []string) ([]workload, error) {
	if len(names) == 1 && names[0] == "all" {
		return workloads, nil
	}
	var selected []workload
	for _, name := range names {
		i := slices.IndexFunc(workloads, func(w workload) bool { return w.name == name })
		if i < 0 {
			return nil, fmt.Errorf("unknown benchmark %q, see docs/benchmarks.md or use all by itself", name)
		}
		if slices.Contains(selected, workloads[i]) {
			return nil, fmt.Errorf("duplicate benchmark %q", name)
		}
		selected = append(selected, workloads[i])
	}
	return selected, nil
}

func TestBenchmarks(t *testing.T) {
	if !*runBenchmarks {
		t.Skip("run with cargo bench --bench wireguard")
	}
	selected, err := selectWorkloads(flag.Args())
	check(t, err)
	if len(selected) == 0 || os.Getenv("WG_HTTP_BIN") == "" {
		t.Fatal("run with cargo bench --bench wireguard")
	}
	if *bulkStreams < 1 || *bulkStreams > 64 {
		t.Fatal("expected 1 to 64 TCP streams")
	}
	dir, err := outputDirectory(*benchmarkDir)
	check(t, err)
	t.Logf("Writing results to %s", dir)
	summary := newCSV(t, dir, "summary.csv", "experiment,traffic,payload_bytes,path,n_per_path,p50_ms,p90_ms,p99_ms")
	for _, w := range selected {
		ok := t.Run(w.name, func(t *testing.T) {
			pair := newRoutes(t, w.rtt)
			var results []measurement
			if w.flowTime > 0 {
				results = pair.bulk(t, w, dir)
			} else {
				results = pair.latency(t, w)
			}
			raw := newCSV(t, dir, w.name+".csv", "traffic,payload_bytes,route,block,seq,rtt_ns")
			for _, m := range results {
				m.report(t, w.name, raw, summary)
			}
			check(t, summary.Flush())
		})
		if !ok {
			return
		}
	}
}

func outputDirectory(dir string) (string, error) {
	if dir == "" {
		target := filepath.Dir(filepath.Dir(os.Getenv("WG_HTTP_BIN")))
		base := filepath.Join(target, "benchmarks")
		if err := os.MkdirAll(base, 0755); err != nil {
			return "", err
		}
		return os.MkdirTemp(base, "run-")
	}
	dir = filepath.Clean(dir)
	if err := os.MkdirAll(dir, 0755); err != nil {
		return "", err
	}
	entries, err := os.ReadDir(dir)
	if err == nil && len(entries) != 0 {
		return "", fmt.Errorf("benchmark output directory %s is not empty", dir)
	}
	return dir, err
}

// All string columns are fixed workload, protocol and route names.
func newCSV(t *testing.T, dir, name, header string) *bufio.Writer {
	t.Helper()
	f, err := os.OpenFile(filepath.Join(dir, name), os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0644)
	check(t, err)
	w := bufio.NewWriter(f)
	t.Cleanup(func() {
		if err := errors.Join(w.Flush(), f.Close()); err != nil {
			t.Errorf("writing %s: %v", name, err)
		}
	})
	fmt.Fprintln(w, header)
	return w
}

type sample struct {
	block, seq int
	rtt        time.Duration
}

type measurement struct {
	traffic       string
	size          int
	direct, https []sample
}

// Nearest rank, using a copy so the raw CSV preserves probe order.
func percentiles(samples []sample) [3]time.Duration {
	values := make([]time.Duration, len(samples))
	for i, s := range samples {
		values[i] = s.rtt
	}
	slices.Sort(values)
	at := func(p int) time.Duration { return values[(len(values)*p+99)/100-1] }
	return [3]time.Duration{at(50), at(90), at(99)}
}

func (m measurement) report(t *testing.T, name string, raw, summary *bufio.Writer) {
	emit := func(path string, values [3]time.Duration) {
		p50, p90, p99 := float64(values[0])/1e6, float64(values[1])/1e6, float64(values[2])/1e6
		fmt.Fprintf(summary, "%s,%s,%d,%s,%d,%.6f,%.6f,%.6f\n", name, m.traffic, m.size, path, len(m.https), p50, p90, p99)
		if *runBenchmarks {
			t.Logf("%s %d B %s n=%d  p50=%.3f ms  p90=%.3f ms  p99=%.3f ms", m.traffic, m.size, path, len(m.https), p50, p90, p99)
		}
	}
	write := func(path string, samples []sample) [3]time.Duration {
		for _, s := range samples {
			fmt.Fprintf(raw, "%s,%d,%s,%d,%d,%d\n", m.traffic, m.size, path, s.block, s.seq, s.rtt.Nanoseconds())
		}
		values := percentiles(samples)
		emit(path, values)
		return values
	}
	if len(m.https) == 0 {
		t.Fatalf("%s had no successful probes", m.traffic)
	}
	if m.direct == nil { // Ping during a TCP transfer uses HTTPS only.
		write("https", m.https)
		return
	}
	if len(m.direct) != len(m.https) {
		t.Fatal("unbalanced direct and HTTPS samples")
	}
	direct := write("direct", m.direct)
	added := write("https", m.https)
	for i := range added {
		added[i] -= direct[i]
	}
	emit("https_minus_direct", added)
}
