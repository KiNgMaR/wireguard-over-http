package interop

import (
	"bytes"
	"crypto/rand"
	"encoding/binary"
	"fmt"
	"net"
	"net/netip"
	"sync"
	"testing"
	"time"

	"golang.org/x/net/icmp"
	"golang.org/x/net/ipv4"
	"golang.zx2c4.com/wireguard/tun/netstack"
)

type routes struct {
	client, server              *peer
	direct, https, directSource string
}

func newRoutes(t *testing.T, rtt time.Duration) *routes {
	client, server := newPeerPair(t)
	target := "127.0.0.1:" + server.field(t, "listen_port")
	origin := startAdapter(t, "listening for HTTP",
		"server", "--http-listen", "127.0.0.1:0", "--udp-target", target)
	proxy := newProxy(t, origin, rtt)
	local := startAdapter(t, "listening for local WireGuard",
		"client", "--udp-listen", "127.0.0.1:0", "--server", proxy.url,
		"--ca-cert", proxy.ca, "--resolve", "127.0.0.1")
	client.configure(t, server, target)
	source := "127.0.0.1:" + client.field(t, "listen_port")
	if rtt > 0 {
		target = delayedPath(t, source, target, rtt)
		source = target
	}
	return &routes{client: client, server: server, direct: target, https: local, directSource: source}
}

// Match the proxy's two half-RTT delays on the direct path. Each packet has
// its own timer so overlapping pings don't serialize in the forwarder.
func delayedPath(t *testing.T, client, server string, rtt time.Duration) string {
	socket, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	check(t, err)
	t.Cleanup(func() { socket.Close() })
	a, b := netip.MustParseAddrPort(client), netip.MustParseAddrPort(server)
	go func() {
		buf := make([]byte, 65536)
		for {
			n, src, err := socket.ReadFromUDPAddrPort(buf)
			if err != nil {
				return
			}
			var dst netip.AddrPort
			switch src {
			case a:
				dst = b
			case b:
				dst = a
			default:
				continue
			}
			packet := bytes.Clone(buf[:n])
			time.AfterFunc(rtt/2, func() { socket.WriteToUDPAddrPort(packet, dst) })
		}
	}()
	return socket.LocalAddr().String()
}

func (r *routes) switchTo(t *testing.T, endpoint string) {
	settings := fmt.Sprintf("public_key=%x\nendpoint=%s\n", r.server.key.PublicKey().Bytes(), endpoint)
	check(t, r.client.dev.IpcSet(settings))
	// Force endpoint learning in both directions before starting the clock.
	datagram(t, r.client, r.server)
	datagram(t, r.server, r.client)
	r.verify(t, endpoint)
}

func (r *routes) verify(t *testing.T, endpoint string) {
	if got := r.client.field(t, "endpoint"); got != endpoint {
		t.Fatalf("expected %s, client endpoint is %s", endpoint, got)
	}
	if (r.server.field(t, "endpoint") == r.directSource) != (endpoint == r.direct) {
		t.Fatal("WireGuard return path changed")
	}
}

func (r *routes) latency(t *testing.T, w workload) []measurement {
	results := []measurement{{traffic: "icmp", size: 56}}
	if w.interval == 0 {
		if w.rtt == 0 {
			results = append(results, measurement{traffic: "udp", size: 56}, measurement{traffic: "icmp", size: fullPayload})
		}
		results = append(results, measurement{traffic: "udp", size: fullPayload})
	}
	for i := range results {
		m := &results[i]
		// Give each concurrent ICMP reader its own socket. In sequential
		// mode the next request always waits for the previous reply.
		var pings []*pinger
		if m.traffic == "icmp" {
			count := 1
			if w.interval > 0 {
				count = 16
			}
			for range count {
				pings = append(pings, r.newPinger(t, m.size))
			}
		}
		for block := range w.blocks {
			order := [...]struct {
				path, endpoint string
				out            *[]sample
			}{
				{"direct", r.direct, &m.direct},
				{"https", r.https, &m.https},
			}
			if block%2 != 0 {
				order[0], order[1] = order[1], order[0]
			}
			for _, route := range order {
				r.switchTo(t, route.endpoint)
				var times []time.Duration
				switch {
				case w.interval > 0:
					times = paced(t, w, pings, route.path, block)
				case m.traffic == "icmp":
					times = sequential(w, func(seq int) time.Duration {
						_, d, err := pings[0].ping(seq, time.Time{}, 4*time.Second)
						check(t, err)
						return d
					})
				default:
					times = sequential(w, r.udpEcho(t, m.size))
				}
				r.verify(t, route.endpoint)
				for seq, d := range times {
					*route.out = append(*route.out, sample{block, seq, d})
				}
			}
		}
		t.Logf("completed %s %d B, %d per path", m.traffic, m.size, len(m.https))
	}
	return results
}

