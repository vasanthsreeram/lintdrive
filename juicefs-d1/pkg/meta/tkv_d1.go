/*
 * LintDrive Cloudflare D1 transactional KV metadata driver for JuiceFS.
 *
 * Connects over HTTPS (or loopback-only HTTP via d1+http:// for local tests)
 * to the workers/d1-meta Cloudflare Worker, using D1 Sessions API for global
 * read replication and atomic session.batch() OCC commits.
 */

package meta

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/pkg/errors"
)

type tkvWriteTxnKey struct{}

type tkvFastReaddirEntry struct {
	key   []byte
	entry []byte
	attr  []byte
}

type tkvFastPath interface {
	fastLookup(ctx context.Context, entryKey []byte, wantAttr bool) (entryBuf, attrBuf []byte, found bool, err error)
	fastReaddir(ctx context.Context, startKey, endKey []byte, wantAttr bool, limit int) ([]tkvFastReaddirEntry, error)
}

var errD1Conflict = errors.New("d1 conflicted transaction")

const (
	d1DefaultScanPage = 1000
	d1MaxGetsBatch    = 900
	d1RequestTimeout  = 30 * time.Second
)

type d1BufferedOp struct {
	deleted bool
	value   []byte
}

type d1Stats struct {
	reads        atomic.Int64
	writes       atomic.Int64
	replicaHits  atomic.Int64
	primaryHits  atomic.Int64
	conflicts    atomic.Int64
	fastLookups  atomic.Int64
	fastReaddirs atomic.Int64
}

type d1Client struct {
	baseURL     string
	token       string
	consistency string // "session" (default), "eventual", "strong"
	prefix      []byte
	prefixHex   string
	httpClient  *http.Client

	bmMu            sync.RWMutex
	bookmark        string
	lastColo        string
	lastRegion      string
	lastSessionsAPI string

	stats     d1Stats
	statsStop chan struct{}
	closeOnce sync.Once
}

type d1Txn struct {
	ctx      context.Context
	client   *d1Client
	isWrite  bool
	observed map[string]int64
	buffer   map[string]d1BufferedOp
}

func d1EncodeHex(b []byte) string {
	if len(b) == 0 {
		return ""
	}
	return strings.ToUpper(hex.EncodeToString(b))
}

func d1DecodeHex(s string) ([]byte, error) {
	if s == "" {
		return []byte{}, nil
	}
	return hex.DecodeString(s)
}

func d1EncodeBase64(b []byte) string {
	if len(b) == 0 {
		return ""
	}
	return base64.StdEncoding.EncodeToString(b)
}

func d1DecodeBase64(s string) ([]byte, error) {
	if s == "" {
		return []byte{}, nil
	}
	b, err := base64.StdEncoding.DecodeString(s)
	if err != nil {
		return nil, err
	}
	if b == nil {
		return []byte{}, nil
	}
	return b, nil
}

func (c *d1Client) realKey(key []byte) []byte {
	if len(c.prefix) == 0 {
		return key
	}
	out := make([]byte, len(c.prefix)+len(key))
	copy(out, c.prefix)
	copy(out[len(c.prefix):], key)
	return out
}

func (c *d1Client) origKey(real []byte) []byte {
	if len(c.prefix) == 0 {
		return real
	}
	if len(real) < len(c.prefix) {
		return real
	}
	out := make([]byte, len(real)-len(c.prefix))
	copy(out, real[len(c.prefix):])
	return out
}

func (c *d1Client) getBookmark() string {
	c.bmMu.RLock()
	defer c.bmMu.RUnlock()
	return c.bookmark
}

func (c *d1Client) updateSessionMeta(resp *http.Response, updateBookmark bool) {
	colo := resp.Header.Get("X-Worker-Colo")
	region := resp.Header.Get("X-D1-Served-By-Region")
	primary := resp.Header.Get("X-D1-Served-By-Primary")
	sessionsAPI := resp.Header.Get("X-D1-Sessions")
	bm := resp.Header.Get("X-D1-Bookmark")

	switch primary {
	case "true":
		c.stats.primaryHits.Add(1)
	case "false":
		c.stats.replicaHits.Add(1)
	}

	c.bmMu.Lock()
	if colo != "" {
		c.lastColo = colo
	}
	if region != "" {
		c.lastRegion = region
	}
	if sessionsAPI != "" {
		c.lastSessionsAPI = sessionsAPI
	}
	if updateBookmark && bm != "" {
		c.bookmark = bm
	}
	c.bmMu.Unlock()
}

