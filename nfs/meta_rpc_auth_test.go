// Copied into JuiceFS's pkg/meta by nfs/build.sh. Run with:
//   go test -race -run TestRPC ./pkg/meta/

package meta

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/hex"
	"encoding/pem"
	"io"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"net/rpc"
	"os"
	"path"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"
)

// testPortal stands in for the portal's GET /api/device/identity: tokens
// map to an account ("" = operator); anything else is 401, as the portal
// answers for unknown, expired and revoked tokens.
type testPortal struct {
	mu     sync.Mutex
	tokens map[string]*string
	asked  atomic.Int64
	srv    *httptest.Server
}

func newTestPortal(t *testing.T) *testPortal {
	p := &testPortal{tokens: map[string]*string{}}
	p.srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		p.asked.Add(1)
		token, ok := strings.CutPrefix(r.Header.Get("Authorization"), "Bearer ")
		p.mu.Lock()
		account, known := p.tokens[token]
		p.mu.Unlock()
		if r.URL.Path != "/api/device/identity" || !ok || !known {
			w.WriteHeader(http.StatusUnauthorized)
			_, _ = io.WriteString(w, `{"error":"device_sign_in_required"}`)
			return
		}
		if account == nil {
			_, _ = io.WriteString(w, `{"account_id":null}`)
		} else {
			_, _ = io.WriteString(w, `{"account_id":"`+*account+`"}`)
		}
	}))
	t.Cleanup(p.srv.Close)
	return p
}

// issue makes a new device token for account ("" for an operator device).
func (p *testPortal) issue(account string) string {
	b := make([]byte, 32)
	_, _ = rand.Read(b)
	token := hex.EncodeToString(b)
	var a *string
	if account != "" {
		a = &account
	}
	p.mu.Lock()
	p.tokens[token] = a
	p.mu.Unlock()
	return token
}

func (p *testPortal) revoke(token string) {
	p.mu.Lock()
	delete(p.tokens, token)
	p.mu.Unlock()
}

// testTLS makes a throwaway CA and a server certificate for 127.0.0.1 and
// "localhost" in memory; the CA's PEM goes to a temp file for LDRPC_CA_FILE.
func testTLS(t *testing.T) (*tls.Config, string) {
	caKey, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	caTmpl := &x509.Certificate{
		SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: "ldrpc test CA"},
		NotBefore: time.Now().Add(-time.Hour), NotAfter: time.Now().Add(time.Hour),
		IsCA: true, BasicConstraintsValid: true, KeyUsage: x509.KeyUsageCertSign,
	}
	caDER, err := x509.CreateCertificate(rand.Reader, caTmpl, caTmpl, &caKey.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	ca, _ := x509.ParseCertificate(caDER)
	key, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(2), Subject: pkix.Name{CommonName: "ldrpc test server"},
		NotBefore: time.Now().Add(-time.Hour), NotAfter: time.Now().Add(time.Hour),
		IPAddresses: []net.IP{net.ParseIP("127.0.0.1")}, DNSNames: []string{"localhost"},
		ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}, KeyUsage: x509.KeyUsageDigitalSignature,
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, ca, &key.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	caFile := path.Join(t.TempDir(), "ca.pem")
	if err := os.WriteFile(caFile, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: caDER}), 0o600); err != nil {
		t.Fatal(err)
	}
	conf := &tls.Config{
		Certificates: []tls.Certificate{{Certificate: [][]byte{der}, PrivateKey: key}},
		MinVersion:   tls.VersionTLS13,
	}
	return conf, caFile
}

// rpcAuthServer starts a metadata server on a fresh SQLite volume owned by
// account, with TLS and sign-in, and returns it with its address.
func rpcAuthServer(t *testing.T, account string, recheck time.Duration) (*dbMeta, *testPortal, string) {
	sm, err := newSQLMeta("sqlite3", path.Join(t.TempDir(), "rpc.db"), testConfig())
	if err != nil {
		t.Fatalf("create meta: %s", err)
	}
	if err := sm.Init(testFormat(), true); err != nil {
		t.Fatalf("init: %s", err)
	}
	server := sm.(*dbMeta)
	server.OnMsg(DeleteSlice, func(args ...interface{}) error { return nil })
	if err := server.NewSession(true); err != nil {
		t.Fatalf("server session: %s", err)
	}
	portal := newTestPortal(t)
	conf, caFile := testTLS(t)
	t.Setenv(rpcCAEnv, caFile)
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	auth := &RPCAuth{TLS: conf, Verify: NewPortalVerifier(portal.srv.URL, recheck), Account: account, Recheck: recheck}
	go func() { _ = ServeRPC(server, l, auth) }()
	t.Cleanup(func() { _ = l.Close(); _ = server.CloseSession() })
	return server, portal, l.Addr().String()
}