func sequential(w workload, probe func(int) time.Duration) []time.Duration {
	times := make([]time.Duration, w.perBlock)
	for seq := range w.warmup {
		probe(seq)
	}
	for i := range times {
		times[i] = probe(w.warmup + i)
	}
	return times
}

// Schedule from a common start time, independent of previous reply times.
func paced(t *testing.T, w workload, pings []*pinger, path string, block int) []time.Duration {
	n := w.warmup + w.perBlock
	starts, times := make([]time.Time, n), make([]time.Duration, n)
	base := time.Now().Add(20 * time.Millisecond)
	var group sync.WaitGroup
	for i, ping := range pings {
		group.Add(1)
		go func() {
			defer group.Done()
			for seq := i; seq < n; seq += len(pings) {
				when := base.Add(time.Duration(seq) * w.interval)
				var err error
				starts[seq], times[seq], err = ping.ping(seq, when, 2*time.Second)
				if err != nil {
					t.Errorf("%s block %d ping %d: %v", path, block, seq, err)
					return
				}
			}
		}()
	}
	group.Wait()
	if t.Failed() {
		t.FailNow()
	}
	late := 0
	for seq := w.warmup; seq < n; seq++ {
		if starts[seq].Sub(base.Add(time.Duration(seq)*w.interval)) > w.interval {
			late++
		}
	}
	if late > 0 {
		t.Logf("%s block %d: %d of %d pings started over one interval late", path, block, late, w.perBlock)
	}
	return times[w.warmup:]
}

type pinger struct {
	conn           *netstack.PingConn
	server         string
	payload, reply []byte
}

func (r *routes) newPinger(t *testing.T, size int) *pinger {
	conn, err := r.client.stack.DialPingAddr(r.client.ip, r.server.ip)
	check(t, err)
	t.Cleanup(func() { conn.Close() })
	payload := make([]byte, size)
	_, err = rand.Read(payload)
	check(t, err)
	return &pinger{conn, r.server.ip.String(), payload, make([]byte, tunnelMTU)}
}

func (p *pinger) ping(seq int, when time.Time, timeout time.Duration) (time.Time, time.Duration, error) {
	binary.BigEndian.PutUint64(p.payload, uint64(seq))
	request := icmp.Message{Type: ipv4.ICMPTypeEcho, Body: &icmp.Echo{ID: 5, Seq: seq, Data: p.payload}}
	wire, err := request.Marshal(nil)
	if err != nil {
		return time.Time{}, 0, err
	}
	if !when.IsZero() {
		time.Sleep(time.Until(when))
	}
	if err := p.conn.SetReadDeadline(time.Now().Add(timeout)); err != nil {
		return time.Time{}, 0, err
	}
	start := time.Now()
	if _, err := p.conn.Write(wire); err != nil {
		return start, 0, err
	}
	for {
		n, from, err := p.conn.ReadFrom(p.reply)
		elapsed := time.Since(start)
		if err != nil {
			return start, elapsed, err
		}
		msg, err := icmp.ParseMessage(1, p.reply[:n])
		if err != nil {
			return start, elapsed, err
		}
		echo, ok := msg.Body.(*icmp.Echo)
		if !ok || from.String() != p.server || msg.Type != ipv4.ICMPTypeEchoReply || msg.Code != 0 {
			return start, elapsed, fmt.Errorf("unexpected ICMP reply from %s", from)
		}
		if echo.Seq != seq {
			continue // A previous ping can time out during a bulk transfer.
		}
		if !bytes.Equal(echo.Data, p.payload) {
			return start, elapsed, fmt.Errorf("incorrect ICMP echo payload for sequence %d", seq)
		}
		return start, elapsed, nil
	}
}

func (r *routes) udpEcho(t *testing.T, size int) func(int) time.Duration {
	data := make([]byte, size)
	_, err := rand.Read(data)
	check(t, err)
	buf := make([]byte, tunnelMTU)
	client, server := r.client.udp, r.server.udp
	dst := server.LocalAddr()
	return func(seq int) time.Duration {
		binary.BigEndian.PutUint64(data, uint64(seq))
		deadline := time.Now().Add(4 * time.Second)
		check(t, client.SetReadDeadline(deadline))
		check(t, server.SetReadDeadline(deadline))
		start := time.Now()
		_, err := client.WriteTo(data, dst)
		check(t, err)
		n, from, err := server.ReadFrom(buf)
		check(t, err)
		_, err = server.WriteTo(buf[:n], from)
		check(t, err)
		n, from, err = client.ReadFrom(buf)
		elapsed := time.Since(start)
		check(t, err)
		if from.String() != dst.String() || !bytes.Equal(data, buf[:n]) {
			t.Fatal("unexpected UDP echo")
		}
		return elapsed
	}
}