type d1HTTPError struct {
	status int
	body   string
}

func (e *d1HTTPError) Error() string {
	return fmt.Sprintf("d1 worker HTTP %d: %s", e.status, e.body)
}

func (c *d1Client) call(ctx context.Context, opPath string, mode string, reqBody any, respBody any, advanceBookmark bool) error {
	if ctx == nil {
		ctx = context.Background()
	}
	payload, err := json.Marshal(reqBody)
	if err != nil {
		return err
	}

	reqCtx := ctx
	var cancel context.CancelFunc
	if _, hasDeadline := ctx.Deadline(); !hasDeadline {
		reqCtx, cancel = context.WithTimeout(ctx, d1RequestTimeout)
		defer cancel()
	}

	req, err := http.NewRequestWithContext(reqCtx, http.MethodPost, c.baseURL+opPath, bytes.NewReader(payload))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	if c.token != "" {
		req.Header.Set("Authorization", "Bearer "+c.token)
	}
	req.Header.Set("X-D1-Mode", mode)
	req.Header.Set("X-D1-Consistency", c.consistency)
	if mode == "read" && c.consistency == "session" {
		if bm := c.getBookmark(); bm != "" {
			req.Header.Set("X-D1-Bookmark", bm)
		}
	}

	if mode == "write" {
		c.stats.writes.Add(1)
	} else {
		c.stats.reads.Add(1)
	}

	resp, err := c.httpClient.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()

	raw, err := io.ReadAll(resp.Body)
	if err != nil {
		return err
	}

	c.updateSessionMeta(resp, advanceBookmark && resp.StatusCode == http.StatusOK)

	if resp.StatusCode == http.StatusConflict {
		c.stats.conflicts.Add(1)
		return errD1Conflict
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		msg := strings.TrimSpace(string(raw))
		if len(msg) > 256 {
			msg = msg[:256]
		}
		return &d1HTTPError{status: resp.StatusCode, body: msg}
	}
	if respBody != nil && len(raw) > 0 {
		if err := json.Unmarshal(raw, respBody); err != nil {
			return fmt.Errorf("decode %s response: %w", opPath, err)
		}
	}
	return nil
}

// isSessionOnlyMutation reports whether every key in buffer is a JuiceFS
// session heartbeat/info key (`SE`, `SH`, `SI`). Background session heartbeats
// run every 12 seconds even on read-only observer mounts; advancing the client's
// read bookmark for a heartbeat would force subsequent reads to wait for the
// heartbeat to replicate back from the primary instead of hitting local replicas.
func (c *d1Client) isSessionOnlyMutation(buffer map[string]d1BufferedOp) bool {
	if len(buffer) == 0 {
		return true
	}
	sePrefix := c.prefixHex + "5345" // "SE"
	shPrefix := c.prefixHex + "5348" // "SH"
	siPrefix := c.prefixHex + "5349" // "SI"
	for kHex := range buffer {
		if !strings.HasPrefix(kHex, sePrefix) &&
			!strings.HasPrefix(kHex, shPrefix) &&
			!strings.HasPrefix(kHex, siPrefix) {
			return false
		}
	}
	return true
}

func (tx *d1Txn) mode() string {
	if tx.isWrite {
		return "write"
	}
	return "read"
}

func (tx *d1Txn) recordObserved(hexKey string, ver int64) {
	if _, exists := tx.observed[hexKey]; !exists {
		tx.observed[hexKey] = ver
	}
}