// rpcClient signs in to addr with token and opens a session.
func rpcClient(t *testing.T, addr, token string) Meta {
	t.Helper()
	t.Setenv(rpcTokenEnv, token)
	conf := testConfig()
	conf.NoBGJob = true
	m, err := newRPCMeta("ldrpc", addr, conf)
	if err != nil {
		t.Fatalf("connect: %s", err)
	}
	if _, err := m.Load(true); err != nil {
		t.Fatalf("load: %s", err)
	}
	if err := m.NewSession(true); err != nil {
		t.Fatalf("session: %s", err)
	}
	t.Cleanup(func() { _ = m.CloseSession() })
	return m
}

func dialWith(t *testing.T, addr, token string) error {
	t.Helper()
	t.Setenv(rpcTokenEnv, token)
	d, err := newRPCDialer(addr)
	if err != nil {
		return err
	}
	c, err := d.dial()
	if err == nil {
		c.Close()
	}
	return err
}

func TestRPCAuthRefusals(t *testing.T) {
	server, portal, addr := rpcAuthServer(t, "acct-a", time.Minute)
	good := portal.issue("acct-a")
	if err := dialWith(t, addr, good); err != nil {
		t.Fatalf("valid token refused: %s", err)
	}
	// operations work with the valid token
	m := rpcClient(t, addr, good)
	var ino Ino
	if st := m.Mkdir(Background(), RootInode, "ok", 0755, 022, 0, &ino, &Attr{}); st != 0 {
		t.Fatalf("mkdir with valid token: %s", st)
	}

	cases := map[string]string{
		"no token":           "",
		"malformed token":    "not-a-token",
		"unknown token":      strings.Repeat("ab", 32),
		"other account":      portal.issue("acct-b"),
		"operator on tenant": portal.issue(""),
	}
	expired := portal.issue("acct-a")
	portal.revoke(expired) // the portal answers 401 for expired and revoked tokens alike
	cases["expired or revoked token"] = expired
	for name, token := range cases {
		if err := dialWith(t, addr, token); err == nil {
			t.Errorf("%s: connection accepted", name)
		} else {
			t.Logf("%s: refused: %s", name, err)
		}
	}

	// a signed-in-looking client that skips the hello gets nothing served
	raw, err := tls.Dial("tcp", addr, &tls.Config{InsecureSkipVerify: true})
	if err != nil {
		t.Fatal(err)
	}
	c := rpc.NewClient(raw)
	var resp RPCResp
	if err := c.Call("M.Do", &RPCReq{Op: "doLoad"}, &resp); err == nil {
		t.Errorf("request without sign-in answered")
	}
	c.Close()

	// plaintext: the server only speaks TLS
	plain, err := net.Dial("tcp", addr)
	if err != nil {
		t.Fatal(err)
	}
	pc := rpc.NewClient(plain)
	resp = RPCResp{}
	if err := pc.Call("M.Do", &RPCReq{Op: "doLoad"}, &resp); err == nil || len(resp.Bytes) > 0 {
		t.Errorf("plaintext request answered: %v", err)
	} else {
		t.Logf("plaintext: refused: %s", err)
	}
	pc.Close()

	// a client that does not trust the server's certificate does not sign in
	t.Setenv(rpcCAEnv, "")
	if err := dialWith(t, addr, good); err == nil {
		t.Errorf("client accepted an untrusted certificate")
	}

	// and the volume is unchanged by the refused connections
	var entries []*Entry
	if st := server.Readdir(Background(), RootInode, 0, &entries); st != 0 || len(entries) != 3 {
		t.Fatalf("root after refusals: %s %d entries", st, len(entries))
	}
}

func TestRPCAuthServerNeedsAuth(t *testing.T) {
	sm, err := newSQLMeta("sqlite3", path.Join(t.TempDir(), "rpc.db"), testConfig())
	if err != nil {
		t.Fatal(err)
	}
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer l.Close()
	conf, _ := testTLS(t)
	for name, auth := range map[string]*RPCAuth{
		"nil":        nil,
		"no tls":     {Verify: NewPortalVerifier("http://127.0.0.1:1", time.Second), Account: "a"},
		"no verify":  {TLS: conf, Account: "a"},
		"no account": {TLS: conf, Verify: NewPortalVerifier("http://127.0.0.1:1", time.Second)},
	} {
		if err := ServeRPC(sm, l, auth); err == nil || strings.Contains(err.Error(), "closed") {
			t.Errorf("%s: served without auth: %v", name, err)
		}
	}
}

