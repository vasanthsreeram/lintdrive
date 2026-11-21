// LintDrive metadata RPC: sign-in and encryption (added by LintDrive's
// nfs/build.sh into pkg/meta beside meta_rpc.go).
//
// Every ldrpc connection is TLS. Right after the handshake the client sends
// its LintDrive device session token (the bearer token `lintdrive-connect`
// gets from the portal, in LINTDRIVE_SESSION_TOKEN) and the server asks the
// portal whose token it is (GET /api/device/identity). The server serves one
// volume owned by one portal account; a token of any other account, an
// unknown, expired or revoked token, or no token is refused before any
// metadata request is read. The server asks the portal again every
// recheck interval for each open connection and closes it once the token
// stops working, so revoking a device in the portal cuts it off.

package meta

import (
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/rpc"
	"os"
	"strings"
	"sync"
	"time"
)

const (
	rpcHello          = "LDRPC1 "
	rpcHelloTimeout   = 10 * time.Second
	rpcOperatorScope  = "operator"
	rpcTokenEnv       = "LINTDRIVE_SESSION_TOKEN"
	rpcCAEnv          = "LDRPC_CA_FILE"
	rpcServerNameEnv  = "LDRPC_SERVER_NAME"
	rpcMaxHelloLength = 256
)

// RPCAuth is what ServeRPC needs to accept a connection: its TLS
// certificate, a way to check tokens and the account whose volume this is.
type RPCAuth struct {
	TLS     *tls.Config
	Verify  TokenVerifier
	Account string        // portal account id, or "operator" for the operator's volumes
	Recheck time.Duration // how often an open connection's token is checked again
}

// TokenVerifier returns the account a device token belongs to, errRPCDenied
// for a token that is not (or no longer) valid, or another error when it
// could not tell (the connection is then refused too).
type TokenVerifier interface {
	Account(token string) (string, error)
}

var errRPCDenied = errors.New("device token not accepted")

func validRPCToken(token string) bool {
	if len(token) != 64 {
		return false
	}
	for _, c := range token {
		if !(c >= '0' && c <= '9' || c >= 'a' && c <= 'f' || c >= 'A' && c <= 'F') {
			return false
		}
	}
	return true
}

// PortalVerifier asks the LintDrive portal whose a token is. Answers are
// kept for TTL, so a revoked token keeps working for at most TTL plus the
// server's recheck interval.
type PortalVerifier struct {
	URL    string // portal origin, e.g. http://127.0.0.1:8787
	TTL    time.Duration
	Client *http.Client

	mu    sync.Mutex
	known map[[32]byte]portalAnswer
}

type portalAnswer struct {
	account string
	until   time.Time
}

func NewPortalVerifier(url string, ttl time.Duration) *PortalVerifier {
	return &PortalVerifier{
		URL:    strings.TrimRight(url, "/"),
		TTL:    ttl,
		Client: &http.Client{Timeout: 10 * time.Second},
		known:  map[[32]byte]portalAnswer{},
	}
}