func (tx *d1Txn) get(key []byte) []byte {
	kHex := d1EncodeHex(tx.client.realKey(key))
	if op, ok := tx.buffer[kHex]; ok {
		if op.deleted {
			return nil
		}
		return op.value
	}

	var resp struct {
		Found bool   `json:"found"`
		V     string `json:"v"`
		Ver   int64  `json:"ver"`
	}
	if err := tx.client.call(tx.ctx, "/v1/get", tx.mode(), map[string]string{"k": kHex}, &resp, false); err != nil {
		panic(fmt.Errorf("d1 get %x: %w", key, err))
	}
	if !resp.Found {
		tx.recordObserved(kHex, 0)
		return nil
	}
	val, err := d1DecodeBase64(resp.V)
	if err != nil {
		panic(fmt.Errorf("d1 decode value: %w", err))
	}
	tx.recordObserved(kHex, resp.Ver)
	return val
}

func (tx *d1Txn) gets(keys ...[]byte) [][]byte {
	values := make([][]byte, len(keys))
	if len(keys) == 0 {
		return values
	}

	keyHexes := make([]string, len(keys))
	toFetch := make([]string, 0, len(keys))
	seenFetch := make(map[string]struct{}, len(keys))

	for i, key := range keys {
		kHex := d1EncodeHex(tx.client.realKey(key))
		keyHexes[i] = kHex
		if op, ok := tx.buffer[kHex]; ok {
			if !op.deleted {
				values[i] = op.value
			}
			continue
		}
		if _, dup := seenFetch[kHex]; !dup {
			seenFetch[kHex] = struct{}{}
			toFetch = append(toFetch, kHex)
		}
	}

	fetched := make(map[string]struct {
		V   string `json:"v"`
		Ver int64  `json:"ver"`
	}, len(toFetch))

	for start := 0; start < len(toFetch); start += d1MaxGetsBatch {
		end := start + d1MaxGetsBatch
		if end > len(toFetch) {
			end = len(toFetch)
		}
		chunk := toFetch[start:end]
		var resp struct {
			Items map[string]struct {
				V   string `json:"v"`
				Ver int64  `json:"ver"`
			} `json:"items"`
		}
		if err := tx.client.call(tx.ctx, "/v1/gets", tx.mode(), map[string]any{"keys": chunk}, &resp, false); err != nil {
			panic(fmt.Errorf("d1 gets (%d keys): %w", len(chunk), err))
		}
		for k, item := range resp.Items {
			fetched[k] = item
		}
	}

	for i, kHex := range keyHexes {
		if _, buffered := tx.buffer[kHex]; buffered {
			continue
		}
		if item, ok := fetched[kHex]; ok {
			val, err := d1DecodeBase64(item.V)
			if err != nil {
				panic(fmt.Errorf("d1 decode gets value: %w", err))
			}
			tx.recordObserved(kHex, item.Ver)
			values[i] = val
		} else {
			tx.recordObserved(kHex, 0)
			values[i] = nil
		}
	}
	return values
}

func (c *d1Client) computeRangeHex(begin, end []byte) (string, string) {
	var realBegin, realEnd []byte
	if len(c.prefix) == 0 {
		realBegin = begin
		realEnd = end
	} else {
		if len(begin) == 0 {
			realBegin = c.prefix
		} else {
			realBegin = c.realKey(begin)
		}
		if len(end) == 0 {
			realEnd = nextKey(c.prefix)
		} else {
			realEnd = c.realKey(end)
		}
	}
	return d1EncodeHex(realBegin), d1EncodeHex(realEnd)
}

