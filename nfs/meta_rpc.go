// LintDrive metadata RPC (added by LintDrive's nfs/build.sh into pkg/meta).
//
// JuiceFS's SQL engine sends each file operation to the database as many
// statements, each a network round trip when the database is far away. Here
// a server next to the database runs the SQL engine (meta-serve), and a
// client engine (scheme ldrpc://HOST:PORT) forwards each engine call, such as
// doMknod, doRename or doWrite, as one request. The engine's transaction runs
// on the server against the local database; the operation returns after it
// commits, as before.
//
// The client keeps JuiceFS's own client-side logic (baseMeta: caches, open
// files, quotas, directory statistics batching); only the engine is remote.
// The server keeps no per-client state: the client's session id and its open
// files travel with each request that needs them.

package meta

import (
	"bytes"
	"context"
	"encoding/gob"
	"errors"
	"fmt"
	"io"
	"net"
	"net/rpc"
	"os"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	aclAPI "github.com/juicedata/juicefs/pkg/acl"
	"github.com/juicedata/juicefs/pkg/utils"
	"google.golang.org/protobuf/proto"
	"xorm.io/xorm"
)

func init() {
	Register("ldrpc", newRPCMeta)
	gob.Register(&Attr{})
}

// LDRPC_LISTING_MISSING=1 lets a listing also answer that other names are
// missing (see rpcCache.lookup). Another device's new file can then take up
// to about 2 s to show up; run the server with --skip-dir-mtime 0, or macOS
// can keep the stale answer until the directory changes again.
var rpcListingMissing = os.Getenv("LDRPC_LISTING_MISSING") != ""

// LDRPC_NO_WATCH=1 turns off the server's change notices; the client then
// keeps its short cache times.
var rpcNoWatch = os.Getenv("LDRPC_NO_WATCH") != ""

// LDRPC_TRACE=1 logs each request the server answers, with its duration.
var rpcTrace = os.Getenv("LDRPC_TRACE") != ""

type rpcCtxKey int

const (
	rpcSidKey rpcCtxKey = iota
	rpcOpenKey
)

// ctxSid is the session the request belongs to: the client's when the
// request came over RPC, otherwise this process's own.
func (m *baseMeta) ctxSid(ctx Context) uint64 {
	if v, ok := ctx.Value(rpcSidKey).(uint64); ok {
		return v
	}
	return m.sid
}

// ctxIsOpen reports whether inode is open on the client that sent the request.
func (m *baseMeta) ctxIsOpen(ctx Context, inode Ino) bool {
	if v, ok := ctx.Value(rpcOpenKey).(map[Ino]bool); ok {
		return v[inode]
	}
	return m.of.IsOpen(inode)
}

type rpcCtx struct {
	Pid, Uid uint32
	Gids     []uint32
	Sid      uint64
	Open     []Ino
	Wid      uint64 // the client's watch id, so it is not told of its own changes
}

// rpcInval tells a client that a directory's entries (Dir) or an inode's
// attributes (Ino) changed; Seq orders it against replies.
type rpcInval struct {
	Dir, Ino Ino
	Seq      uint64
}

type rpcSlice struct {
	Pos, Size, Off, Len uint32
	Id                  uint64
}

type rpcStat struct{ Length, Space, Inodes int64 }

type RPCReq struct {
	Op            string
	Ctx           rpcCtx
	Ino, Ino2     Ino
	Name, Name2   string
	Attr          Attr
	U8            uint8
	U16a, U16b    uint16
	U32a, U32b    uint32
	U64a, U64b    uint64
	I64a, I64b    int64
	Int           int
	Bool          bool
	Bytes, Bytes2 []byte
	HasCursor     bool
	Slice         Slice
	Slices        []rpcSlice
	Entries       []*Entry
	Stats         map[Ino]rpcStat
}

type RPCResp struct {
	// the server's change counter when the request started; see rpcCache.invalSeq
	Seq       uint64
	Invals    []rpcInval
	Errno     uint32
	Err       string
	Ino, Ino2 Ino
	Attr      Attr
	Attr2     Attr
	// a missed lookup's directory listing with attributes, when Listed
	// (see rpcCache.dirs)
	Listed  bool
	Listing []*Entry
	I64     int64
	Int     int
	Bool    bool
	Bytes   []byte
	Slices  []rpcSlice
	Entries []*Entry
	Stat    rpcStat
	Inodes  map[Ino]uint64
	Parents map[Ino]int
	Sids    []uint64
}

func toRPCSlices(ss []*slice) []rpcSlice {
	if ss == nil {
		return nil
	}
	out := make([]rpcSlice, len(ss))
	for i, s := range ss {
		out[i] = rpcSlice{Pos: s.pos, Id: s.id, Size: s.size, Off: s.off, Len: s.len}
	}
	return out
}

func fromRPCSlices(ss []rpcSlice) []*slice {
	if ss == nil {
		return nil
	}
	out := make([]*slice, len(ss))
	for i, s := range ss {
		out[i] = &slice{pos: s.Pos, id: s.Id, size: s.Size, off: s.Off, len: s.Len}
	}
	return out
}

func toStat(d dirStat) rpcStat   { return rpcStat{d.length, d.space, d.inodes} }
func fromStat(s rpcStat) dirStat { return dirStat{s.Length, s.Space, s.Inodes} }

// ---------------------------------------------------------------- client

type rpcMeta struct {
	*baseMeta
	dialer *rpcDialer
	client *rpc.Client
	broken bool // client was closed after a request timed out; dial again
	// how long one request may wait for its reply (rpcCallTimeout)
	timeout time.Duration
	// fs statistics not yet sent to the server (see updateStats)
	newSpace, newInodes int64
	clientMu            sync.Mutex
	cache               rpcCache
	wid                 uint64
}

// watch keeps a request open on the server that returns other clients'
// changes; while it works the cache keeps entries for rpcWatchTTL.
func (m *rpcMeta) watch() {
	for {
		r, err := m.call(&RPCReq{Op: "watch", U64a: m.wid})
		if err != nil {
			m.cache.unwatch()
			time.Sleep(time.Second)
			continue
		}
		m.cache.invalidate(r.Invals, r.Bool)
	}
}

func newRPCMeta(driver, addr string, conf *Config) (Meta, error) {
	d, err := newRPCDialer(addr)
	if err != nil {
		return nil, fmt.Errorf("metadata server %s: %s", addr, err)
	}
	c, err := d.dial()
	if err != nil {
		return nil, fmt.Errorf("connect to metadata server %s: %s", addr, err)
	}
	m := &rpcMeta{dialer: d, client: c, timeout: rpcCallTimeout, cache: newRPCCache(), wid: uint64(time.Now().UnixNano())<<8 | uint64(os.Getpid()&0xff)}
	m.baseMeta = newBaseMeta(driver+"://"+addr, conf)
	m.en = m
	if !rpcNoWatch {
		go m.watch()
	}
	return m, nil
}

func (m *rpcMeta) ctx(ctx Context, withOpen bool) rpcCtx {
	c := rpcCtx{Sid: m.sid, Wid: m.wid}
	if ctx != nil {
		c.Pid, c.Uid, c.Gids = ctx.Pid(), ctx.Uid(), ctx.Gids()
	}
	if withOpen {
		m.of.Lock()
		for ino, f := range m.of.files {
			if f.refs > 0 {
				c.Open = append(c.Open, ino)
			}
		}
		m.of.Unlock()
	}
	return c
}

// rpcCallTimeout bounds one request. A connection that stops answering
// (a link that drops packets without closing, a dead tunnel) otherwise holds
// the request, and everything queued behind it, until TCP gives up, which
// takes many minutes. The watch request is answered within 20 s by the server.
var rpcCallTimeout = envDuration("LDRPC_CALL_TIMEOUT", 30*time.Second)

func envDuration(name string, def time.Duration) time.Duration {
	if v, err := time.ParseDuration(os.Getenv(name)); err == nil && v > 0 {
		return v
	}
	return def
}

// conn returns the current connection, dialling again if the last one was
// closed after a timeout.
func (m *rpcMeta) conn() (*rpc.Client, error) {
	m.clientMu.Lock()
	defer m.clientMu.Unlock()
	if m.broken {
		nc, err := m.dialer.dial()
		if err != nil {
			logger.Warnf("reconnect to metadata server %s: %s", m.dialer.addr, err)
			return nil, err
		}
		m.client, m.broken = nc, false
	}
	return m.client, nil
}

// drop closes c after it timed out or broke, unless another request already
// replaced it; the next request dials again.
func (m *rpcMeta) drop(c *rpc.Client) {
	m.clientMu.Lock()
	defer m.clientMu.Unlock()
	if m.client == c && !m.broken {
		_ = c.Close()
		m.broken = true
	}
}

