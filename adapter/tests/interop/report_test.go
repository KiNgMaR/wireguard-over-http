package interop

import (
	"bufio"
	"bytes"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"
)

func TestNearestRank(t *testing.T) {
	// With 101 values, rounding down or interpolating changes the result.
	var samples []sample
	for i := 101; i > 0; i-- {
		samples = append(samples, sample{rtt: time.Duration(i)})
	}
	if got := percentiles(samples); got != [3]time.Duration{51, 91, 100} {
		t.Fatalf("unexpected p50/p90/p99: %v", got)
	}
	if samples[0].rtt != 101 {
		t.Fatal("calculating percentiles reordered the raw samples")
	}
}

func TestBenchmarkReport(t *testing.T) {
	// Independent ranks give different results from subtracting paired probes.
	m := measurement{
		traffic: "icmp", size: 56,
		direct: []sample{{0, 0, 4000}, {0, 1, 2000}},
		https:  []sample{{0, 0, 1000}, {0, 1, 5000}},
	}
	var raw, summary bytes.Buffer
	data, stats := bufio.NewWriter(&raw), bufio.NewWriter(&summary)
	m.report(t, "warm", data, stats)
	check(t, data.Flush())
	check(t, stats.Flush())
	want := "warm,icmp,56,direct,2,0.002000,0.004000,0.004000\n" +
		"warm,icmp,56,https,2,0.001000,0.005000,0.005000\n" +
		"warm,icmp,56,https_minus_direct,2,-0.001000,0.001000,0.001000\n"
	if got := summary.String(); got != want {
		t.Fatalf("unexpected summary:\n%s", got)
	}
	if !bytes.HasPrefix(raw.Bytes(), []byte("icmp,56,direct,0,0,4000\n")) {
		t.Fatalf("unexpected raw samples:\n%s", raw.String())
	}
}

func TestBenchmarkSelection(t *testing.T) {
	all, err := selectWorkloads([]string{"all"})
	check(t, err)
	if !slices.Equal(all, workloads) {
		t.Fatal("incomplete benchmark suite")
	}
	selected, err := selectWorkloads([]string{"bulk50", "warm"})
	check(t, err)
	if len(selected) != 2 || selected[0].name != "bulk50" || selected[1].name != "warm" {
		t.Fatal("benchmark order changed")
	}
	for _, invalid := range [][]string{{"unknown"}, {"all", "warm"}, {"warm", "warm"}} {
		if _, err := selectWorkloads(invalid); err == nil {
			t.Errorf("accepted invalid cases %v", invalid)
		}
	}
}

func TestBenchmarkOutputDirectory(t *testing.T) {
	path := filepath.Join(t.TempDir(), "first run")
	dir, err := outputDirectory(path)
	check(t, err)
	check(t, os.WriteFile(filepath.Join(dir, "summary.csv"), []byte("existing results"), 0600))
	if _, err := outputDirectory(path); err == nil {
		t.Fatal("accepted a nonempty output directory")
	}
}