func (tx *d1Txn) scan(begin, end []byte, keysOnly bool, handler func(k, v []byte) bool) {
	beginHex, endHex := tx.client.computeRangeHex(begin, end)

	type scanRow struct {
		kHex string
		val  []byte
	}

	// Fast path when transaction has no buffered writes: stream pages directly.
	if len(tx.buffer) == 0 {
		after := ""
		for {
			req := map[string]any{
				"begin":     beginHex,
				"end":       endHex,
				"after":     after,
				"keys_only": keysOnly,
				"limit":     d1DefaultScanPage,
			}
			var resp struct {
				Items []struct {
					K   string `json:"k"`
					V   string `json:"v"`
					Ver int64  `json:"ver"`
				} `json:"items"`
				HasMore bool `json:"has_more"`
			}
			if err := tx.client.call(tx.ctx, "/v1/scan", tx.mode(), req, &resp, false); err != nil {
				panic(fmt.Errorf("d1 scan: %w", err))
			}
			for _, item := range resp.Items {
				tx.recordObserved(item.K, item.Ver)
				rawKey, err := d1DecodeHex(item.K)
				if err != nil {
					panic(fmt.Errorf("d1 decode key: %w", err))
				}
				var val []byte
				if !keysOnly {
					val, err = d1DecodeBase64(item.V)
					if err != nil {
						panic(fmt.Errorf("d1 decode scan value: %w", err))
					}
				}
				if !handler(tx.client.origKey(rawKey), val) {
					return
				}
				after = item.K
			}
			if !resp.HasMore || len(resp.Items) == 0 {
				break
			}
		}
		return
	}

	// Overlay path: merge remote scan rows with buffered mutations in sorted order.
	merged := make(map[string]scanRow)
	after := ""
	for {
		req := map[string]any{
			"begin":     beginHex,
			"end":       endHex,
			"after":     after,
			"keys_only": keysOnly,
			"limit":     d1DefaultScanPage,
		}
		var resp struct {
			Items []struct {
				K   string `json:"k"`
				V   string `json:"v"`
				Ver int64  `json:"ver"`
			} `json:"items"`
			HasMore bool `json:"has_more"`
		}
		if err := tx.client.call(tx.ctx, "/v1/scan", tx.mode(), req, &resp, false); err != nil {
			panic(fmt.Errorf("d1 scan: %w", err))
		}
		for _, item := range resp.Items {
			tx.recordObserved(item.K, item.Ver)
			var val []byte
			if !keysOnly {
				var err error
				val, err = d1DecodeBase64(item.V)
				if err != nil {
					panic(fmt.Errorf("d1 decode scan value: %w", err))
				}
			}
			merged[item.K] = scanRow{kHex: item.K, val: val}
			after = item.K
		}
		if !resp.HasMore || len(resp.Items) == 0 {
			break
		}
	}
	for kHex, op := range tx.buffer {
		if (beginHex != "" && kHex < beginHex) || (endHex != "" && kHex >= endHex) {
			continue
		}
		if op.deleted {
			delete(merged, kHex)
		} else {
			var v []byte
			if !keysOnly {
				v = op.value
			}
			merged[kHex] = scanRow{kHex: kHex, val: v}
		}
	}

	sortedKeys := make([]string, 0, len(merged))
	for kHex := range merged {
		sortedKeys = append(sortedKeys, kHex)
	}
	sort.Strings(sortedKeys)
	for _, kHex := range sortedKeys {
		rawKey, err := d1DecodeHex(kHex)
		if err != nil {
			panic(fmt.Errorf("d1 decode key: %w", err))
		}
		if !handler(tx.client.origKey(rawKey), merged[kHex].val) {
			return
		}
	}
}

func (tx *d1Txn) exist(prefix []byte) bool {
	var end []byte
	if len(prefix) > 0 {
		end = nextKey(prefix)
	}
	beginHex, endHex := tx.client.computeRangeHex(prefix, end)

	if len(tx.buffer) == 0 {
		var resp struct {
			Exists bool   `json:"exists"`
			K      string `json:"k"`
			Ver    int64  `json:"ver"`
		}
		if err := tx.client.call(tx.ctx, "/v1/exist", tx.mode(), map[string]string{
			"begin": beginHex,
			"end":   endHex,
		}, &resp, false); err != nil {
			panic(fmt.Errorf("d1 exist: %w", err))
		}
		if resp.Exists && resp.K != "" {
			tx.recordObserved(resp.K, resp.Ver)
		}
		return resp.Exists
	}

	for kHex, op := range tx.buffer {
		if !op.deleted && (beginHex == "" || kHex >= beginHex) && (endHex == "" || kHex < endHex) {
			return true
		}
	}
	var found bool
	tx.scan(prefix, end, true, func(k, v []byte) bool {
		found = true
		return false
	})
	return found
}

func (tx *d1Txn) set(key, value []byte) {
	kHex := d1EncodeHex(tx.client.realKey(key))
	cp := make([]byte, len(value))
	copy(cp, value)
	tx.buffer[kHex] = d1BufferedOp{deleted: false, value: cp}
}