// send runs one request on c and waits at most timeout for its reply.
func send(c *rpc.Client, req *RPCReq, resp *RPCResp, timeout time.Duration) (err error, timedOut bool) {
	call := c.Go("M.Do", req, resp, make(chan *rpc.Call, 1))
	t := time.NewTimer(timeout)
	defer t.Stop()
	select {
	case <-call.Done:
		return call.Error, false
	case <-t.C:
		return syscall.ETIMEDOUT, true
	}
}

// call sends one request. A request that never reached the server (the
// connection had already shut down) is sent once more on a new connection.
// A request that timed out, or whose connection broke while it was in
// flight, may have been applied, so it fails with EIO and the caller decides.
func (m *rpcMeta) call(req *RPCReq) (*RPCResp, error) {
	if rpcTrace {
		t0 := time.Now()
		defer func() { logger.Infof("rpc call %s ino=%d name=%q %s", req.Op, req.Ino, req.Name, time.Since(t0)) }()
	}
	timeout := m.timeout
	if req.Op == "watch" {
		timeout += 20 * time.Second
	}
	var resp RPCResp
	c, err := m.conn()
	if err != nil {
		return nil, syscall.EIO
	}
	err, timedOut := send(c, req, &resp, timeout)
	if err == rpc.ErrShutdown {
		// the connection had shut down before this request was sent
		m.drop(c)
		if c, err = m.conn(); err != nil {
			return nil, syscall.EIO
		}
		resp = RPCResp{}
		err, timedOut = send(c, req, &resp, timeout)
	}
	if timedOut {
		logger.Warnf("metadata rpc %s: no reply in %s; reconnecting", req.Op, timeout)
		m.drop(c)
		return nil, syscall.EIO
	}
	if err != nil {
		var se rpc.ServerError
		if errors.As(err, &se) {
			return nil, errors.New(string(se))
		}
		// any other error means the connection's reader stopped
		m.drop(c)
		return nil, syscall.EIO
	}
	if resp.Err != "" {
		return &resp, errors.New(resp.Err)
	}
	return &resp, nil
}

func (m *rpcMeta) callErrno(req *RPCReq) (*RPCResp, syscall.Errno) {
	resp, err := m.call(req)
	if err != nil {
		if resp == nil {
			logger.Warnf("metadata rpc %s: %s", req.Op, err)
			return nil, syscall.EIO
		}
		return resp, syscall.EIO
	}
	return resp, nativeErrno(resp.Errno)
}

func (m *rpcMeta) Name() string { return "ldrpc" }

func (m *rpcMeta) Shutdown() error {
	m.clientMu.Lock()
	defer m.clientMu.Unlock()
	return m.client.Close()
}

func (m *rpcMeta) Reset() error { return syscall.ENOTSUP }

func (m *rpcMeta) getCounter(name string) (int64, error) {
	r, err := m.call(&RPCReq{Op: "getCounter", Name: name})
	if err != nil {
		return 0, err
	}
	return r.I64, nil
}

func (m *rpcMeta) incrCounter(name string, value int64) (int64, error) {
	r, err := m.call(&RPCReq{Op: "incrCounter", Name: name, I64a: value})
	if err != nil {
		return 0, err
	}
	return r.I64, nil
}

func (m *rpcMeta) setIfSmall(name string, value, diff int64) (bool, error) {
	r, err := m.call(&RPCReq{Op: "setIfSmall", Name: name, I64a: value, I64b: diff})
	if err != nil {
		return false, err
	}
	return r.Bool, nil
}

func (m *rpcMeta) updateStats(space int64, inodes int64) {
	atomic.AddInt64(&m.newSpace, space)
	atomic.AddInt64(&m.newInodes, inodes)
}

func (m *rpcMeta) doFlushStats() {
	space, inodes := atomic.LoadInt64(&m.newSpace), atomic.LoadInt64(&m.newInodes)
	if space == 0 && inodes == 0 {
		return
	}
	if _, err := m.call(&RPCReq{Op: "flushStats", I64a: space, I64b: inodes}); err != nil {
		logger.Warnf("update stats: %s", err)
		return
	}
	atomic.AddInt64(&m.newSpace, -space)
	atomic.AddInt64(&m.newInodes, -inodes)
	atomic.AddInt64(&m.baseMeta.usedSpace, space)
	atomic.AddInt64(&m.baseMeta.usedInodes, inodes)
}

func (m *rpcMeta) doLoad() ([]byte, error) {
	r, err := m.call(&RPCReq{Op: "doLoad"})
	if err != nil {
		return nil, err
	}
	return r.Bytes, nil
}

func (m *rpcMeta) doNewSession(sinfo []byte, update bool) error {
	for {
		r, err := m.call(&RPCReq{Op: "newSession", U64a: m.sid, Bytes: sinfo, Bool: update})
		if err != nil {
			return err
		}
		if !r.Bool { // session id taken
			v, err := m.incrCounter("nextSession", 1)
			if err != nil {
				return fmt.Errorf("get session ID: %s", err)
			}
			m.sid = uint64(v)
			m.conf.Sid = m.sid
			continue
		}
		return nil
	}
}

func (m *rpcMeta) doRefreshSession() error {
	_, err := m.call(&RPCReq{Op: "refreshSession", U64a: m.sid, Bytes: m.currentSessionInfo()})
	return err
}

func (m *rpcMeta) doFindStaleSessions(limit int) ([]uint64, error) {
	r, err := m.call(&RPCReq{Op: "findStaleSessions", Int: limit})
	if err != nil {
		return nil, err
	}
	return r.Sids, nil
}

func (m *rpcMeta) doCleanStaleSession(sid uint64) error {
	_, err := m.call(&RPCReq{Op: "cleanStaleSession", U64a: sid})
	return err
}

func (m *rpcMeta) doInit(format *Format, force bool) error {
	return fmt.Errorf("format the volume against the database, not through the metadata server")
}

func (m *rpcMeta) doDeleteSustainedInode(sid uint64, inode Ino) error {
	_, err := m.call(&RPCReq{Op: "deleteSustainedInode", U64a: sid, Ino: inode})
	return err
}

func (m *rpcMeta) doFindDeletedFiles(ts int64, limit int) (map[Ino]uint64, error) {
	r, err := m.call(&RPCReq{Op: "findDeletedFiles", I64a: ts, Int: limit})
	if err != nil {
		return nil, err
	}
	return r.Inodes, nil
}

func (m *rpcMeta) doDeleteFileData(inode Ino, length uint64) {
	if _, err := m.call(&RPCReq{Op: "deleteFileData", Ino: inode, U64a: length}); err != nil {
		logger.Warnf("delete data of inode %d: %s", inode, err)
	}
}

func (m *rpcMeta) doCleanupSlices(ctx Context, count *uint64) error {
	_, err := m.call(&RPCReq{Op: "cleanupSlices"})
	return err
}

func (m *rpcMeta) doCleanupDelayedSlices(ctx Context, edge int64) (int, error) {
	r, err := m.call(&RPCReq{Op: "cleanupDelayedSlices", I64a: edge})
	if err != nil {
		return 0, err
	}
	return r.Int, nil
}

func (m *rpcMeta) doDeleteSlice(id uint64, size uint32) error {
	_, err := m.call(&RPCReq{Op: "deleteSlice", U64a: id, U32a: size})
	return err
}

func (m *rpcMeta) attrReq(op string, ctx Context, inode Ino, attr *Attr) *RPCReq {
	r := &RPCReq{Op: op, Ctx: m.ctx(ctx, false), Ino: inode}
	if attr != nil {
		r.Attr = *attr
		r.Bool = true
	}
	return r
}

func (m *rpcMeta) doGetAttr(ctx Context, inode Ino, attr *Attr) syscall.Errno {
	if a, ok := m.cache.getAttr(inode); ok {
		if attr != nil {
			*attr = a
		}
		return 0
	}
	r, st := m.callErrno(m.attrReq("doGetAttr", ctx, inode, attr))
	if st == 0 {
		if r.Attr.Typ == TypeDirectory {
			m.cache.putAttr(inode, &r.Attr, rpcListTTL, r.Seq)
		}
		if attr != nil {
			*attr = r.Attr
		}
	}
	return st
}

func (m *rpcMeta) doSetAttr(ctx Context, inode Ino, set uint16, sugidclearmode uint8, attr *Attr, oldAttr *Attr) syscall.Errno {
	req := m.attrReq("doSetAttr", ctx, inode, attr)
	req.U16a, req.U8 = set, sugidclearmode
	r, st := m.callErrno(req)
	if r != nil && st == 0 {
		m.cache.refreshAttr(inode, &r.Attr)
	} else {
		m.cache.dropAttr(inode)
	}
	if r != nil {
		if attr != nil {
			*attr = r.Attr
		}
		if oldAttr != nil {
			*oldAttr = r.Attr2
		}
	}
	return st
}