func (p *PortalVerifier) Account(token string) (string, error) {
	if !validRPCToken(token) {
		return "", errRPCDenied
	}
	key := sha256.Sum256([]byte(token))
	now := time.Now()
	p.mu.Lock()
	if a, ok := p.known[key]; ok && now.Before(a.until) {
		p.mu.Unlock()
		return a.account, nil
	}
	delete(p.known, key)
	p.mu.Unlock()

	req, err := http.NewRequest("GET", p.URL+"/api/device/identity", nil)
	if err != nil {
		return "", err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := p.Client.Do(req)
	if err != nil {
		return "", fmt.Errorf("ask the portal: %w", err)
	}
	defer resp.Body.Close()
	switch resp.StatusCode {
	case http.StatusOK:
	case http.StatusUnauthorized, http.StatusForbidden:
		return "", errRPCDenied
	default:
		return "", fmt.Errorf("portal answered %s", resp.Status)
	}
	var body struct {
		AccountID *string `json:"account_id"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, 4096)).Decode(&body); err != nil {
		return "", fmt.Errorf("portal answer: %w", err)
	}
	account := rpcOperatorScope
	if body.AccountID != nil {
		account = *body.AccountID
	}
	p.mu.Lock()
	p.known[key] = portalAnswer{account, now.Add(p.TTL)}
	p.mu.Unlock()
	return account, nil
}

// check reports why a token may not use this server's volume, or nil.
func (a *RPCAuth) check(token string) error {
	account, err := a.Verify.Account(token)
	if err != nil {
		return err
	}
	if account != a.Account {
		return fmt.Errorf("this device's account cannot use this volume")
	}
	return nil
}

// accept runs the TLS handshake and the sign-in on a new connection and
// returns the token it signed in with.
func (a *RPCAuth) accept(raw net.Conn) (net.Conn, string, error) {
	_ = raw.SetDeadline(time.Now().Add(rpcHelloTimeout))
	conn := tls.Server(raw, a.TLS)
	if err := conn.Handshake(); err != nil {
		return nil, "", fmt.Errorf("tls: %w", err)
	}
	line, err := readRPCLine(conn)
	if err != nil {
		return nil, "", err
	}
	token, ok := strings.CutPrefix(line, rpcHello)
	if !ok {
		_, _ = io.WriteString(conn, "DENIED sign in first\n")
		return nil, "", errors.New("no sign-in")
	}
	if err := a.check(token); err != nil {
		reason := "device token not accepted"
		if !errors.Is(err, errRPCDenied) {
			reason = err.Error()
		}
		_, _ = io.WriteString(conn, "DENIED "+reason+"\n")
		return nil, "", err
	}
	if _, err := io.WriteString(conn, "OK\n"); err != nil {
		return nil, "", err
	}
	_ = raw.SetDeadline(time.Time{})
	return conn, token, nil
}

// watchToken closes conn once its token stops being accepted.
func (a *RPCAuth) watchToken(conn net.Conn, token string, closed <-chan struct{}) {
	every := a.Recheck
	if every <= 0 {
		every = 15 * time.Second
	}
	t := time.NewTicker(every)
	defer t.Stop()
	for {
		select {
		case <-closed:
			return
		case <-t.C:
			if err := a.check(token); err != nil {
				logger.Warnf("metadata server: closing %s: %s", conn.RemoteAddr(), err)
				_ = conn.Close()
				return
			}
		}
	}
}

// readRPCLine reads one short line without reading past it.
func readRPCLine(r io.Reader) (string, error) {
	var b [1]byte
	var line []byte
	for len(line) < rpcMaxHelloLength {
		if _, err := io.ReadFull(r, b[:]); err != nil {
			return "", err
		}
		if b[0] == '\n' {
			return string(line), nil
		}
		line = append(line, b[0])
	}
	return "", errors.New("sign-in line too long")
}

// serveAuthed answers one connection after it signed in.
func serveAuthed(s *rpc.Server, a *RPCAuth, raw net.Conn) {
	conn, token, err := a.accept(raw)
	if err != nil {
		logger.Warnf("metadata server: refused %s: %s", raw.RemoteAddr(), err)
		_ = raw.Close()
		return
	}
	closed := make(chan struct{})
	go a.watchToken(conn, token, closed)
	s.ServeConn(conn)
	close(closed)
}

// ------------------------------------------------------------ client side

// rpcDialer holds what a client needs to reach the server: the TLS settings
// and the device token, read from the environment when the client starts.
type rpcDialer struct {
	addr  string
	tls   *tls.Config
	token string
}

func newRPCDialer(addr string) (*rpcDialer, error) {
	token := os.Getenv(rpcTokenEnv)
	if token == "" {
		return nil, fmt.Errorf("set %s to this device's LintDrive session token (lintdrive-connect connect -- COMMAND does this)", rpcTokenEnv)
	}
	host, _, err := net.SplitHostPort(addr)
	if err != nil {
		return nil, err
	}
	conf := &tls.Config{MinVersion: tls.VersionTLS13, ServerName: host}
	if name := os.Getenv(rpcServerNameEnv); name != "" {
		conf.ServerName = name
	}
	if file := os.Getenv(rpcCAEnv); file != "" {
		pem, err := os.ReadFile(file)
		if err != nil {
			return nil, err
		}
		pool := x509.NewCertPool()
		if !pool.AppendCertsFromPEM(pem) {
			return nil, fmt.Errorf("%s: no certificates in %s", rpcCAEnv, file)
		}
		conf.RootCAs = pool
	}
	return &rpcDialer{addr: addr, tls: conf, token: token}, nil
}

// dial connects, checks the server's certificate and signs in.
func (d *rpcDialer) dial() (*rpc.Client, error) {
	raw, err := net.DialTimeout("tcp", d.addr, rpcHelloTimeout)
	if err != nil {
		return nil, err
	}
	if tc, ok := raw.(*net.TCPConn); ok {
		_ = tc.SetNoDelay(true)
		_ = tc.SetKeepAlive(true)
		_ = tc.SetKeepAlivePeriod(15 * time.Second)
	}
	_ = raw.SetDeadline(time.Now().Add(rpcHelloTimeout))
	conn := tls.Client(raw, d.tls)
	fail := func(err error) (*rpc.Client, error) {
		_ = raw.Close()
		return nil, err
	}
	if err := conn.Handshake(); err != nil {
		return fail(err)
	}
	if _, err := io.WriteString(conn, rpcHello+d.token+"\n"); err != nil {
		return fail(err)
	}
	line, err := readRPCLine(conn)
	if err != nil {
		return fail(fmt.Errorf("sign in: %w", err))
	}
	if line != "OK" {
		return fail(fmt.Errorf("metadata server refused this device: %s", strings.TrimPrefix(line, "DENIED ")))
	}
	_ = raw.SetDeadline(time.Time{})
	return rpc.NewClient(conn), nil
}