func (tx *d1Txn) append(key []byte, value []byte) {
	cur := tx.get(key)
	next := make([]byte, len(cur)+len(value))
	copy(next, cur)
	copy(next[len(cur):], value)
	tx.set(key, next)
}

func (tx *d1Txn) incrBy(key []byte, value int64) int64 {
	buf := tx.get(key)
	cur := parseCounter(buf)
	if value != 0 {
		cur += value
		tx.set(key, packCounter(cur))
	}
	return cur
}

func (tx *d1Txn) delete(key []byte) {
	kHex := d1EncodeHex(tx.client.realKey(key))
	tx.buffer[kHex] = d1BufferedOp{deleted: true}
}

func (tx *d1Txn) id() uint64 {
	return 0
}

func (tx *d1Txn) commit() error {
	if len(tx.buffer) == 0 {
		return nil
	}
	type obsItem struct {
		K   string `json:"k"`
		Ver int64  `json:"ver"`
	}
	type opItem struct {
		Op string `json:"op"`
		K  string `json:"k"`
		V  string `json:"v,omitempty"`
	}

	observed := make([]obsItem, 0, len(tx.observed))
	for kHex, ver := range tx.observed {
		observed = append(observed, obsItem{K: kHex, Ver: ver})
	}
	ops := make([]opItem, 0, len(tx.buffer))
	for kHex, op := range tx.buffer {
		if op.deleted {
			ops = append(ops, opItem{Op: "del", K: kHex})
		} else {
			ops = append(ops, opItem{Op: "set", K: kHex, V: d1EncodeBase64(op.value)})
		}
	}

	advanceBookmark := !tx.client.isSessionOnlyMutation(tx.buffer)
	return tx.client.call(tx.ctx, "/v1/txn", "write", map[string]any{
		"observed": observed,
		"ops":      ops,
	}, nil, advanceBookmark)
}

func (c *d1Client) fastLookup(ctx context.Context, entryKey []byte, wantAttr bool) ([]byte, []byte, bool, error) {
	c.stats.fastLookups.Add(1)
	req := map[string]any{
		"entry_key":  d1EncodeHex(c.realKey(entryKey)),
		"key_prefix": c.prefixHex,
		"want_attr":  wantAttr,
	}
	var resp struct {
		Found bool   `json:"found"`
		Entry string `json:"entry"`
		Attr  string `json:"attr"`
	}
	if err := c.call(ctx, "/v1/lookup", "read", req, &resp, false); err != nil {
		return nil, nil, false, err
	}
	if !resp.Found {
		return nil, nil, false, nil
	}
	entryBuf, err := d1DecodeBase64(resp.Entry)
	if err != nil {
		return nil, nil, false, err
	}
	var attrBuf []byte
	if wantAttr && resp.Attr != "" {
		attrBuf, err = d1DecodeBase64(resp.Attr)
		if err != nil {
			return nil, nil, false, err
		}
	}
	return entryBuf, attrBuf, true, nil
}

func (c *d1Client) fastReaddir(ctx context.Context, startKey, endKey []byte, wantAttr bool, limit int) ([]tkvFastReaddirEntry, error) {
	c.stats.fastReaddirs.Add(1)
	if limit == 0 {
		return nil, nil
	}
	beginHex, endHex := c.computeRangeHex(startKey, endKey)
	req := map[string]any{
		"begin":      beginHex,
		"end":        endHex,
		"key_prefix": c.prefixHex,
		"want_attr":  wantAttr,
		"limit":      limit,
	}
	var resp struct {
		Entries []struct {
			K    string `json:"k"`
			V    string `json:"v"`
			Attr string `json:"attr"`
		} `json:"entries"`
	}
	if err := c.call(ctx, "/v1/readdir", "read", req, &resp, false); err != nil {
		return nil, err
	}
	out := make([]tkvFastReaddirEntry, 0, len(resp.Entries))
	for _, row := range resp.Entries {
		rawKey, err := d1DecodeHex(row.K)
		if err != nil {
			return nil, err
		}
		entryBuf, err := d1DecodeBase64(row.V)
		if err != nil {
			return nil, err
		}
		var attrBuf []byte
		if wantAttr && row.Attr != "" {
			attrBuf, err = d1DecodeBase64(row.Attr)
			if err != nil {
				return nil, err
			}
		}
		out = append(out, tkvFastReaddirEntry{
			key:   c.origKey(rawKey),
			entry: entryBuf,
			attr:  attrBuf,
		})
	}
	return out, nil
}