func (m *rpcMeta) doLookup(ctx Context, parent Ino, name string, inode *Ino, attr *Attr) syscall.Errno {
	if ino, a, st, ok := m.cache.lookup(parent, name, attr != nil); ok {
		if st == 0 {
			if inode != nil {
				*inode = ino
			}
			if attr != nil {
				*attr = a
			}
		}
		return st
	}
	req := m.attrReq("doLookup", ctx, parent, attr)
	req.Name, req.U8 = name, 1
	gen := m.cache.generation()
	r, st := m.callErrno(req)
	if r != nil && r.Listed {
		m.cache.putListing(parent, r.Listing, gen, r.Seq)
	}
	switch st {
	case 0:
		if inode != nil {
			*inode = r.Ino
		}
		if attr != nil {
			*attr = r.Attr
			m.of.Update(r.Ino, attr)
		}
	case syscall.ENOENT:
		m.cache.putMissing(parent, name, r.Seq)
	}
	return st
}

func (m *rpcMeta) doMknod(ctx Context, parent Ino, name string, _type uint8, mode, cumask uint16, path string, inode *Ino, attr *Attr) syscall.Errno {
	req := m.attrReq("doMknod", ctx, parent, attr)
	req.Name, req.U8, req.U16a, req.U16b, req.Name2 = name, _type, mode, cumask, path
	if inode != nil {
		req.Ino2 = *inode
	}
	r, st := m.callErrno(req)
	m.cache.dropEntry(parent, name)
	if r != nil {
		if inode != nil {
			*inode = r.Ino
		}
		if attr != nil {
			*attr = r.Attr
		}
		if st == 0 {
			m.cache.putEntry(parent, name, r.Ino, &r.Attr, r.Seq)
		}
	}
	m.cache.changed(parent, name, st, true)
	return st
}

func (m *rpcMeta) doLink(ctx Context, inode, parent Ino, name string, attr *Attr) syscall.Errno {
	req := m.attrReq("doLink", ctx, inode, attr)
	req.Ino2, req.Name = parent, name
	r, st := m.callErrno(req)
	m.cache.dropEntry(parent, name)
	m.cache.dropAttr(inode)
	if r != nil {
		if attr != nil {
			*attr = r.Attr
		}
	}
	m.cache.changed(parent, name, st, true)
	return st
}

func skipTrash(s []bool) bool { return len(s) > 0 && s[0] }

func (m *rpcMeta) doUnlink(ctx Context, parent Ino, name string, attr *Attr, skipCheckTrash ...bool) syscall.Errno {
	req := &RPCReq{Op: "doUnlink", Ctx: m.ctx(ctx, true), Ino: parent, Name: name, Bool: skipTrash(skipCheckTrash)}
	if attr != nil {
		req.Attr = *attr
	}
	r, st := m.callErrno(req)
	m.cache.dropEntry(parent, name)
	if r != nil {
		if attr != nil {
			*attr = r.Attr
		}
		if r.Ino != 0 {
			m.cache.dropAttr(r.Ino)
			m.of.InvalidateChunk(r.Ino, invalidateAttrOnly)
		}
		if st == 0 {
			m.cache.putMissing(parent, name, r.Seq)
		}
	}
	m.cache.changed(parent, name, st, false)
	return st
}

func (m *rpcMeta) doRmdir(ctx Context, parent Ino, name string, inode *Ino, attr *Attr, skipCheckTrash ...bool) syscall.Errno {
	req := &RPCReq{Op: "doRmdir", Ctx: m.ctx(ctx, false), Ino: parent, Name: name, Bool: skipTrash(skipCheckTrash)}
	if attr != nil {
		req.Attr = *attr
	}
	r, st := m.callErrno(req)
	m.cache.dropEntry(parent, name)
	if r != nil {
		if inode != nil {
			*inode = r.Ino
		}
		if attr != nil {
			*attr = r.Attr
		}
		if r.Ino != 0 {
			m.cache.dropAttr(r.Ino)
		}
		if st == 0 {
			m.cache.putMissing(parent, name, r.Seq)
		}
	}
	m.cache.changed(parent, name, st, false)
	return st
}

func (m *rpcMeta) doBatchUnlink(ctx Context, parent Ino, entries []*Entry, delta *dirStat, skipCheckTrash ...bool) syscall.Errno {
	req := &RPCReq{Op: "doBatchUnlink", Ctx: m.ctx(ctx, true), Ino: parent, Entries: entries, Bool: skipTrash(skipCheckTrash)}
	r, st := m.callErrno(req)
	if r != nil && delta != nil {
		*delta = fromStat(r.Stat)
	}
	for _, e := range entries {
		m.of.InvalidateChunk(e.Inode, invalidateAttrOnly)
	}
	return st
}

func (m *rpcMeta) doReadlink(ctx Context, inode Ino, noatime bool) (int64, []byte, error) {
	r, err := m.call(&RPCReq{Op: "doReadlink", Ctx: m.ctx(ctx, false), Ino: inode, Bool: noatime})
	if err != nil {
		return 0, nil, err
	}
	if r.Errno != 0 {
		return 0, nil, nativeErrno(r.Errno)
	}
	return r.I64, r.Bytes, nil
}

func (m *rpcMeta) doReaddir(ctx Context, inode Ino, plus uint8, entries *[]*Entry, limit int) syscall.Errno {
	if limit < 0 {
		if cached, ok := m.cache.listing(inode); ok {
			*entries = append(*entries, cached...)
			return 0
		}
		plus = 1 // fetch attributes too, to keep the listing
	}
	gen := m.cache.generation()
	r, st := m.callErrno(&RPCReq{Op: "doReaddir", Ctx: m.ctx(ctx, false), Ino: inode, U8: plus, Int: limit})
	if st == 0 {
		*entries = append(*entries, r.Entries...)
		if plus != 0 {
			for _, e := range r.Entries {
				m.of.Update(e.Inode, e.Attr)
			}
		}
		if limit < 0 && len(r.Entries) <= rpcListMax {
			m.cache.putListing(inode, r.Entries, gen, r.Seq)
		}
	}
	return st
}

func (m *rpcMeta) doRename(ctx Context, parentSrc Ino, nameSrc string, parentDst Ino, nameDst string, flags uint32, inode, tinode *Ino, attr, tattr *Attr) syscall.Errno {
	req := &RPCReq{Op: "doRename", Ctx: m.ctx(ctx, true), Ino: parentSrc, Name: nameSrc, Ino2: parentDst, Name2: nameDst, U32a: flags}
	if attr != nil {
		req.Attr = *attr
	}
	r, st := m.callErrno(req)
	m.cache.dropEntry(parentSrc, nameSrc)
	m.cache.dropEntry(parentDst, nameDst)
	if r != nil {
		if inode != nil {
			*inode = r.Ino
		}
		if tinode != nil {
			*tinode = r.Ino2
		}
		if attr != nil {
			*attr = r.Attr
		}
		if tattr != nil {
			*tattr = r.Attr2
		}
		m.cache.dropAttr(r.Ino)
		if r.Ino2 != 0 {
			m.cache.dropAttr(r.Ino2)
			m.of.InvalidateChunk(r.Ino2, invalidateAttrOnly)
		}
		if st == 0 && flags&RenameExchange == 0 {
			m.cache.putMissing(parentSrc, nameSrc, r.Seq)
			m.cache.putEntry(parentDst, nameDst, r.Ino, &r.Attr, r.Seq)
		}
	}
	if flags&RenameExchange != 0 {
		m.cache.changed(parentSrc, nameSrc, st, true)
	} else {
		m.cache.changed(parentSrc, nameSrc, st, false)
	}
	m.cache.changed(parentDst, nameDst, st, true)
	return st
}

func (m *rpcMeta) doSetXattr(ctx Context, inode Ino, name string, value []byte, flags uint32) syscall.Errno {
	_, st := m.callErrno(&RPCReq{Op: "doSetXattr", Ctx: m.ctx(ctx, false), Ino: inode, Name: name, Bytes: value, U32a: flags})
	return st
}

func (m *rpcMeta) doRemoveXattr(ctx Context, inode Ino, name string) syscall.Errno {
	_, st := m.callErrno(&RPCReq{Op: "doRemoveXattr", Ctx: m.ctx(ctx, false), Ino: inode, Name: name})
	return st
}

