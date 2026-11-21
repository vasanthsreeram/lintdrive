package meta

import (
	"bytes"
	"context"
	"crypto/sha256"
	"crypto/subtle"
	"database/sql"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	_ "github.com/mattn/go-sqlite3"
)

// mockD1Worker implements the exact workers/d1-meta HTTP protocol backed by
// SQLite so we can run JuiceFS's full testTKV and testMeta suites in-process.
type mockD1Worker struct {
	mu             sync.Mutex
	db             *sql.DB
	token          string
	bookmarkSeq    atomic.Int64
	lastConstraint string
	readCount      atomic.Int64
	writeCount     atomic.Int64
	lookupCount    atomic.Int64
	readdirCount   atomic.Int64
}

func newMockD1Worker(t *testing.T, token string) (*mockD1Worker, *httptest.Server) {
	t.Helper()
	db, err := sql.Open("sqlite3", "file::memory:?cache=shared")
	if err != nil {
		t.Fatalf("open sqlite: %v", err)
	}
	db.SetMaxOpenConns(1)
	m := &mockD1Worker{db: db, token: token}
	srv := httptest.NewServer(m)
	t.Cleanup(func() {
		srv.Close()
		_ = db.Close()
	})
	return m, srv
}

func (m *mockD1Worker) checkAuth(r *http.Request) bool {
	h := r.Header.Get("Authorization")
	if !strings.HasPrefix(h, "Bearer ") {
		return false
	}
	a := sha256.Sum256([]byte(strings.TrimPrefix(h, "Bearer ")))
	b := sha256.Sum256([]byte(m.token))
	return subtle.ConstantTimeCompare(a[:], b[:]) == 1
}

func (m *mockD1Worker) writeHeaders(w http.ResponseWriter, r *http.Request, primary bool) {
	mode := r.Header.Get("X-D1-Mode")
	consistency := r.Header.Get("X-D1-Consistency")
	bm := r.Header.Get("X-D1-Bookmark")
	constraint := "first-unconstrained"
	if primary || mode == "write" || consistency == "strong" {
		constraint = "first-primary"
	} else if consistency == "session" && bm != "" {
		constraint = bm
	}
	m.mu.Lock()
	m.lastConstraint = constraint
	m.mu.Unlock()

	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("X-D1-Sessions", "native")
	w.Header().Set("X-Worker-Colo", "TEST")
	if primary || constraint == "first-primary" {
		w.Header().Set("X-D1-Served-By-Primary", "true")
		w.Header().Set("X-D1-Served-By-Region", "APAC")
	} else {
		w.Header().Set("X-D1-Served-By-Primary", "false")
		w.Header().Set("X-D1-Served-By-Region", "WEUR")
	}
	w.Header().Set("X-D1-Bookmark", fmt.Sprintf("bm-%d", m.bookmarkSeq.Load()))
}