func (c *d1Client) name() string {
	return "d1"
}

func (c *d1Client) rewind(id uint64, factor int) uint64 {
	return 0
}

func (c *d1Client) config(key string) interface{} {
	return nil
}

func (c *d1Client) shouldRetry(err error) bool {
	if err == nil {
		return false
	}
	if errors.Is(err, errD1Conflict) || errors.Is(err, io.EOF) {
		return true
	}
	var httpErr *d1HTTPError
	if errors.As(err, &httpErr) {
		if httpErr.status == http.StatusConflict ||
			httpErr.status == http.StatusTooManyRequests ||
			httpErr.status >= 500 {
			return true
		}
	}
	msg := strings.ToLower(err.Error())
	return strings.Contains(msg, "overloaded") ||
		strings.Contains(msg, "database is locked") ||
		strings.Contains(msg, "connection reset") ||
		strings.Contains(msg, "network connection lost") ||
		strings.Contains(msg, "try again")
}

func (c *d1Client) simpleTxn(ctx context.Context, f func(*kvTxn) error, retry int) error {
	return c.runTxn(ctx, f, retry, false)
}

func (c *d1Client) txn(ctx context.Context, f func(*kvTxn) error, retry int) error {
	isWrite := ctx != nil && ctx.Value(tkvWriteTxnKey{}) != nil
	return c.runTxn(ctx, f, retry, isWrite)
}

func (c *d1Client) runTxn(ctx context.Context, f func(*kvTxn) error, retry int, isWrite bool) (err error) {
	tx := &d1Txn{
		ctx:      ctx,
		client:   c,
		isWrite:  isWrite,
		observed: make(map[string]int64),
		buffer:   make(map[string]d1BufferedOp),
	}
	defer func() {
		if r := recover(); r != nil {
			if fe, ok := r.(error); ok {
				err = fe
			} else {
				panic(r)
			}
		}
	}()
	if err = f(&kvTxn{tx, retry}); err != nil {
		return err
	}
	if len(tx.buffer) == 0 {
		return nil
	}
	return tx.commit()
}

func (c *d1Client) scan(prefix []byte, handler func(key, value []byte) bool) error {
	var end []byte
	if len(prefix) > 0 {
		end = nextKey(prefix)
	}
	beginHex, endHex := c.computeRangeHex(prefix, end)
	after := ""
	for {
		req := map[string]any{
			"begin":     beginHex,
			"end":       endHex,
			"after":     after,
			"keys_only": false,
			"limit":     d1DefaultScanPage,
		}
		var resp struct {
			Items []struct {
				K   string `json:"k"`
				V   string `json:"v"`
				Ver int64  `json:"ver"`
			} `json:"items"`
			HasMore bool `json:"has_more"`
		}
		if err := c.call(context.Background(), "/v1/scan", "read", req, &resp, false); err != nil {
			return err
		}
		for _, item := range resp.Items {
			rawKey, err := d1DecodeHex(item.K)
			if err != nil {
				return err
			}
			val, err := d1DecodeBase64(item.V)
			if err != nil {
				return err
			}
			if !handler(c.origKey(rawKey), val) {
				return nil
			}
			after = item.K
		}
		if !resp.HasMore || len(resp.Items) == 0 {
			break
		}
	}
	return nil
}

func (c *d1Client) reset(prefix []byte) error {
	var end []byte
	if len(prefix) > 0 {
		end = nextKey(prefix)
	}
	beginHex, endHex := c.computeRangeHex(prefix, end)
	return c.call(context.Background(), "/v1/reset", "write", map[string]string{
		"begin": beginHex,
		"end":   endHex,
	}, nil, true)
}