func (m *rpcMeta) GetXattr(ctx Context, inode Ino, name string, vbuff *[]byte) syscall.Errno {
	r, st := m.callErrno(&RPCReq{Op: "GetXattr", Ctx: m.ctx(ctx, false), Ino: m.checkRoot(inode), Name: name})
	if st == 0 {
		*vbuff = r.Bytes
	}
	return st
}

func (m *rpcMeta) ListXattr(ctx Context, inode Ino, names *[]byte) syscall.Errno {
	r, st := m.callErrno(&RPCReq{Op: "ListXattr", Ctx: m.ctx(ctx, false), Ino: m.checkRoot(inode)})
	if st == 0 {
		*names = r.Bytes
	}
	return st
}

func (m *rpcMeta) doRepair(ctx Context, inode Ino, attr *Attr) syscall.Errno {
	return syscall.ENOTSUP
}

func (m *rpcMeta) doTouchAtime(ctx Context, inode Ino, attr *Attr, ts time.Time) (bool, error) {
	req := m.attrReq("doTouchAtime", ctx, inode, attr)
	req.I64a = ts.UnixNano()
	r, err := m.call(req)
	if err != nil {
		return false, err
	}
	if attr != nil {
		*attr = r.Attr
	}
	return r.Bool, nil
}

func (m *rpcMeta) doRead(ctx Context, inode Ino, indx uint32) ([]*slice, syscall.Errno) {
	r, st := m.callErrno(&RPCReq{Op: "doRead", Ctx: m.ctx(ctx, false), Ino: inode, U32a: indx})
	if st != 0 {
		return nil, st
	}
	return fromRPCSlices(r.Slices), 0
}

func (m *rpcMeta) doList(ctx Context, inode Ino) ([]*slice, syscall.Errno) {
	r, st := m.callErrno(&RPCReq{Op: "doList", Ctx: m.ctx(ctx, false), Ino: inode})
	if st != 0 {
		return nil, st
	}
	return fromRPCSlices(r.Slices), 0
}

func (m *rpcMeta) doWrite(ctx Context, inode Ino, indx uint32, off uint32, slice Slice, mtime time.Time, numSlices *int, delta *dirStat, attr *Attr) syscall.Errno {
	req := m.attrReq("doWrite", ctx, inode, attr)
	req.U32a, req.U32b, req.Slice, req.I64a = indx, off, slice, mtime.UnixNano()
	r, st := m.callErrno(req)
	if r != nil && st == 0 {
		m.cache.refreshAttr(inode, &r.Attr)
	} else {
		m.cache.dropAttr(inode)
	}
	if r != nil {
		*numSlices = r.Int
		*delta = fromStat(r.Stat)
		if attr != nil {
			*attr = r.Attr
		}
	}
	return st
}

func (m *rpcMeta) doTruncate(ctx Context, inode Ino, flags uint8, length uint64, delta *dirStat, attr *Attr, skipPermCheck bool) syscall.Errno {
	req := m.attrReq("doTruncate", ctx, inode, attr)
	req.U8, req.U64a, req.Bool = flags, length, skipPermCheck
	r, st := m.callErrno(req)
	if r != nil && st == 0 {
		m.cache.refreshAttr(inode, &r.Attr)
	} else {
		m.cache.dropAttr(inode)
	}
	if r != nil {
		*delta = fromStat(r.Stat)
		if attr != nil {
			*attr = r.Attr
		}
	}
	return st
}

func (m *rpcMeta) doFallocate(ctx Context, inode Ino, mode uint8, off uint64, size uint64, delta *dirStat, attr *Attr) syscall.Errno {
	req := m.attrReq("doFallocate", ctx, inode, attr)
	req.U8, req.U64a, req.U64b = mode, off, size
	r, st := m.callErrno(req)
	if r != nil && st == 0 {
		m.cache.refreshAttr(inode, &r.Attr)
	} else {
		m.cache.dropAttr(inode)
	}
	if r != nil {
		*delta = fromStat(r.Stat)
		if attr != nil {
			*attr = r.Attr
		}
	}
	return st
}

func (m *rpcMeta) doCompactChunk(inode Ino, indx uint32, origin []byte, ss []*slice, skipped int, pos uint32, id uint64, size uint32, delayed []byte) syscall.Errno {
	_, st := m.callErrno(&RPCReq{Op: "doCompactChunk", Ino: inode, U32a: indx, Bytes: origin, Slices: toRPCSlices(ss),
		Int: skipped, U32b: pos, U64a: id, U64b: uint64(size), Bytes2: delayed})
	return st
}

func (m *rpcMeta) CopyFileRange(ctx Context, fin Ino, offIn uint64, fout Ino, offOut uint64, size uint64, flags uint32, copied, outLength *uint64) syscall.Errno {
	return syscall.ENOTSUP
}

func (m *rpcMeta) doGetParents(ctx Context, inode Ino) map[Ino]int {
	r, err := m.call(&RPCReq{Op: "doGetParents", Ctx: m.ctx(ctx, false), Ino: inode})
	if err != nil {
		return nil
	}
	return r.Parents
}

func (m *rpcMeta) doUpdateDirStat(ctx Context, batch map[Ino]dirStat) error {
	stats := make(map[Ino]rpcStat, len(batch))
	for k, v := range batch {
		stats[k] = toStat(v)
	}
	_, err := m.call(&RPCReq{Op: "doUpdateDirStat", Stats: stats})
	return err
}

func (m *rpcMeta) doGetDirStat(ctx Context, ino Ino, trySync bool) (*dirStat, syscall.Errno) {
	r, st := m.callErrno(&RPCReq{Op: "doGetDirStat", Ino: ino, Bool: trySync})
	if st != 0 || r == nil || !r.Bool {
		return nil, st
	}
	d := fromStat(r.Stat)
	return &d, 0
}

func (m *rpcMeta) doSyncDirStat(ctx Context, ino Ino) (*dirStat, syscall.Errno) {
	r, st := m.callErrno(&RPCReq{Op: "doSyncDirStat", Ino: ino})
	if st != 0 || r == nil || !r.Bool {
		return nil, st
	}
	d := fromStat(r.Stat)
	return &d, 0
}

func (m *rpcMeta) doSyncVolumeStat(ctx Context, used, inodes int64) error {
	_, err := m.call(&RPCReq{Op: "doSyncVolumeStat", I64a: used, I64b: inodes})
	return err
}

func (m *rpcMeta) GetSession(sid uint64, detail bool) (*Session, error) {
	return nil, syscall.ENOTSUP
}

func (m *rpcMeta) ListSessions() ([]*Session, error) { return nil, syscall.ENOTSUP }

func (m *rpcMeta) cacheACLs(ctx Context) error {
	if m.getFormat().EnableACL {
		return fmt.Errorf("ACLs are not supported through the metadata server")
	}
	return nil
}

func (m *rpcMeta) doSetFacl(ctx Context, ino Ino, aclType uint8, rule *aclAPI.Rule) syscall.Errno {
	return syscall.ENOTSUP
}

func (m *rpcMeta) doGetFacl(ctx Context, ino Ino, aclType uint8, aclId uint32, rule *aclAPI.Rule) syscall.Errno {
	return syscall.ENOTSUP
}

func (m *rpcMeta) newDirHandler(inode Ino, plus bool, entries []*Entry) DirHandler {
	h := &dbDirHandler{
		dirHandler: dirHandler{
			inode:       inode,
			plus:        plus,
			initEntries: entries,
			fetcher:     m.dirFetcher,
			batchNum:    DirBatchNum["db"],
		},
	}
	h.batch, _ = h.fetch(Background(), 0)
	return h
}

func (m *rpcMeta) dirFetcher(ctx Context, inode Ino, cursor interface{}, offset, limit int, plus bool) (interface{}, []*Entry, error) {
	req := &RPCReq{Op: "dirFetch", Ino: inode, U64a: uint64(offset), Int: limit, Bool: plus}
	if c, ok := cursor.([]byte); ok {
		req.HasCursor, req.Bytes = true, c
	}
	r, err := m.call(req)
	if err != nil {
		return nil, nil, err
	}
	if len(r.Entries) == 0 {
		return nil, nil, nil
	}
	if plus {
		for _, e := range r.Entries {
			m.of.Update(e.Inode, e.Attr)
		}
	}
	return r.Bytes, r.Entries, nil
}