func TestRPCAuthRevokedConnectionClosed(t *testing.T) {
	_, portal, addr := rpcAuthServer(t, rpcOperatorScope, 200*time.Millisecond)
	token := portal.issue("")
	m := rpcClient(t, addr, token)
	ctx := Background()
	var ino Ino
	if st := m.Mkdir(ctx, RootInode, "before", 0755, 022, 0, &ino, &Attr{}); st != 0 {
		t.Fatalf("mkdir before revoke: %s", st)
	}
	portal.revoke(token)
	time.Sleep(time.Second) // recheck interval + verifier cache
	if st := m.Mkdir(ctx, RootInode, "after", 0755, 022, 0, &ino, &Attr{}); st == 0 {
		t.Fatalf("mkdir after revoke succeeded")
	}
	if err := dialWith(t, addr, token); err == nil {
		t.Fatalf("revoked token signed in again")
	}
}

// pausableProxy forwards TCP to target until paused; while paused it holds
// the connections open and drops what arrives, like a link that loses
// packets without resetting (the EU stall's symptom: the reply never came).
type pausableProxy struct {
	l      net.Listener
	paused atomic.Bool
}

func newPausableProxy(t *testing.T, target string) *pausableProxy {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	p := &pausableProxy{l: l}
	t.Cleanup(func() { l.Close() })
	go func() {
		for {
			c, err := l.Accept()
			if err != nil {
				return
			}
			s, err := net.Dial("tcp", target)
			if err != nil {
				c.Close()
				continue
			}
			pipe := func(dst, src net.Conn) {
				buf := make([]byte, 32<<10)
				for {
					n, err := src.Read(buf)
					if err != nil {
						dst.Close()
						return
					}
					if !p.paused.Load() {
						if _, err := dst.Write(buf[:n]); err != nil {
							src.Close()
							return
						}
					}
				}
			}
			go pipe(s, c)
			go pipe(c, s)
		}
	}()
	return p
}

// TestRPCCallTimeout: a request whose reply never arrives fails after the
// call timeout instead of hanging, and the client then reconnects. Without
// the timeout this test hangs until go test's deadline.
func TestRPCCallTimeout(t *testing.T) {
	_, portal, addr := rpcAuthServer(t, rpcOperatorScope, time.Minute)
	proxy := newPausableProxy(t, addr)
	old := rpcCallTimeout
	rpcCallTimeout = time.Second
	t.Cleanup(func() { rpcCallTimeout = old })
	t.Setenv(rpcServerNameEnv, "127.0.0.1")
	m := rpcClient(t, proxy.l.Addr().String(), portal.issue(""))
	ctx := Background()
	var ino Ino
	if st := m.Mkdir(ctx, RootInode, "a", 0755, 022, 0, &ino, &Attr{}); st != 0 {
		t.Fatalf("mkdir: %s", st)
	}
	proxy.paused.Store(true)
	t0 := time.Now()
	st := m.Mkdir(ctx, RootInode, "b", 0755, 022, 0, &ino, &Attr{})
	if st != syscall.EIO {
		t.Fatalf("mkdir with lost reply: %s", st)
	}
	if d := time.Since(t0); d > 5*time.Second {
		t.Fatalf("lost reply took %s to fail", d)
	}
	proxy.paused.Store(false)
	// the next request uses a new connection
	if st := m.Mkdir(ctx, RootInode, "c", 0755, 022, 0, &ino, &Attr{}); st != 0 {
		t.Fatalf("mkdir after reconnect: %s", st)
	}
}

// TestRPCErrnoWire: error numbers cross between platforms in Linux numbering
// (a Mac client of a Linux server got EDESTADDRREQ for ENOTEMPTY before).
func TestRPCErrnoWire(t *testing.T) {
	for _, e := range []syscall.Errno{syscall.ENOENT, syscall.EEXIST, syscall.ENOTDIR, syscall.EISDIR, syscall.EACCES,
		syscall.EPERM, syscall.EINVAL, syscall.ENOSPC, syscall.EROFS, syscall.EXDEV, syscall.EIO, syscall.EAGAIN,
		syscall.ENOTEMPTY, syscall.ENAMETOOLONG, syscall.ELOOP, ENOATTR, syscall.ENOTSUP, syscall.ETIMEDOUT, syscall.EDQUOT} {
		if got := nativeErrno(wireErrno(e)); got != e {
			t.Errorf("%v (%d) came back as %v", e, e, got)
		}
	}
	if w := wireErrno(syscall.ENOTEMPTY); w != 39 {
		t.Errorf("ENOTEMPTY on the wire is %d, want Linux's 39", w)
	}
	if e := nativeErrno(39); e != syscall.ENOTEMPTY {
		t.Errorf("wire 39 is %v here, want ENOTEMPTY", e)
	}
}