func (m *mockD1Worker) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if !m.checkAuth(r) {
		http.Error(w, `{"error":"unauthorized"}`, http.StatusUnauthorized)
		return
	}
	opPath := r.URL.Path
	if strings.HasPrefix(opPath, "/db/") {
		rest := strings.TrimPrefix(opPath, "/db/")
		if idx := strings.IndexByte(rest, '/'); idx >= 0 {
			opPath = rest[idx:]
		}
	}

	m.mu.Lock()
	defer m.mu.Unlock()

	switch opPath {
	case "/v1/init":
		m.writeCount.Add(1)
		_, err := m.db.Exec(`
			CREATE TABLE IF NOT EXISTS jfs_kv (
				k TEXT PRIMARY KEY,
				v TEXT NOT NULL,
				ver INTEGER NOT NULL DEFAULT 1
			) WITHOUT ROWID;
			CREATE TABLE IF NOT EXISTS jfs_occ (
				id INTEGER PRIMARY KEY CHECK (id = 0)
			);
		`)
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		m.bookmarkSeq.Add(1)
		m.mu.Unlock()
		m.writeHeaders(w, r, true)
		m.mu.Lock()
		_, _ = w.Write([]byte(`{"ok":true}`))

	case "/v1/get":
		m.readCount.Add(1)
		var req struct {
			K string `json:"k"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		var v string
		var ver int64
		err := m.db.QueryRow("SELECT v, ver FROM jfs_kv WHERE k = ?", req.K).Scan(&v, &ver)
		m.mu.Unlock()
		m.writeHeaders(w, r, false)
		m.mu.Lock()
		if errors.Is(err, sql.ErrNoRows) {
			_ = json.NewEncoder(w).Encode(map[string]any{"found": false, "ver": 0})
			return
		}
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"found": true, "v": v, "ver": ver})

	case "/v1/gets":
		m.readCount.Add(1)
		var req struct {
			Keys []string `json:"keys"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		items := make(map[string]map[string]any, len(req.Keys))
		for _, k := range req.Keys {
			var v string
			var ver int64
			if err := m.db.QueryRow("SELECT v, ver FROM jfs_kv WHERE k = ?", k).Scan(&v, &ver); err == nil {
				items[k] = map[string]any{"v": v, "ver": ver}
			}
		}
		m.mu.Unlock()
		m.writeHeaders(w, r, false)
		m.mu.Lock()
		_ = json.NewEncoder(w).Encode(map[string]any{"items": items})

	case "/v1/scan":
		m.readCount.Add(1)
		var req struct {
			Begin    string `json:"begin"`
			End      string `json:"end"`
			After    string `json:"after"`
			KeysOnly bool   `json:"keys_only"`
			Limit    int    `json:"limit"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		if req.Limit <= 0 {
			req.Limit = 1000
		}
		var clauses []string
		var args []any
		if req.After != "" {
			clauses = append(clauses, "k > ?")
			args = append(args, req.After)
		} else if req.Begin != "" {
			clauses = append(clauses, "k >= ?")
			args = append(args, req.Begin)
		}
		if req.End != "" {
			clauses = append(clauses, "k < ?")
			args = append(args, req.End)
		}
		where := ""
		if len(clauses) > 0 {
			where = "WHERE " + strings.Join(clauses, " AND ")
		}
		args = append(args, req.Limit+1)
		rows, err := m.db.Query("SELECT k, v, ver FROM jfs_kv "+where+" ORDER BY k ASC LIMIT ?", args...)
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		defer rows.Close()
		var items []map[string]any
		for rows.Next() {
			var k, v string
			var ver int64
			if err := rows.Scan(&k, &v, &ver); err != nil {
				http.Error(w, err.Error(), http.StatusInternalServerError)
				return
			}
			if req.KeysOnly {
				items = append(items, map[string]any{"k": k, "ver": ver})
			} else {
				items = append(items, map[string]any{"k": k, "v": v, "ver": ver})
			}
		}
		hasMore := len(items) > req.Limit
		if hasMore {
			items = items[:req.Limit]
		}
		m.mu.Unlock()
		m.writeHeaders(w, r, false)
		m.mu.Lock()
		_ = json.NewEncoder(w).Encode(map[string]any{"items": items, "has_more": hasMore})

	case "/v1/exist":
		m.readCount.Add(1)
		var req struct {
			Begin string `json:"begin"`
			End   string `json:"end"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		var clauses []string
		var args []any
		if req.Begin != "" {
			clauses = append(clauses, "k >= ?")
			args = append(args, req.Begin)
		}
		if req.End != "" {
			clauses = append(clauses, "k < ?")
			args = append(args, req.End)
		}
		where := ""
		if len(clauses) > 0 {
			where = "WHERE " + strings.Join(clauses, " AND ")
		}
		var k string
		var ver int64
		err := m.db.QueryRow("SELECT k, ver FROM jfs_kv "+where+" ORDER BY k ASC LIMIT 1", args...).Scan(&k, &ver)
		m.mu.Unlock()
		m.writeHeaders(w, r, false)
		m.mu.Lock()
		if errors.Is(err, sql.ErrNoRows) {
			_ = json.NewEncoder(w).Encode(map[string]any{"exists": false})
			return
		}
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"exists": true, "k": k, "ver": ver})

	case "/v1/lookup":
		m.readCount.Add(1)
		m.lookupCount.Add(1)
		var req struct {
			EntryKey  string `json:"entry_key"`
			KeyPrefix string `json:"key_prefix"`
			WantAttr  bool   `json:"want_attr"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		var entryVal string
		var entryVer int64
		err := m.db.QueryRow("SELECT v, ver FROM jfs_kv WHERE k = ?", req.EntryKey).Scan(&entryVal, &entryVer)
		m.mu.Unlock()
		m.writeHeaders(w, r, false)
		m.mu.Lock()
		if errors.Is(err, sql.ErrNoRows) {
			_ = json.NewEncoder(w).Encode(map[string]any{"found": false, "entry_ver": 0})
			return
		}
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		resp := map[string]any{"found": true, "entry": entryVal, "entry_ver": entryVer}
		if req.WantAttr {
			if raw, decErr := base64.StdEncoding.DecodeString(entryVal); decErr == nil && len(raw) >= 9 {
				ino := binary.BigEndian.Uint64(raw[1:9])
				var le [8]byte
				binary.LittleEndian.PutUint64(le[:], ino)
				inodeKey := req.KeyPrefix + "41" + strings.ToUpper(hex.EncodeToString(le[:])) + "49"
				var attrVal string
				var attrVer int64
				if err := m.db.QueryRow("SELECT v, ver FROM jfs_kv WHERE k = ?", inodeKey).Scan(&attrVal, &attrVer); err == nil {
					resp["attr"] = attrVal
					resp["attr_ver"] = attrVer
				}
			}
		}
		_ = json.NewEncoder(w).Encode(resp)

	case "/v1/readdir":
		m.readCount.Add(1)
		m.readdirCount.Add(1)
		var req struct {
			Begin     string `json:"begin"`
			End       string `json:"end"`
			KeyPrefix string `json:"key_prefix"`
			WantAttr  bool   `json:"want_attr"`
			Limit     int    `json:"limit"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		q := "SELECT k, v, ver FROM jfs_kv WHERE k >= ? AND k < ? ORDER BY k ASC"
		args := []any{req.Begin, req.End}
		if req.Limit > 0 {
			q += " LIMIT ?"
			args = append(args, req.Limit)
		}
		rows, err := m.db.Query(q, args...)
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		type rawEntry struct {
			k, v string
			ver  int64
		}
		var list []rawEntry
		for rows.Next() {
			var re rawEntry
			if err := rows.Scan(&re.k, &re.v, &re.ver); err != nil {
				rows.Close()
				http.Error(w, err.Error(), http.StatusInternalServerError)
				return
			}
			list = append(list, re)
		}
		rows.Close()

		entries := make([]map[string]any, 0, len(list))
		for _, re := range list {
			item := map[string]any{"k": re.k, "v": re.v, "ver": re.ver}
			if req.WantAttr {
				if raw, decErr := base64.StdEncoding.DecodeString(re.v); decErr == nil && len(raw) >= 9 {
					ino := binary.BigEndian.Uint64(raw[1:9])
					var le [8]byte
					binary.LittleEndian.PutUint64(le[:], ino)
					inodeKey := req.KeyPrefix + "41" + strings.ToUpper(hex.EncodeToString(le[:])) + "49"
					var attrVal string
					if err := m.db.QueryRow("SELECT v FROM jfs_kv WHERE k = ?", inodeKey).Scan(&attrVal); err == nil {
						item["attr"] = attrVal
					}
				}
			}
			entries = append(entries, item)
		}
		m.mu.Unlock()
		m.writeHeaders(w, r, false)
		m.mu.Lock()
		_ = json.NewEncoder(w).Encode(map[string]any{"entries": entries})

	case "/v1/txn":
		m.writeCount.Add(1)
		var req struct {
			Observed []struct {
				K   string `json:"k"`
				Ver int64  `json:"ver"`
			} `json:"observed"`
			Ops []struct {
				Op string `json:"op"`
				K  string `json:"k"`
				V  string `json:"v"`
			} `json:"ops"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		tx, err := m.db.Begin()
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		for _, obs := range req.Observed {
			if obs.Ver == 0 {
				if _, err := tx.Exec("INSERT INTO jfs_occ (id) SELECT 1 FROM jfs_kv WHERE k = ? LIMIT 1", obs.K); err != nil {
					_ = tx.Rollback()
					m.mu.Unlock()
					m.writeHeaders(w, r, true)
					m.mu.Lock()
					w.WriteHeader(http.StatusConflict)
					_, _ = w.Write([]byte(`{"error":"conflict"}`))
					return
				}
			} else {
				if _, err := tx.Exec("INSERT INTO jfs_occ (id) SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM jfs_kv WHERE k = ? AND ver = ?)", obs.K, obs.Ver); err != nil {
					_ = tx.Rollback()
					m.mu.Unlock()
					m.writeHeaders(w, r, true)
					m.mu.Lock()
					w.WriteHeader(http.StatusConflict)
					_, _ = w.Write([]byte(`{"error":"conflict"}`))
					return
				}
			}
		}
		for _, op := range req.Ops {
			if op.Op == "del" {
				if _, err := tx.Exec("DELETE FROM jfs_kv WHERE k = ?", op.K); err != nil {
					_ = tx.Rollback()
					http.Error(w, err.Error(), http.StatusInternalServerError)
					return
				}
			} else {
				if _, err := tx.Exec("INSERT INTO jfs_kv (k, v, ver) VALUES (?, ?, 1) ON CONFLICT(k) DO UPDATE SET v = excluded.v, ver = ver + 1", op.K, op.V); err != nil {
					_ = tx.Rollback()
					http.Error(w, err.Error(), http.StatusInternalServerError)
					return
				}
			}
		}
		if err := tx.Commit(); err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		m.bookmarkSeq.Add(1)
		m.mu.Unlock()
		m.writeHeaders(w, r, true)
		m.mu.Lock()
		_, _ = w.Write([]byte(`{"ok":true}`))

	case "/v1/reset":
		m.writeCount.Add(1)
		var req struct {
			Begin string `json:"begin"`
			End   string `json:"end"`
		}
		_ = json.NewDecoder(r.Body).Decode(&req)
		var err error
		if req.Begin == "" && req.End == "" {
			_, err = m.db.Exec("DELETE FROM jfs_kv")
		} else {
			_, err = m.db.Exec("DELETE FROM jfs_kv WHERE k >= ? AND k < ?", req.Begin, req.End)
		}
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		m.bookmarkSeq.Add(1)
		m.mu.Unlock()
		m.writeHeaders(w, r, true)
		m.mu.Lock()
		_, _ = w.Write([]byte(`{"ok":true}`))

	default:
		http.NotFound(w, r)
	}
}

func TestD1AddressValidation(t *testing.T) {
	base, prefix, cons, err := parseD1Address("d1", "meta.example.workers.dev/vol1?consistency=eventual")
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if base != "https://meta.example.workers.dev" || string(prefix) != "vol1\xFD" || cons != "eventual" {
		t.Fatalf("unexpected parsed result: base=%q prefix=%q cons=%q", base, prefix, cons)
	}

	base, prefix, cons, err = parseD1Address("d1", "meta.example.workers.dev/db/weur/vol2")
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if base != "https://meta.example.workers.dev/db/weur" || string(prefix) != "vol2\xFD" || cons != "session" {
		t.Fatalf("unexpected parsed result: base=%q prefix=%q cons=%q", base, prefix, cons)
	}

	// Reject credentials in URL and non-loopback plaintext HTTP.
	for _, tc := range []struct{ driver, addr string }{
		{"d1", "user:secret@meta.example.workers.dev/vol1"},
		{"d1", "meta.example.workers.dev/vol1?token=secret"},
		{"d1", "meta.example.workers.dev/vol1?consistency=invalid"},
		{"d1+http", "meta.example.workers.dev/vol1"},
		{"d1+http", "10.0.0.1:8787/vol1"},
	} {
		if _, _, _, err := parseD1Address(tc.driver, tc.addr); err == nil {
			t.Fatalf("expected rejection for %s://%s", tc.driver, tc.addr)
		}
	}

	// Allow loopback plaintext HTTP for local tests.
	if _, _, _, err := parseD1Address("d1+http", "127.0.0.1:8787/testvol"); err != nil {
		t.Fatalf("expected loopback d1+http to succeed: %v", err)
	}
}

func TestD1KVAndConflictAndBookmark(t *testing.T) {
	mock, srv := newMockD1Worker(t, "test-secret")
	t.Setenv("META_PASSWORD", "test-secret")

	host := strings.TrimPrefix(srv.URL, "http://")
	c, err := newD1HTTPClient(host + "/unit-vol")
	if err != nil {
		t.Fatalf("newD1HTTPClient: %v", err)
	}
	defer c.close()

	// Exercise core TKV semantics (without the 100k-key HTTP stress loop in testTKV,
	// plus explicit conflict, empty value, binary key, and bookmark isolation tests).
	txn := func(f func(kt *kvTxn)) {
		t.Helper()
		if err := c.txn(context.WithValue(Background(), tkvWriteTxnKey{}, true), func(kt *kvTxn) error {
			f(kt)
			return nil
		}, 0); err != nil {
			t.Fatal(err)
		}
	}

	if err := c.reset(nil); err != nil {
		t.Fatalf("reset: %v", err)
	}

	// Empty byte slice value must stay non-nil.
	txn(func(kt *kvTxn) { kt.set([]byte("empty"), []byte{}) })
	var gotEmpty []byte
	if err := c.simpleTxn(Background(), func(kt *kvTxn) error {
		gotEmpty = kt.get([]byte("empty"))
		return nil
	}, 0); err != nil {
		t.Fatal(err)
	}
	if gotEmpty == nil || len(gotEmpty) != 0 {
		t.Fatalf("expected non-nil empty slice, got %#v", gotEmpty)
	}

	// Binary keys with NUL and 0xFF preserve order.
	k1 := []byte("k\x00\x01")
	k2 := []byte("k\x00\xff")
	txn(func(kt *kvTxn) {
		kt.set(k2, []byte("two"))
		kt.set(k1, []byte("one"))
	})
	var keys [][]byte
	if err := c.scan([]byte("k"), func(k, v []byte) bool {
		keys = append(keys, k)
		return true
	}); err != nil {
		t.Fatal(err)
	}
	if len(keys) != 2 || !bytes.Equal(keys[0], k1) || !bytes.Equal(keys[1], k2) {
		t.Fatalf("unexpected scan order: %x", keys)
	}

	// OCC conflict returns errD1Conflict and triggers shouldRetry.
	c2, err := newD1HTTPClient(host + "/unit-vol")
	if err != nil {
		t.Fatalf("second client: %v", err)
	}
	defer c2.close()

	err = c.txn(context.WithValue(Background(), tkvWriteTxnKey{}, true), func(kt *kvTxn) error {
		_ = kt.get(k1)
		// Concurrent writer modifies k1 before kt commits.
		if err := c2.txn(context.WithValue(Background(), tkvWriteTxnKey{}, true), func(kt2 *kvTxn) error {
			kt2.set(k1, []byte("concurrent"))
			return nil
		}, 0); err != nil {
			return err
		}
		kt.set(k1, []byte("stale"))
		return nil
	}, 0)
	if !c.shouldRetry(err) {
		t.Fatalf("expected retryable OCC conflict error, got: %v", err)
	}

	// Heartbeat writes (SE/SH/SI) must NOT advance the read-path bookmark.
	d1c := c2.(*d1Client)
	d1c.bmMu.Lock()
	d1c.bookmark = ""
	d1c.bmMu.Unlock()

	if err := c2.txn(context.WithValue(Background(), tkvWriteTxnKey{}, true), func(kt *kvTxn) error {
		kt.set([]byte("SE12345678"), []byte{0, 0, 0, 0, 0, 0, 0, 1})
		return nil
	}, 0); err != nil {
		t.Fatalf("heartbeat write: %v", err)
	}
	if bm := d1c.getBookmark(); bm != "" {
		t.Fatalf("session heartbeat must not set read bookmark, got %q", bm)
	}

	// Filesystem write MUST advance the read-path bookmark.
	if err := c2.txn(context.WithValue(Background(), tkvWriteTxnKey{}, true), func(kt *kvTxn) error {
		kt.set([]byte("A12345678I"), []byte("attr"))
		return nil
	}, 0); err != nil {
		t.Fatalf("fs write: %v", err)
	}
	if bm := d1c.getBookmark(); bm == "" {
		t.Fatalf("expected filesystem write to advance bookmark")
	}

	// Verify next read sends that bookmark to D1 Sessions API.
	_ = c2.simpleTxn(Background(), func(kt *kvTxn) error {
		_ = kt.get([]byte("A12345678I"))
		return nil
	}, 0)
	mock.mu.Lock()
	lastConstraint := mock.lastConstraint
	mock.mu.Unlock()
	if !strings.HasPrefix(lastConstraint, "bm-") {
		t.Fatalf("expected read session to carry bookmark, got %q", lastConstraint)
	}
}

func TestD1MetaComplianceSuite(t *testing.T) {
	mock, srv := newMockD1Worker(t, "compliance-token")
	t.Setenv("META_PASSWORD", "compliance-token")

	host := strings.TrimPrefix(srv.URL, "http://")
	m, err := newKVMeta("d1+http", host+"/jfs-compliance", testConfig())
	if err != nil || m.Name() != "d1" {
		t.Fatalf("create d1 meta: err=%v name=%v", err, m)
	}
	testMeta(t, m)

	if mock.lookupCount.Load() == 0 {
		t.Fatalf("expected 1-RTT /v1/lookup fast path to be exercised")
	}
	if mock.readdirCount.Load() == 0 {
		t.Fatalf("expected 1-RTT /v1/readdir fast path to be exercised")
	}
}