// Quotas: loaded and flushed through the server; editing them goes to the database.
func (m *rpcMeta) doGetQuota(ctx Context, qtype uint32, key uint64) (*Quota, error) {
	return nil, syscall.ENOTSUP
}
func (m *rpcMeta) doSetQuota(ctx Context, qtype uint32, key uint64, quota *Quota) (bool, error) {
	return false, syscall.ENOTSUP
}
func (m *rpcMeta) doDelQuota(ctx Context, qtype uint32, key uint64) error { return syscall.ENOTSUP }
func (m *rpcMeta) doLoadQuotas(ctx Context) (map[uint64]*Quota, map[uint64]*Quota, map[uint64]*Quota, error) {
	r, err := m.call(&RPCReq{Op: "doLoadQuotas"})
	if err != nil {
		return nil, nil, nil, err
	}
	if r.Bool {
		logger.Warnf("quotas are set on this volume; the metadata server does not enforce them for its clients yet")
	}
	return map[uint64]*Quota{}, map[uint64]*Quota{}, map[uint64]*Quota{}, nil
}
func (m *rpcMeta) doFlushQuotas(ctx Context, quotas []*iQuota) error { return nil }
func (m *rpcMeta) cleanUgUsage(ctx Context, qtype uint32) error      { return syscall.ENOTSUP }
func (m *rpcMeta) doScanSustainedInodes(ctx Context, fn func(uid, gid uint32, length uint64) error) error {
	return syscall.ENOTSUP
}

// Not used by a mount; run these against the database directly.
func (m *rpcMeta) scanAllChunks(ctx Context, ch chan<- cchunk, bar *utils.Bar) error {
	return syscall.ENOTSUP
}
func (m *rpcMeta) doCloneEntry(ctx Context, srcIno Ino, parent Ino, name string, ino Ino, attr *Attr, cmode uint8, cumask uint16, top bool) syscall.Errno {
	return syscall.ENOTSUP
}
func (m *rpcMeta) doBatchClone(ctx Context, srcParent Ino, dstParent Ino, entries []*Entry, cmode uint8, cumask uint16, result *batchCloneResult) syscall.Errno {
	return syscall.ENOTSUP
}
func (m *rpcMeta) doAttachDirNode(ctx Context, parent Ino, dstIno Ino, name string) syscall.Errno {
	return syscall.ENOTSUP
}
func (m *rpcMeta) doFindDetachedNodes(t time.Time) []Ino { return nil }
func (m *rpcMeta) doCleanupDetachedNode(ctx Context, detachedNode Ino) syscall.Errno {
	return syscall.ENOTSUP
}
func (m *rpcMeta) scanTrashSlices(Context, trashSliceScan) error     { return syscall.ENOTSUP }
func (m *rpcMeta) scanPendingSlices(Context, pendingSliceScan) error { return syscall.ENOTSUP }
func (m *rpcMeta) scanPendingFiles(Context, pendingFileScan) error   { return syscall.ENOTSUP }
func (m *rpcMeta) doStoreToken(ctx Context, token []byte) (uint32, syscall.Errno) {
	return 0, syscall.ENOTSUP
}
func (m *rpcMeta) doUpdateToken(ctx Context, id uint32, token []byte) syscall.Errno {
	return syscall.ENOTSUP
}
func (m *rpcMeta) doLoadToken(ctx Context, id uint32) ([]byte, syscall.Errno) {
	return nil, syscall.ENOTSUP
}
func (m *rpcMeta) doDeleteTokens(ctx Context, ids []uint32) syscall.Errno { return syscall.ENOTSUP }
func (m *rpcMeta) doListTokens(ctx Context) (map[uint32][]byte, syscall.Errno) {
	return nil, syscall.ENOTSUP
}
func (m *rpcMeta) doCleanupChangelog(ctx Context, maxAge time.Duration, maxLines int64) error {
	return nil
}
func (m *rpcMeta) ScanChangelog(ctx Context, last int64, handler func(ver int64, entry string) error) error {
	return syscall.ENOTSUP
}
func (m *rpcMeta) ListSlices(ctx Context, slices map[Ino][]Slice, scanPending, delete bool, showProgress func()) syscall.Errno {
	return syscall.ENOTSUP
}
func (m *rpcMeta) dump(ctx Context, opt *DumpOption, ch chan<- *dumpedResult) error {
	return syscall.ENOTSUP
}
func (m *rpcMeta) load(ctx Context, typ int, opt *LoadOption, val proto.Message) error {
	return syscall.ENOTSUP
}
func (m *rpcMeta) prepareLoad(ctx Context, opt *LoadOption) error { return syscall.ENOTSUP }
func (m *rpcMeta) DumpMeta(w io.Writer, root Ino, threads int, keepSecret, fast, skipTrash bool) error {
	return syscall.ENOTSUP
}
func (m *rpcMeta) LoadMeta(r io.Reader) error { return syscall.ENOTSUP }

// The NFS server mounts with nolocks/locallocks, so locks stay on the client.
func (m *rpcMeta) Flock(ctx Context, inode Ino, owner uint64, ltype uint32, block bool) syscall.Errno {
	return syscall.ENOTSUP
}
func (m *rpcMeta) Getlk(ctx Context, inode Ino, owner uint64, ltype *uint32, start, end *uint64, pid *uint32) syscall.Errno {
	return syscall.ENOTSUP
}
func (m *rpcMeta) Setlk(ctx Context, inode Ino, owner uint64, block bool, ltype uint32, start, end uint64, pid uint32) syscall.Errno {
	return syscall.ENOTSUP
}
func (m *rpcMeta) ListLocks(ctx context.Context, inode Ino) ([]PLockItem, []FLockItem, error) {
	return nil, nil, syscall.ENOTSUP
}

// ---------------------------------------------------------------- server

// RPCServer runs engine calls from ldrpc clients against a local SQL engine.
type RPCServer struct {
	m        *dbMeta
	seq      uint64 // counts changes; see publish
	wmu      sync.Mutex
	watchers map[uint64]*rpcWatcher
}

type rpcWatcher struct {
	mu       sync.Mutex
	items    []rpcInval
	overflow bool
	wake     chan struct{}
	last     time.Time
}

// ServeRPC answers ldrpc clients on l with the SQL engine m (from NewClient
// on a database URL). Each connection is served until it closes.
// Every connection must complete TLS and sign in with a device token that
// auth accepts (see meta_rpc_auth.go); there is no unauthenticated mode.
func ServeRPC(meta Meta, l net.Listener, auth *RPCAuth) error {
	m, ok := meta.(*dbMeta)
	if !ok {
		return fmt.Errorf("the metadata server needs a SQL database, got %s", meta.Name())
	}
	if auth == nil || auth.TLS == nil || len(auth.TLS.Certificates) == 0 && auth.TLS.GetCertificate == nil || auth.Verify == nil || auth.Account == "" {
		return fmt.Errorf("the metadata server needs a TLS certificate, a token verifier and the volume's account")
	}
	s := rpc.NewServer()
	if err := s.RegisterName("M", &RPCServer{m: m, watchers: map[uint64]*rpcWatcher{}}); err != nil {
		return err
	}
	for {
		conn, err := l.Accept()
		if err != nil {
			return err
		}
		if tc, ok := conn.(*net.TCPConn); ok {
			_ = tc.SetNoDelay(true)
			_ = tc.SetKeepAlive(true)
			_ = tc.SetKeepAlivePeriod(15 * time.Second)
		}
		go serveAuthed(s, auth, conn)
	}
}

func (s *RPCServer) context(c rpcCtx) Context {
	gids := c.Gids
	if len(gids) == 0 {
		gids = []uint32{0}
	}
	ctx := NewContext(c.Pid, c.Uid, gids).WithValue(rpcSidKey, c.Sid)
	if c.Open != nil {
		open := make(map[Ino]bool, len(c.Open))
		for _, ino := range c.Open {
			open[ino] = true
		}
		ctx = ctx.WithValue(rpcOpenKey, open)
	} else {
		ctx = ctx.WithValue(rpcOpenKey, map[Ino]bool{})
	}
	return ctx
}

func errStr(err error) string {
	if err == nil {
		return ""
	}
	return err.Error()
}

// Error numbers travel in Linux numbering: macOS numbers most errors above
// 34 differently (ENOTEMPTY is 39 on Linux and 66 on macOS, where 39 means
// EDESTADDRREQ), and a Mac client talks to a Linux server.
var rpcWireErrnos = []struct {
	wire   uint32
	native syscall.Errno
}{
	{11, syscall.EAGAIN}, {35, syscall.EDEADLK}, {36, syscall.ENAMETOOLONG}, {37, syscall.ENOLCK},
	{38, syscall.ENOSYS}, {39, syscall.ENOTEMPTY}, {40, syscall.ELOOP}, {61, ENOATTR},
	{75, syscall.EOVERFLOW}, {95, syscall.ENOTSUP}, {95, syscall.EOPNOTSUPP}, {110, syscall.ETIMEDOUT},
	{111, syscall.ECONNREFUSED}, {116, syscall.ESTALE}, {122, syscall.EDQUOT}, {125, syscall.ECANCELED},
}

