package interop

import (
	"bytes"
	"context"
	"crypto/rand"
	"errors"
	"fmt"
	"io"
	prng "math/rand/v2"
	"net"
	"net/netip"
	"os"
	"sync/atomic"
	"testing"
	"time"
)

func (r *routes) bulk(t *testing.T, w workload, dir string) []measurement {
	flows := newCSV(t, dir, w.name+"-flows.csv",
		"flow,route,measured_seconds,bytes_received,probes_sent,probes_lost,mbit_s,streams")
	var results []measurement
	for i, direction := range []string{"up", "down"} {
		r.switchTo(t, r.https)
		m := measurement{traffic: "icmp_" + direction, size: 56}
		ping := r.newPinger(t, m.size)
		received, stop := r.startStreams(t, uint16(9300+i*100), direction, *bulkStreams)
		time.Sleep(2 * time.Second) // Let TCP ramp up.
		rng := prng.New(prng.NewPCG(1234, 5678))
		sent, lost := 0, 0
		before := received.Load()
		start := time.Now()
		for time.Since(start) < w.flowTime {
			sent++
			_, d, err := ping.ping(sent, time.Time{}, 1500*time.Millisecond)
			if errors.Is(err, os.ErrDeadlineExceeded) {
				lost++
			} else {
				check(t, err)
				m.https = append(m.https, sample{0, sent, d})
			}
			gap := 15 * time.Millisecond
			if w.rtt > 0 {
				// Avoid always sampling the same phase of the HTTP batch cycle.
				gap = time.Duration(rng.Int64N(int64(60 * time.Millisecond)))
			}
			time.Sleep(gap)
		}
		elapsed := time.Since(start)
		count := received.Load() - before
		stop()
		r.verify(t, r.https)
		if count == 0 {
			t.Fatalf("no TCP progress during %s", direction)
		}
		rate := float64(count) * 8e-6 / elapsed.Seconds()
		fmt.Fprintf(flows, "%s,https,%.9f,%d,%d,%d,%.5f,%d\n", direction, elapsed.Seconds(), count, sent, lost, rate, *bulkStreams)
		t.Logf("%s %.2f Mbit/s over %.2fs with %d TCP stream(s), %d of %d pings timed out", direction, rate, elapsed.Seconds(), *bulkStreams, lost, sent)
		results = append(results, m)
		time.Sleep(750 * time.Millisecond) // Drain queued packets before the next flow.
	}
	return results
}

// Establish every connection before starting any traffic. This gives all the
// streams the same warm-up and measurement interval, even on a delayed link.
func (r *routes) startStreams(t *testing.T, port uint16, direction string, count int) (*atomic.Uint64, func()) {
	t.Helper()
	type stream struct{ sender, receiver net.Conn }
	streams := make([]stream, count)
	for i := range streams {
		a, b := r.openStream(t, port+uint16(i))
		if direction == "down" {
			a, b = b, a
		}
		streams[i] = stream{a, b}
	}
	var received atomic.Uint64
	stops := make([]func(), count)
	for i, s := range streams {
		stops[i] = pump(t, s.sender, s.receiver, &received)
	}
	return &received, func() {
		for _, stop := range stops {
			stop()
		}
	}
}

func (r *routes) openStream(t *testing.T, port uint16) (net.Conn, net.Conn) {
	dst := netip.AddrPortFrom(r.server.ip, port)
	listener, err := r.server.stack.ListenTCPAddrPort(dst)
	check(t, err)
	defer listener.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 12*time.Second)
	defer cancel()
	client, err := r.client.stack.DialContextTCPAddrPort(ctx, dst)
	check(t, err)
	t.Cleanup(func() { client.Close() })
	server, err := listener.Accept()
	check(t, err)
	t.Cleanup(func() { server.Close() })
	return client, server
}

// Count full blocks verified by the receiving application. Bytes still in the
// sender's TCP buffer at the end of the measurement don't count as goodput.
func pump(t *testing.T, sender, receiver net.Conn, received *atomic.Uint64) func() {
	data := make([]byte, 16*1024)
	_, err := rand.Read(data)
	check(t, err)
	done := make(chan error, 2)
	go func() {
		for {
			n, err := sender.Write(data)
			if err != nil {
				done <- err
				return
			}
			if n != len(data) {
				done <- io.ErrShortWrite
				return
			}
		}
	}()
	go func() {
		buf := make([]byte, len(data))
		for {
			if _, err := io.ReadFull(receiver, buf); err != nil {
				done <- err
				return
			}
			if !bytes.Equal(buf, data) {
				done <- errors.New("TCP payload mismatch")
				return
			}
			received.Add(uint64(len(buf)))
		}
	}()
	return func() {
		select {
		case err := <-done:
			t.Fatalf("unexpected end of TCP transfer: %v", err)
		default:
		}
		sender.Close()
		receiver.Close()
		for range 2 {
			select {
			case <-done:
			case <-time.After(4 * time.Second):
				t.Fatal("unable to stop TCP transfer")
			}
		}
	}
}
