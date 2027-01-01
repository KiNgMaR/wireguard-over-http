package interop

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"errors"
	"math/big"
	"net/http"
	"net/http/httptest"
	"net/http/httputil"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

type testProxy struct {
	server  *httptest.Server
	url, ca string
	idle    chan struct{}
}

func newProxy(t *testing.T, address string) *testProxy {
	t.Helper()
	var delay time.Duration
	if value := os.Getenv("WG_HTTP_RTT"); value != "" {
		rtt, err := time.ParseDuration(value)
		check(t, err)
		delay = rtt / 2
	}
	target, err := url.Parse("http://" + address)
	check(t, err)
	proxy := httputil.NewSingleHostReverseProxy(target)
	proxy.ErrorHandler = func(w http.ResponseWriter, _ *http.Request, err error) {
		if !errors.Is(err, context.Canceled) {
			t.Errorf("origin request failed: %v", err)
			w.WriteHeader(http.StatusBadGateway)
		}
	}
	idle := make(chan struct{}, 1)
	var completedIdle atomic.Bool
	proxy.ModifyResponse = func(r *http.Response) error {
		time.Sleep(delay)
		if r.Request.URL.Path == "/v1/receive" && r.StatusCode == http.StatusNoContent {
			completedIdle.Store(true)
		}
		return nil
	}
	var paths sync.Map
	handler := http.StripPrefix("/wg", proxy)
	server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.TLS.ServerName != "relay.test" || !strings.HasPrefix(r.Host, "relay.test:") ||
			r.Proto != "HTTP/1.1" || r.Method != "POST" {
			t.Errorf("unexpected SNI, Host, protocol or method")
			http.Error(w, "bad request", http.StatusBadRequest)
			return
		}
		if path, _ := paths.LoadOrStore(r.RemoteAddr, r.URL.Path); path != r.URL.Path {
			t.Errorf("upload and download shared a connection")
		}
		if r.URL.Path == "/wg/v1/receive" && completedIdle.Swap(false) {
			// Wait for the NEXT request so closing connections interrupts a poll.
			select {
			case idle <- struct{}{}:
			default:
			}
		}
		time.Sleep(delay)
		handler.ServeHTTP(w, r)
	}))
	cert, ca := certificate(t)
	server.TLS = &tls.Config{Certificates: []tls.Certificate{cert}}
	server.StartTLS()
	t.Cleanup(server.Close)
	return &testProxy{server, strings.Replace(server.URL, "127.0.0.1", "relay.test", 1) + "/wg", ca, idle}
}

func (p *testProxy) waitForIdle(t *testing.T) {
	t.Helper()
	select {
	case <-p.idle:
	case <-time.After(5 * time.Second):
		t.Fatal("no successful idle poll")
	}
}

// Use an ephemeral CA and a reserved .test hostname. No certificate needs
// to be installed in the system trust store or resolved using external DNS.
func certificate(t *testing.T) (tls.Certificate, string) {
	t.Helper()
	public, key, err := ed25519.GenerateKey(rand.Reader)
	check(t, err)
	ca := &x509.Certificate{
		SerialNumber: big.NewInt(1),
		Subject:      pkix.Name{CommonName: "wg-http test CA"},
		NotBefore:    time.Now().Add(-time.Hour), NotAfter: time.Now().Add(time.Hour),
		IsCA: true, BasicConstraintsValid: true, KeyUsage: x509.KeyUsageCertSign,
	}
	root, err := x509.CreateCertificate(rand.Reader, ca, ca, public, key)
	check(t, err)
	path := filepath.Join(t.TempDir(), "ca.pem")
	check(t, os.WriteFile(path, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: root}), 0600))
	public, serverKey, err := ed25519.GenerateKey(rand.Reader)
	check(t, err)
	leaf := &x509.Certificate{
		SerialNumber: big.NewInt(2),
		DNSNames:     []string{"relay.test"},
		NotBefore:    ca.NotBefore, NotAfter: ca.NotAfter,
		ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}
	der, err := x509.CreateCertificate(rand.Reader, leaf, ca, public, key)
	check(t, err)
	return tls.Certificate{Certificate: [][]byte{der}, PrivateKey: serverKey}, path
}