// wireErrno is e's Linux number; numbers 1-34 other than 11 are the same on
// Linux and macOS, and anything else without a known equivalent is EIO.
func wireErrno(e syscall.Errno) uint32 {
	for _, w := range rpcWireErrnos {
		if w.native == e {
			return w.wire
		}
	}
	if e <= 34 {
		return uint32(e)
	}
	return uint32(syscall.EIO)
}

func nativeErrno(w uint32) syscall.Errno {
	for _, x := range rpcWireErrnos {
		if x.wire == w {
			return x.native
		}
	}
	if w <= 34 {
		return syscall.Errno(w)
	}
	return syscall.EIO
}

func errnoOf(err error) (uint32, string) {
	if err == nil {
		return 0, ""
	}
	var en syscall.Errno
	if errors.As(err, &en) {
		return wireErrno(en), ""
	}
	return 0, err.Error()
}

// Do runs one engine call.
func (s *RPCServer) Do(q *RPCReq, r *RPCResp) error {
	m := s.m
	if rpcTrace {
		t0 := time.Now()
		defer func() {
			logger.Infof("rpc %s ino=%d name=%q errno=%d %s", q.Op, q.Ino, q.Name, r.Errno, time.Since(t0))
		}()
	}
	if q.Op == "watch" {
		s.watch(q.U64a, r)
		return nil
	}
	r.Seq = atomic.LoadUint64(&s.seq)
	ctx := s.context(q.Ctx)
	var attr *Attr
	if q.Bool || q.Op == "doUnlink" || q.Op == "doRmdir" || q.Op == "doRename" || q.Op == "doMknod" {
		a := q.Attr
		attr = &a
	}
	setAttr := func() {
		if attr != nil {
			r.Attr = *attr
		}
	}
	var st syscall.Errno
	switch q.Op {
	case "getCounter":
		v, err := m.getCounter(q.Name)
		r.I64, r.Err = v, errStr(err)
	case "incrCounter":
		v, err := m.incrCounter(q.Name, q.I64a)
		r.I64, r.Err = v, errStr(err)
	case "setIfSmall":
		v, err := m.setIfSmall(q.Name, q.I64a, q.I64b)
		r.Bool, r.Err = v, errStr(err)
	case "flushStats":
		m.updateStats(q.I64a, q.I64b)
	case "doLoad":
		v, err := m.doLoad()
		r.Bytes, r.Err = v, errStr(err)
	case "newSession":
		ok, err := s.newSession(q.U64a, q.Bytes, q.Bool)
		r.Bool, r.Err = ok, errStr(err)
	case "refreshSession":
		r.Err = errStr(s.refreshSession(q.U64a, q.Bytes))
	case "findStaleSessions":
		v, err := m.doFindStaleSessions(q.Int)
		r.Sids, r.Err = v, errStr(err)
	case "cleanStaleSession":
		r.Err = errStr(m.doCleanStaleSession(q.U64a))
	case "deleteSustainedInode":
		r.Err = errStr(m.doDeleteSustainedInode(q.U64a, q.Ino))
	case "findDeletedFiles":
		v, err := m.doFindDeletedFiles(q.I64a, q.Int)
		r.Inodes, r.Err = v, errStr(err)
	case "deleteFileData":
		m.doDeleteFileData(q.Ino, q.U64a)
	case "cleanupSlices":
		var n uint64
		r.Err = errStr(m.doCleanupSlices(ctx, &n))
	case "cleanupDelayedSlices":
		v, err := m.doCleanupDelayedSlices(ctx, q.I64a)
		r.Int, r.Err = v, errStr(err)
	case "deleteSlice":
		r.Err = errStr(m.doDeleteSlice(q.U64a, q.U32a))
	case "doGetAttr":
		if attr == nil {
			attr = &Attr{}
		}
		st = m.doGetAttr(ctx, q.Ino, attr)
		setAttr()
	case "doSetAttr":
		var old Attr
		st = m.doSetAttr(ctx, q.Ino, q.U16a, q.U8, attr, &old)
		setAttr()
		r.Attr2 = old
	case "doLookup":
		var ino Ino
		st = m.doLookup(ctx, q.Ino, q.Name, &ino, attr)
		r.Ino = ino
		setAttr()
		if (st == 0 || st == syscall.ENOENT) && q.U8 == 1 {
			r.Listing, r.Listed = s.list(ctx, q.Ino)
		}
	case "doMknod":
		ino := q.Ino2
		st = m.doMknod(ctx, q.Ino, q.Name, q.U8, q.U16a, q.U16b, q.Name2, &ino, attr)
		r.Ino = ino
		setAttr()
	case "doLink":
		st = m.doLink(ctx, q.Ino, q.Ino2, q.Name, attr)
		setAttr()
	case "doUnlink":
		// the engine does not report the inode it removed; when the client
		// has files open, look it up in the same request so the client can
		// drop that file's cached attributes
		if len(q.Ctx.Open) > 0 || s.watched() {
			var ino Ino
			if m.doLookup(ctx, q.Ino, q.Name, &ino, nil) == 0 {
				r.Ino = ino
			}
		}
		st = m.doUnlink(ctx, q.Ino, q.Name, attr, q.Bool)
		setAttr()
	case "doRmdir":
		var ino Ino
		st = m.doRmdir(ctx, q.Ino, q.Name, &ino, attr, q.Bool)
		r.Ino = ino
		setAttr()
	case "doBatchUnlink":
		var d dirStat
		st = m.doBatchUnlink(ctx, q.Ino, q.Entries, &d, q.Bool)
		r.Stat = toStat(d)
	case "doReadlink":
		at, target, err := m.doReadlink(ctx, q.Ino, q.Bool)
		r.I64, r.Bytes = at, target
		r.Errno, r.Err = errnoOf(err)
	case "doReaddir":
		var entries []*Entry
		st = m.doReaddir(ctx, q.Ino, q.U8, &entries, q.Int)
		r.Entries = entries
	case "doRename":
		var ino, tino Ino
		var tattr Attr
		st = m.doRename(ctx, q.Ino, q.Name, q.Ino2, q.Name2, q.U32a, &ino, &tino, attr, &tattr)
		r.Ino, r.Ino2, r.Attr2 = ino, tino, tattr
		setAttr()
	case "doSetXattr":
		st = m.doSetXattr(ctx, q.Ino, q.Name, q.Bytes, q.U32a)
	case "doRemoveXattr":
		st = m.doRemoveXattr(ctx, q.Ino, q.Name)
	case "GetXattr":
		var v []byte
		st = m.GetXattr(ctx, q.Ino, q.Name, &v)
		r.Bytes = v
	case "ListXattr":
		var v []byte
		st = m.ListXattr(ctx, q.Ino, &v)
		r.Bytes = v
	case "doTouchAtime":
		ok, err := m.doTouchAtime(ctx, q.Ino, attr, time.Unix(0, q.I64a))
		r.Bool, r.Err = ok, errStr(err)
		setAttr()
	case "doRead":
		ss, e := m.doRead(ctx, q.Ino, q.U32a)
		st, r.Slices = e, toRPCSlices(ss)
	case "doList":
		ss, e := m.doList(ctx, q.Ino)
		st, r.Slices = e, toRPCSlices(ss)
	case "doWrite":
		var n int
		var d dirStat
		if attr == nil {
			attr = &Attr{}
		}
		st = m.doWrite(ctx, q.Ino, q.U32a, q.U32b, q.Slice, time.Unix(0, q.I64a), &n, &d, attr)
		r.Int, r.Stat = n, toStat(d)
		setAttr()
	case "doTruncate":
		var d dirStat
		if attr == nil {
			attr = &Attr{}
		}
		st = m.doTruncate(ctx, q.Ino, q.U8, q.U64a, &d, attr, q.Bool)
		r.Stat = toStat(d)
		setAttr()
	case "doFallocate":
		var d dirStat
		if attr == nil {
			attr = &Attr{}
		}
		st = m.doFallocate(ctx, q.Ino, q.U8, q.U64a, q.U64b, &d, attr)
		r.Stat = toStat(d)
		setAttr()
	case "doCompactChunk":
		st = m.doCompactChunk(q.Ino, q.U32a, q.Bytes, fromRPCSlices(q.Slices), q.Int, q.U32b, q.U64a, uint32(q.U64b), q.Bytes2)
	case "doGetParents":
		r.Parents = m.doGetParents(ctx, q.Ino)
	case "doUpdateDirStat":
		batch := make(map[Ino]dirStat, len(q.Stats))
		for k, v := range q.Stats {
			batch[k] = fromStat(v)
		}
		r.Err = errStr(m.doUpdateDirStat(ctx, batch))
	case "doGetDirStat":
		d, e := m.doGetDirStat(ctx, q.Ino, q.Bool)
		st = e
		if d != nil {
			r.Bool, r.Stat = true, toStat(*d)
		}
	case "doSyncDirStat":
		d, e := m.doSyncDirStat(ctx, q.Ino)
		st = e
		if d != nil {
			r.Bool, r.Stat = true, toStat(*d)
		}
	case "doSyncVolumeStat":
		r.Err = errStr(m.doSyncVolumeStat(ctx, q.I64a, q.I64b))
	case "doLoadQuotas":
		d, u, g, err := m.doLoadQuotas(ctx)
		r.Bool, r.Err = len(d)+len(u)+len(g) > 0, errStr(err)
	case "dirFetch":
		var cursor interface{}
		if q.HasCursor {
			cursor = q.Bytes
		}
		next, entries, err := m.getDirFetcher()(ctx, q.Ino, cursor, int(q.U64a), q.Int, q.Bool)
		r.Entries, r.Err = entries, errStr(err)
		if b, ok := next.([]byte); ok {
			r.Bytes = b
		}
	default:
		return fmt.Errorf("unknown metadata operation %q", q.Op)
	}
	if st == 0 && r.Err == "" {
		switch q.Op {
		case "doMknod":
			s.publish(q.Ctx.Wid, rpcInval{Dir: q.Ino})
		case "doLink":
			s.publish(q.Ctx.Wid, rpcInval{Dir: q.Ino2}, rpcInval{Ino: q.Ino})
		case "doUnlink":
			s.publish(q.Ctx.Wid, rpcInval{Dir: q.Ino}, rpcInval{Ino: r.Ino})
		case "doRmdir":
			s.publish(q.Ctx.Wid, rpcInval{Dir: q.Ino}, rpcInval{Dir: r.Ino}, rpcInval{Ino: r.Ino})
		case "doRename":
			s.publish(q.Ctx.Wid, rpcInval{Dir: q.Ino}, rpcInval{Dir: q.Ino2}, rpcInval{Ino: r.Ino}, rpcInval{Ino: r.Ino2})
		case "doBatchUnlink":
			items := []rpcInval{{Dir: q.Ino}}
			for _, e := range q.Entries {
				items = append(items, rpcInval{Ino: e.Inode})
			}
			s.publish(q.Ctx.Wid, items...)
		case "doSetAttr", "doWrite", "doTruncate", "doFallocate":
			s.publish(q.Ctx.Wid, rpcInval{Ino: q.Ino})
		}
	}
	r.Errno = wireErrno(st) | r.Errno
	return nil
}

