// Exercise the real wg-http binary with two upstream wireguard-go devices.
// The TUNs are in memory. All endpoint traffic stays on this machine.
package interop

import (
	"bufio"
	"bytes"
	"crypto/ecdh"
	"crypto/rand"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"os"
	"os/exec"
	"runtime"
	"strings"
	"testing"
	"time"

	"golang.zx2c4.com/wireguard/conn"
	"golang.zx2c4.com/wireguard/device"
	"golang.zx2c4.com/wireguard/tun/netstack"
)

const (
	tunnelMTU   = 1420
	fullPayload = tunnelMTU - 20 - 8 // IPv4 and UDP or ICMP headers
)

func newPeerPair(t *testing.T) (*peer, *peer) {
	t.Helper()
	token := make([]byte, 32)
	_, err := rand.Read(token)
	check(t, err)
	t.Setenv("WG_HTTP_TOKEN", fmt.Sprintf("%x", token))

	client := newPeer(t, "10.44.0.2")
	server := newPeer(t, "10.44.0.1")
	server.configure(t, client, "")
	return client, server
}

func TestWireGuardOverHTTPS(t *testing.T) {
	mac, linux := newPeerPair(t)
	address := startAdapter(t, "listening for HTTP",
		"server", "--http-listen", "127.0.0.1:0", "--mtu", "1500",
		"--udp-target", "127.0.0.1:"+linux.field(t, "listen_port"))

	var rtt time.Duration
	if value := os.Getenv("WG_HTTP_RTT"); value != "" {
		var err error
		rtt, err = time.ParseDuration(value)
		check(t, err)
	}
	proxy := newProxy(t, address, rtt)
	args := []string{"client", "--udp-listen", "127.0.0.1:0",
		"--server", proxy.url, "--ca-cert", proxy.ca,
		"--resolve", "127.0.0.1", "--poll-seconds", "1", "--mtu", "1500"}
	if runtime.GOOS == "darwin" {
		args = append(args, "--interface", "lo0")
	}
	local := startAdapter(t, "listening for local WireGuard", args...)
	mac.configure(t, linux, local)

	// The first outbound packet requires a real WireGuard handshake.
	datagram(t, mac, linux)
	datagram(t, linux, mac)
	origin := linux.field(t, "endpoint")
	if !strings.HasPrefix(origin, "127.0.0.1:") || mac.field(t, "endpoint") != local {
		t.Fatal("WireGuard learned unexpected UDP endpoints")
	}
	t.Log("WireGuard handshake and full-MTU datagrams in both directions passed")

	// Interrupt a long poll and both keep-alive connections. A new idle
	// response proves that polling restarted without restarting either peer.
	proxy.waitForIdle(t)
	proxy.server.CloseClientConnections()
	proxy.waitForIdle(t)
	datagram(t, linux, mac)
	datagram(t, mac, linux)
	if linux.field(t, "endpoint") != origin {
		t.Fatal("origin UDP port changed after reconnect")
	}
	t.Log("idle polling, HTTPS reconnect and stable UDP endpoint passed")
	stream(t, mac, linux)
	t.Log("bidirectional TCP transfer through WireGuard passed")

	if duration := os.Getenv("WG_HTTP_SOAK"); duration != "" {
		soak, err := time.ParseDuration(duration)
		check(t, err)
		handshake := mac.field(t, "last_handshake_time_sec")
		pairs := 0
		for end := time.Now().Add(soak); time.Now().Before(end); {
			datagram(t, mac, linux)
			datagram(t, linux, mac)
			pairs++
			time.Sleep(50 * time.Millisecond)
		}
		t.Logf("%d round trips over %s, rekey observed: %t", pairs, soak,
			handshake != mac.field(t, "last_handshake_time_sec"))
	}
}

type peer struct {
	ip    netip.Addr
	key   *ecdh.PrivateKey
	stack *netstack.Net
	udp   net.PacketConn
	dev   *device.Device
}

func newPeer(t *testing.T, ip string) *peer {
	t.Helper()
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	check(t, err)
	addr := netip.MustParseAddr(ip)
	tun, stack, err := netstack.CreateNetTUN([]netip.Addr{addr}, nil, tunnelMTU)
	check(t, err)
	dev := device.NewDevice(tun, conn.NewDefaultBind(), device.NewLogger(device.LogLevelError, ip+" "))
	t.Cleanup(dev.Close)
	udp, err := stack.ListenUDPAddrPort(netip.AddrPortFrom(addr, 9000))
	check(t, err)
	t.Cleanup(func() { udp.Close() })
	return &peer{addr, key, stack, udp, dev}
}