func (c *d1Client) writeStatsFile() {
	statsPath := os.Getenv("JFS_D1_STATS_FILE")
	if statsPath == "" {
		return
	}
	// Skip the short-lived parent process during `mount --background` (which only
	// runs init + load) so it does not race with or clobber the daemon's stats.
	if c.stats.reads.Load()+c.stats.writes.Load() <= 2 && c.stats.fastLookups.Load() == 0 && c.stats.fastReaddirs.Load() == 0 {
		return
	}
	c.bmMu.RLock()
	colo := c.lastColo
	region := c.lastRegion
	sessionsAPI := c.lastSessionsAPI
	c.bmMu.RUnlock()

	statsJSON, _ := json.Marshal(map[string]any{
		"reads":         c.stats.reads.Load(),
		"writes":        c.stats.writes.Load(),
		"replica_hits":  c.stats.replicaHits.Load(),
		"primary_hits":  c.stats.primaryHits.Load(),
		"conflicts":     c.stats.conflicts.Load(),
		"fast_lookups":  c.stats.fastLookups.Load(),
		"fast_readdirs": c.stats.fastReaddirs.Load(),
		"colo":          colo,
		"region":        region,
		"sessions":      sessionsAPI,
	})
	tmpPath := fmt.Sprintf("%s.%d.tmp", statsPath, os.Getpid())
	if os.WriteFile(tmpPath, statsJSON, 0o600) == nil {
		_ = os.Rename(tmpPath, statsPath)
	}
}

func (c *d1Client) close() error {
	c.closeOnce.Do(func() {
		if c.statsStop != nil {
			close(c.statsStop)
		}
	})
	c.bmMu.RLock()
	colo := c.lastColo
	region := c.lastRegion
	sessionsAPI := c.lastSessionsAPI
	c.bmMu.RUnlock()
	summary := fmt.Sprintf(
		"D1 meta stats: reads=%d writes=%d replica_hits=%d primary_hits=%d conflicts=%d fast_lookups=%d fast_readdirs=%d colo=%s region=%s sessions=%s",
		c.stats.reads.Load(),
		c.stats.writes.Load(),
		c.stats.replicaHits.Load(),
		c.stats.primaryHits.Load(),
		c.stats.conflicts.Load(),
		c.stats.fastLookups.Load(),
		c.stats.fastReaddirs.Load(),
		colo,
		region,
		sessionsAPI,
	)
	logger.Infof("%s", summary)
	c.writeStatsFile()
	c.httpClient.CloseIdleConnections()
	return nil
}

func (c *d1Client) gc() {}

func isLoopbackHost(host string) bool {
	h := host
	if parsedHost, _, err := net.SplitHostPort(host); err == nil {
		h = parsedHost
	}
	h = strings.Trim(h, "[]")
	if strings.EqualFold(h, "localhost") {
		return true
	}
	ip := net.ParseIP(h)
	return ip != nil && ip.IsLoopback()
}

func loadD1AuthToken() (string, error) {
	if token := os.Getenv("META_PASSWORD"); token != "" {
		return token, nil
	}
	if filePath := os.Getenv("META_PASSWORD_FILE"); filePath != "" {
		return readPasswordFromFile(filePath)
	}
	return "", nil
}