// list returns the entries, with attributes, of a directory of up to
// rpcListMax entries.
func (s *RPCServer) list(ctx Context, dir Ino) ([]*Entry, bool) {
	_, entries, err := s.m.getDirFetcher()(ctx, dir, nil, 0, rpcListMax+1, true)
	if err != nil || len(entries) > rpcListMax {
		return nil, false
	}
	return entries, true
}

func (s *RPCServer) watched() bool {
	s.wmu.Lock()
	defer s.wmu.Unlock()
	return len(s.watchers) > 1
}

// publish queues a change for every watching client but the one that made it.
func (s *RPCServer) publish(origin uint64, items ...rpcInval) {
	s.wmu.Lock()
	defer s.wmu.Unlock()
	seq := atomic.AddUint64(&s.seq, 1)
	for id, w := range s.watchers {
		if id == origin {
			continue
		}
		w.mu.Lock()
		if time.Since(w.last) > time.Minute {
			w.mu.Unlock()
			delete(s.watchers, id) // gone; it starts afresh if it comes back
			continue
		}
		if len(w.items) > 100000 {
			w.items, w.overflow = nil, true
		}
		if !w.overflow {
			for _, it := range items {
				if it.Dir != 0 || it.Ino != 0 {
					it.Seq = seq
					w.items = append(w.items, it)
				}
			}
		}
		w.mu.Unlock()
		select {
		case w.wake <- struct{}{}:
		default:
		}
	}
}

// watch answers with the changes queued for client id, waiting up to 20 s
// for one. A new watcher answers at once with Bool set: the client must drop
// what it cached before, since it may have missed changes.
func (s *RPCServer) watch(id uint64, r *RPCResp) {
	s.wmu.Lock()
	w, ok := s.watchers[id]
	if !ok {
		w = &rpcWatcher{wake: make(chan struct{}, 1), last: time.Now()}
		s.watchers[id] = w
	}
	s.wmu.Unlock()
	if !ok {
		r.Bool = true
		return
	}
	w.mu.Lock()
	w.last = time.Now()
	empty := len(w.items) == 0 && !w.overflow
	w.mu.Unlock()
	if empty {
		select {
		case <-w.wake:
		case <-time.After(20 * time.Second):
		}
	}
	w.mu.Lock()
	r.Invals, r.Bool = w.items, w.overflow
	w.items, w.overflow, w.last = nil, false, time.Now()
	w.mu.Unlock()
}

// newSession records a client's session under the id the client chose. It
// reports false when the id is taken, and the client picks another.
func (s *RPCServer) newSession(sid uint64, info []byte, update bool) (bool, error) {
	m := s.m
	beans := session2{Sid: sid, Expire: m.expireTime(), Info: info}
	if update {
		return true, m.txn(func(se *xorm.Session) error {
			_, err := se.Cols("expire", "info").Update(&beans, &session2{Sid: sid})
			return err
		})
	}
	err := m.txn(func(se *xorm.Session) error { return mustInsert(se, &beans) })
	if err != nil && isDuplicateEntryErr(err) {
		return false, nil
	}
	return err == nil, err
}

func (s *RPCServer) refreshSession(sid uint64, info []byte) error {
	m := s.m
	return m.txn(func(se *xorm.Session) error {
		n, err := se.Cols("Expire").Update(&session2{Expire: m.expireTime()}, &session2{Sid: sid})
		if err == nil && n == 0 {
			logger.Warnf("Session %d was stale and cleaned up, but now it comes back again", sid)
			err = mustInsert(se, &session2{sid, m.expireTime(), info})
		}
		return err
	})
}

// ---------------------------------------------------------------- client cache

// The client caches what its own changes told it (a created or renamed
// file's entry and attributes) for as long as the entry and attribute caches
// above it (1 s). A lookup that is not cached fetches the whole directory
// with attributes in the same request (up to rpcListMax entries); for a
// quarter of a second that listing answers lookups of names it holds,
// lookups of missing AppleDouble names and directory listings, so another
// device's changes still show up quickly. Directory attributes fetched on
// their own are kept as long. A missing name is remembered for 50 ms.
const (
	rpcCacheTTL = time.Second
	rpcListTTL  = 250 * time.Millisecond
	// a name found missing is remembered only long enough to answer the
	// repeated lookups of one operation
	rpcMissingTTL = 50 * time.Millisecond
	// While the server's change notices arrive (rpcMeta.watch), everything
	// is kept this long, and a listing also answers for missing names.
	rpcWatchTTL = 10 * time.Second
)

type rpcEntryKey struct {
	parent Ino
	name   string
}

type rpcEntry struct {
	ino Ino // 0: the name does not exist
	exp time.Time
	gen uint64 // the directory's dirGen when cached
}

type rpcAttr struct {
	attr Attr
	exp  time.Time
}

type rpcCache struct {
	sync.Mutex
	entries map[rpcEntryKey]rpcEntry
	attrs   map[Ino]rpcAttr
	// Complete name lists of directories, from lookups that missed (macOS
	// looks up several names, such as "._name", for each file it creates,
	// renames or removes). Kept for rpcListTTL and updated by this client's
	// own changes.
	dirs map[Ino]*rpcDir
	// changes counts this client's finished changes to directory entries; a
	// listing fetched while one finished may miss it and is not kept.
	changes uint64
	puts    int
	// watching: the server's change notices are arriving. invalSeq is the
	// newest notice applied; a reply that started before it may predate
	// that change and is not cached. dirGen counts notices per directory.
	watching bool
	invalSeq uint64
	dirGen   map[Ino]uint64
}

type rpcDir struct {
	names map[string]bool
	exp   time.Time
}

// a directory with more entries than this is not listed for missing names
const rpcListMax = 4096

func newRPCCache() rpcCache {
	return rpcCache{entries: make(map[rpcEntryKey]rpcEntry), attrs: make(map[Ino]rpcAttr), dirs: make(map[Ino]*rpcDir), dirGen: make(map[Ino]uint64)}
}

// ttl is how long to keep something: base, or rpcWatchTTL while watching.
// Called with the lock held.
func (c *rpcCache) ttl(base time.Duration) time.Duration {
	if c.watching {
		return rpcWatchTTL
	}
	return base
}