func (p *peer) configure(t *testing.T, remote *peer, endpoint string) {
	t.Helper()
	settings := fmt.Sprintf("private_key=%x\npublic_key=%x\nallowed_ip=%s/32\n",
		p.key.Bytes(), remote.key.PublicKey().Bytes(), remote.ip)
	if endpoint != "" {
		settings += "endpoint=" + endpoint + "\n"
	}
	check(t, p.dev.IpcSet(settings))
	check(t, p.dev.Up())
}

func (p *peer) field(t *testing.T, name string) string {
	t.Helper()
	settings, err := p.dev.IpcGet()
	check(t, err)
	for _, line := range strings.Split(settings, "\n") {
		if value, ok := strings.CutPrefix(line, name+"="); ok {
			return value
		}
	}
	t.Fatalf("no %s on %s", name, p.ip)
	return ""
}

func datagram(t *testing.T, from, to *peer) {
	t.Helper()
	packet := make([]byte, fullPayload)
	_, err := rand.Read(packet)
	check(t, err)
	check(t, to.udp.SetReadDeadline(time.Now().Add(8*time.Second)))
	_, err = from.udp.WriteTo(packet, to.udp.LocalAddr())
	check(t, err)
	received := make([]byte, tunnelMTU)
	n, source, err := to.udp.ReadFrom(received)
	check(t, err)
	if !bytes.Equal(packet, received[:n]) || source.String() != from.udp.LocalAddr().String() {
		t.Fatalf("unexpected packet at %s", to.ip)
	}
}

// Exercise TCP segmentation and acknowledgments inside the tunnel. The
// echo server is reachable only via the in-memory IP stacks.
func stream(t *testing.T, from, to *peer) {
	t.Helper()
	listener, err := to.stack.ListenTCPAddrPort(netip.AddrPortFrom(to.ip, 8080))
	check(t, err)
	server := http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		payload, err := io.ReadAll(r.Body)
		if err != nil {
			t.Errorf("reading TCP payload: %v", err)
			return
		}
		if _, err := w.Write(payload); err != nil {
			t.Errorf("echoing TCP payload: %v", err)
		}
	})}
	go func() {
		if err := server.Serve(listener); err != http.ErrServerClosed {
			t.Errorf("TCP echo server: %v", err)
		}
	}()
	defer server.Close()
	client := http.Client{
		Transport: &http.Transport{DialContext: from.stack.DialContext},
		Timeout:   15 * time.Second,
	}
	defer client.CloseIdleConnections()
	payload := make([]byte, 128*1024)
	_, err = rand.Read(payload)
	check(t, err)
	response, err := client.Post("http://"+listener.Addr().String()+"/echo", "application/octet-stream", bytes.NewReader(payload))
	check(t, err)
	defer response.Body.Close()
	echo, err := io.ReadAll(response.Body)
	check(t, err)
	if !bytes.Equal(payload, echo) {
		t.Fatalf("invalid TCP echo, received %d bytes", len(echo))
	}
}

// Let each adapter ask the OS for a free port, then read the bound address
// from its startup log. This avoids races between reserving and binding a port.
func startAdapter(t *testing.T, ready string, args ...string) string {
	t.Helper()
	if *monitoring {
		args = append(args, "--monitoring")
	}
	cmd := exec.Command(os.Getenv("WG_HTTP_BIN"), args...)
	if *monitoring {
		// Both adapters share stdout with the test runner. Two live displays
		// would reposition the same cursor and overwrite each other's output.
		cmd.Env = append(cmd.Environ(), "TERM=dumb")
		cmd.Stdout = os.Stdout
	}
	logs, err := cmd.StderrPipe()
	check(t, err)
	check(t, cmd.Start())
	address := make(chan string, 1)
	done := make(chan error, 1)
	go func() {
		scanner := bufio.NewScanner(logs)
		for scanner.Scan() {
			line := scanner.Text()
			t.Logf("%s: %s", args[0], line)
			if strings.Contains(line, ready) {
				if _, addr, ok := strings.Cut(line, "local="); ok {
					address <- strings.Fields(addr)[0]
				}
			}
		}
		close(address)
		done <- cmd.Wait()
	}()
	t.Cleanup(func() {
		_ = cmd.Process.Signal(os.Interrupt)
		select {
		case err := <-done:
			if err != nil {
				t.Errorf("%s exited with %v", args[0], err)
			}
		case <-time.After(3 * time.Second):
			_ = cmd.Process.Kill()
			<-done
			t.Errorf("%s failed to shut down promptly", args[0])
		}
	})
	select {
	case addr := <-address:
		if addr == "" {
			t.Fatalf("%s exited during startup", args[0])
		}
		return addr
	case <-time.After(5 * time.Second):
		t.Fatalf("%s did not become ready", args[0])
		return ""
	}
}

func check(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}