func parseD1Address(driver, addr string) (baseURL string, prefix []byte, consistency string, err error) {
	var httpScheme string
	switch driver {
	case "d1":
		httpScheme = "https"
	case "d1+http":
		httpScheme = "http"
	default:
		return "", nil, "", fmt.Errorf("unsupported d1 driver %q", driver)
	}

	raw := addr
	if strings.Contains(raw, "://") {
		return "", nil, "", fmt.Errorf("d1 endpoint must not include nested scheme: %s", addr)
	}
	u, err := url.Parse(httpScheme + "://" + raw)
	if err != nil {
		return "", nil, "", fmt.Errorf("parse d1 endpoint: %w", err)
	}
	if u.Host == "" {
		return "", nil, "", fmt.Errorf("d1 endpoint missing host")
	}
	if u.User != nil {
		return "", nil, "", fmt.Errorf("d1 endpoint must not contain credentials in URL; use META_PASSWORD or META_PASSWORD_FILE")
	}
	if u.Fragment != "" {
		return "", nil, "", fmt.Errorf("d1 endpoint must not contain fragment")
	}
	if httpScheme == "http" && !isLoopbackHost(u.Host) {
		return "", nil, "", fmt.Errorf("d1+http:// is only permitted for loopback hosts (127.0.0.1, ::1, localhost); use d1:// for HTTPS")
	}

	consistency = "session"
	q := u.Query()
	for key, vals := range q {
		switch key {
		case "consistency":
			if len(vals) != 1 || (vals[0] != "session" && vals[0] != "eventual" && vals[0] != "strong") {
				return "", nil, "", fmt.Errorf("invalid d1 consistency %q (use session, eventual, or strong)", strings.Join(vals, ","))
			}
			consistency = vals[0]
		default:
			return "", nil, "", fmt.Errorf("unsupported d1 query parameter %q", key)
		}
	}

	// Path routing:
	//   "" or "/"              -> default DB, no volume prefix
	//   "/vol1"                -> default DB, volume prefix "vol1\xFD"
	//   "/db/<alias>"          -> named DB binding, no volume prefix
	//   "/db/<alias>/vol1"     -> named DB binding, volume prefix "vol1\xFD"
	trimmed := strings.Trim(u.Path, "/")
	dbBasePath := ""
	volPrefix := ""
	if trimmed != "" {
		parts := strings.Split(trimmed, "/")
		if parts[0] == "db" {
			if len(parts) < 2 || parts[1] == "" {
				return "", nil, "", fmt.Errorf("d1 /db/ path requires database alias")
			}
			dbBasePath = "/db/" + parts[1]
			if len(parts) > 2 {
				volPrefix = strings.Join(parts[2:], "/")
			}
		} else {
			volPrefix = trimmed
		}
	}

	baseURL = fmt.Sprintf("%s://%s%s", httpScheme, u.Host, dbBasePath)
	if volPrefix != "" {
		prefix = []byte(volPrefix + "\xFD")
	}
	return baseURL, prefix, consistency, nil
}

func newD1ClientForDriver(driver, addr string) (tkvClient, error) {
	baseURL, prefix, consistency, err := parseD1Address(driver, addr)
	if err != nil {
		return nil, err
	}
	token, err := loadD1AuthToken()
	if err != nil {
		return nil, err
	}
	transport := &http.Transport{
		Proxy:                 http.ProxyFromEnvironment,
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          64,
		MaxIdleConnsPerHost:   64,
		IdleConnTimeout:       90 * time.Second,
		TLSHandshakeTimeout:   10 * time.Second,
		ExpectContinueTimeout: 1 * time.Second,
	}
	c := &d1Client{
		baseURL:     baseURL,
		token:       token,
		consistency: consistency,
		prefix:      prefix,
		prefixHex:   d1EncodeHex(prefix),
		httpClient:  &http.Client{Transport: transport},
	}

	// Bootstrap schema idempotently on connect (fails fast on bad URL or bad auth).
	if err := c.call(context.Background(), "/v1/init", "write", map[string]any{}, nil, false); err != nil {
		c.httpClient.CloseIdleConnections()
		return nil, fmt.Errorf("d1 init %s: %w", baseURL, err)
	}
	if os.Getenv("JFS_D1_STATS_FILE") != "" {
		c.statsStop = make(chan struct{})
		go func() {
			ticker := time.NewTicker(250 * time.Millisecond)
			defer ticker.Stop()
			for {
				select {
				case <-ticker.C:
					c.writeStatsFile()
				case <-c.statsStop:
					return
				}
			}
		}()
	}
	maxCompactSlices = 100
	return c, nil
}

func newD1Client(addr string) (tkvClient, error) {
	return newD1ClientForDriver("d1", addr)
}

func newD1HTTPClient(addr string) (tkvClient, error) {
	return newD1ClientForDriver("d1+http", addr)
}

func init() {
	Register("d1", newKVMeta)
	Register("d1+http", newKVMeta)
	drivers["d1"] = newD1Client
	drivers["d1+http"] = newD1HTTPClient
}