// stale reports whether a reply that started at server change seq may be
// older than a change already applied. Called with the lock held.
func (c *rpcCache) stale(seq uint64) bool { return seq < c.invalSeq }

func (c *rpcCache) flush() {
	c.entries = make(map[rpcEntryKey]rpcEntry)
	c.attrs = make(map[Ino]rpcAttr)
	c.dirs = make(map[Ino]*rpcDir)
	c.dirGen = make(map[Ino]uint64)
	c.changes++
}

// unwatch drops everything kept on the strength of change notices.
func (c *rpcCache) unwatch() {
	c.Lock()
	defer c.Unlock()
	if c.watching {
		c.watching = false
		c.flush()
	}
}

// invalidate applies change notices; reset means some may have been missed.
func (c *rpcCache) invalidate(items []rpcInval, reset bool) {
	c.Lock()
	defer c.Unlock()
	if reset {
		// a new watcher, perhaps on a restarted server whose counter began
		// again at 0: drop everything and start counting afresh
		c.flush()
		c.invalSeq = 0
		c.watching = true
		return
	}
	c.watching = true // the server kept this client's queue: nothing was missed
	for _, it := range items {
		if it.Dir != 0 {
			c.dirGen[it.Dir]++
			delete(c.dirs, it.Dir)
			delete(c.attrs, it.Dir)
		}
		if it.Ino != 0 {
			delete(c.attrs, it.Ino)
		}
		if it.Seq > c.invalSeq {
			c.invalSeq = it.Seq
		}
	}
	if len(items) > 0 {
		c.changes++
	}
}

func (c *rpcCache) generation() uint64 {
	c.Lock()
	defer c.Unlock()
	return c.changes
}

func (c *rpcCache) putListing(dir Ino, entries []*Entry, gen, seq uint64) {
	now := time.Now()
	c.Lock()
	defer c.Unlock()
	if c.changes != gen || c.stale(seq) {
		return
	}
	exp := now.Add(c.ttl(rpcListTTL))
	dg := c.dirGen[dir]
	d := &rpcDir{names: make(map[string]bool, len(entries)), exp: exp}
	for _, e := range entries {
		name := string(e.Name)
		d.names[name] = true
		if e.Attr != nil && e.Attr.Full {
			c.entries[rpcEntryKey{dir, name}] = rpcEntry{e.Inode, exp, dg}
			c.attrs[e.Inode] = rpcAttr{*e.Attr, exp}
		}
	}
	c.dirs[dir] = d
	c.prune(now)
}

// listing returns a fresh listing of dir with attributes, sorted by name.
func (c *rpcCache) listing(dir Ino) ([]*Entry, bool) {
	now := time.Now()
	c.Lock()
	defer c.Unlock()
	d, ok := c.dirs[dir]
	if !ok || now.After(d.exp) {
		return nil, false
	}
	out := make([]*Entry, 0, len(d.names))
	for name := range d.names {
		e, ok := c.entries[rpcEntryKey{dir, name}]
		if !ok || e.ino == 0 || now.After(e.exp) || e.gen != c.dirGen[dir] {
			return nil, false
		}
		a, ok := c.attrs[e.ino]
		if !ok || now.After(a.exp) {
			return nil, false
		}
		attr := a.attr
		out = append(out, &Entry{Inode: e.ino, Name: []byte(name), Attr: &attr})
	}
	sort.Slice(out, func(i, j int) bool { return bytes.Compare(out[i].Name, out[j].Name) < 0 })
	return out, true
}

// bump records a change by this client, so a listing fetched meanwhile is
// not kept.
func (c *rpcCache) bump() {
	c.Lock()
	c.changes++
	c.Unlock()
}

// changed records that this client added (or removed) name in dir; st is
// the result. When the outcome is unknown the listing is dropped.
func (c *rpcCache) changed(dir Ino, name string, st syscall.Errno, added bool) {
	c.Lock()
	defer c.Unlock()
	c.changes++
	delete(c.attrs, dir) // its mtime changed
	d, ok := c.dirs[dir]
	if !ok {
		return
	}
	switch {
	case st == 0:
		d.names[name] = added
		if !added {
			delete(d.names, name)
		}
	case st == syscall.EEXIST && added, st == syscall.ENOENT && !added:
		// the name was already there (or already gone): an answer from
		// another client's change; the listing is out of date
		delete(c.dirs, dir)
	case st == syscall.ENOTEMPTY, st == syscall.EPERM, st == syscall.EACCES, st == syscall.EINVAL, st == syscall.ENOSPC, st == syscall.EDQUOT:
		// refused without a change
	default:
		delete(c.dirs, dir)
	}
}

// prune drops expired items now and then; called with the lock held.
func (c *rpcCache) prune(now time.Time) {
	c.puts++
	if c.puts < 4096 {
		return
	}
	c.puts = 0
	for k, e := range c.entries {
		if now.After(e.exp) {
			delete(c.entries, k)
		}
	}
	for k, a := range c.attrs {
		if now.After(a.exp) {
			delete(c.attrs, k)
		}
	}
	for k, d := range c.dirs {
		if now.After(d.exp) {
			delete(c.dirs, k)
		}
	}
}

func (c *rpcCache) getAttr(ino Ino) (Attr, bool) {
	c.Lock()
	defer c.Unlock()
	a, ok := c.attrs[ino]
	if !ok || time.Now().After(a.exp) {
		return Attr{}, false
	}
	return a.attr, true
}

func (c *rpcCache) putAttr(ino Ino, attr *Attr, ttl time.Duration, seq uint64) {
	if ino == 0 || !attr.Full {
		return
	}
	now := time.Now()
	c.Lock()
	if c.stale(seq) {
		c.Unlock()
		return
	}
	c.attrs[ino] = rpcAttr{*attr, now.Add(c.ttl(ttl))}
	c.prune(now)
	c.Unlock()
}

// refreshAttr replaces cached attributes with newer ones from a change.
func (c *rpcCache) refreshAttr(ino Ino, attr *Attr) {
	c.Lock()
	c.changes++
	if old, ok := c.attrs[ino]; ok {
		if attr.Full {
			c.attrs[ino] = rpcAttr{*attr, old.exp}
		} else {
			delete(c.attrs, ino)
		}
	}
	c.Unlock()
}

func (c *rpcCache) dropAttr(ino Ino) {
	c.Lock()
	c.changes++
	delete(c.attrs, ino)
	c.Unlock()
}

// lookup answers from the cache: ok is false on a miss.
func (c *rpcCache) lookup(parent Ino, name string, wantAttr bool) (Ino, Attr, syscall.Errno, bool) {
	now := time.Now()
	c.Lock()
	defer c.Unlock()
	e, ok := c.entries[rpcEntryKey{parent, name}]
	if !ok || now.After(e.exp) || e.gen != c.dirGen[parent] {
		// A listing answers only for AppleDouble names ("._name"), which
		// only macOS itself looks up, around each create, rename and delete.
		// Another name may have been created since the listing was taken,
		// and a stale "missing" answer can stick in macOS's own cache of
		// missing names, so those go to the server.
		if c.watching || rpcListingMissing || strings.HasPrefix(name, "._") {
			if d, ok := c.dirs[parent]; ok && now.Before(d.exp) && !d.names[name] {
				return 0, Attr{}, syscall.ENOENT, true
			}
		}
		return 0, Attr{}, 0, false
	}
	if e.ino == 0 {
		return 0, Attr{}, syscall.ENOENT, true
	}
	a, ok := c.attrs[e.ino]
	if wantAttr && (!ok || now.After(a.exp)) {
		return 0, Attr{}, 0, false
	}
	return e.ino, a.attr, 0, true
}

func (c *rpcCache) putEntry(parent Ino, name string, ino Ino, attr *Attr, seq uint64) {
	if ino == 0 || !attr.Full {
		return
	}
	now := time.Now()
	c.Lock()
	if c.stale(seq) {
		c.Unlock()
		return
	}
	exp := now.Add(c.ttl(rpcCacheTTL))
	c.entries[rpcEntryKey{parent, name}] = rpcEntry{ino, exp, c.dirGen[parent]}
	c.attrs[ino] = rpcAttr{*attr, exp}
	c.prune(now)
	c.Unlock()
}

func (c *rpcCache) putMissing(parent Ino, name string, seq uint64) {
	now := time.Now()
	c.Lock()
	if c.stale(seq) {
		c.Unlock()
		return
	}
	c.entries[rpcEntryKey{parent, name}] = rpcEntry{0, now.Add(c.ttl(rpcMissingTTL)), c.dirGen[parent]}
	c.prune(now)
	c.Unlock()
}

func (c *rpcCache) dropEntry(parent Ino, name string) {
	c.Lock()
	delete(c.entries, rpcEntryKey{parent, name})
	c.Unlock()
}
