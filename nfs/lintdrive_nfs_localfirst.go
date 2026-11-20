// Copied into JuiceFS's cmd package by nfs/build.sh. Local-first mode for
// `lintdrive-juicefs nfs --local-first DIR`: file operations are answered from
// a directory on this computer and sent to the shared volume in the
// background. See docs/local-first.md for the design.
//
// This file does not use JuiceFS directly: the shared volume is any
// lfLower (the NFS server's jfsBilly), so it is unit-tested against a plain
// directory.

package cmd

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/signal"
	"path"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/go-git/go-billy/v5"
	nfsfile "github.com/willscott/go-nfs/file"
)

// lfLower is the shared volume as the NFS server sees it.
type lfLower interface {
	billy.Filesystem
	billy.Change
}

// lfSig identifies one version of a file on the shared volume.
type lfSig struct {
	Ino   uint64 `json:"i"`
	Size  int64  `json:"s"`
	Mtime int64  `json:"m"`
	Dir   bool   `json:"d,omitempty"`
}

func lfSigOf(fi os.FileInfo) *lfSig {
	if fi == nil {
		return nil
	}
	s := &lfSig{Size: fi.Size(), Mtime: fi.ModTime().UnixNano(), Dir: fi.IsDir()}
	if info := nfsfile.GetInfo(fi); info != nil {
		s.Ino = info.Fileid
	}
	if s.Dir {
		s.Size, s.Mtime = 0, 0 // a directory's size and time change with its entries
	}
	return s
}

func lfSame(a, b *lfSig) bool {
	if a == nil || b == nil {
		return a == nil && b == nil
	}
	return *a == *b
}

// lfRec is one journal record: an acknowledged change not yet known to be on
// the shared volume.
type lfRec struct {
	Seq  uint64 `json:"q"`
	Op   string `json:"o"` // put, mkdir, rm, mv
	Path string `json:"p"`
	To   string `json:"t,omitempty"`
	At   int64  `json:"at"`
	// Base is the shared volume's version this change was made against:
	// for put, what the file was when this computer last had it in sync
	// (null: it did not exist); for rm, what is being deleted; for mv, what
	// the target replaces.
	Base    *lfSig `json:"b,omitempty"`
	HasBase bool   `json:"hb,omitempty"`
}

// lfSnapshot is the state saved after the background sync applies records.
type lfSnapshot struct {
	Journal uint64            `json:"journal"` // records up to here are included
	Applied uint64            `json:"applied"` // records up to here are on the shared volume
	Known   map[string]*lfSig `json:"known"`
	Dirty   map[string]bool   `json:"dirty"`
	White   map[string]bool   `json:"white"`
	Opaque  map[string]bool   `json:"opaque"`
}

const (
	lfUploadPrefix = ".lf-up-"
	lfCopyUpLimit  = 64 << 20 // larger lower-only files are renamed on the shared volume directly
	lfListingTTL   = 30 * time.Second
	// A listing taking longer than this counts as the shared volume being
	// unreachable. Far clients need several round trips per listing
	// (about 1.5 s at 200 ms), so it is generous.
	lfFetchTimeout = 10 * time.Second
	lfQuiet        = 300 * time.Millisecond
	// Listings re-read in the background are those used in the last few
	// seconds; others are read again when next used.
	lfRefreshUsed = 5 * time.Second
)

var lfDebug = os.Getenv("LINTDRIVE_LF_DEBUG") != ""

var lfLogf = func(format string, args ...interface{}) { fmt.Fprintf(os.Stderr, format+"\n", args...) }

type lfListing struct {
	ents    map[string]os.FileInfo
	self    os.FileInfo // the directory's attributes, read just before ents
	sum     string      // names and versions in ents
	changed time.Time   // when this process last saw ents change
	ahead   bool        // read ahead of use; its subdirectories not yet read ahead
	fetched time.Time
	used    time.Time
}

// localFirst is the billy.Filesystem go-nfs serves in local-first mode.
type localFirst struct {
	lower  lfLower
	dir    string // state directory
	upper  string // dir/upper: this computer's copy of every file written here
	device string

	mu      sync.Mutex
	known   map[string]*lfSig // shared volume's version of a path when last in sync; nil = absent
	knownAt map[string]time.Time
	dirty   map[string]bool // changed here since last uploaded
	gen     map[string]uint64
	touched map[string]time.Time // last change here, in memory only
	sent    map[uint64]*lfSig    // what this process uploaded, by shared inode; a rename keeps both
	white   map[string]bool      // deleted here; may still exist on the shared volume
	opaque  map[string]bool      // made here; the shared volume's content below is not merged
	queue   []lfRec
	seq     uint64 // last journal record written
	applied uint64

	jmu     sync.Mutex // journal writes
	journal *os.File
	jsize   int64
	smu     sync.Mutex // journal fsyncs
	synced  int64

	lmu       sync.Mutex
	listings  map[string]*lfListing
	fetchFail time.Time // last time the shared volume did not answer a listing
	rootInfo  os.FileInfo
	pinned    map[string]lfPinned // directory attributes as of a listing just served

	copyMu sync.Mutex
	bgSem  chan struct{} // background refreshes at once
	raSem  chan struct{} // read-ahead listing reads at once
	wake   chan struct{}
	stop   chan struct{}
	done   chan struct{}

	stMu      sync.Mutex
	contact   time.Time // last answer from the shared volume
	online    bool
	lastErr   string
	conflicts int
	lastSync  time.Time
}

func newLocalFirst(lower lfLower, dir, device string) (*localFirst, error) {
	if device == "" {
		device, _ = os.Hostname()
	}
	l := &localFirst{
		lower: lower, dir: dir, upper: filepath.Join(dir, "upper"), device: device,
		known: map[string]*lfSig{}, knownAt: map[string]time.Time{}, dirty: map[string]bool{},
		gen: map[string]uint64{}, touched: map[string]time.Time{}, sent: map[uint64]*lfSig{}, white: map[string]bool{}, opaque: map[string]bool{},
		bgSem: make(chan struct{}, 4), raSem: make(chan struct{}, 16), listings: map[string]*lfListing{}, pinned: map[string]lfPinned{}, wake: make(chan struct{}, 1),
		stop: make(chan struct{}), done: make(chan struct{}), online: true,
	}
	for _, d := range []string{l.upper, filepath.Join(dir, "tmp")} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return nil, err
		}
	}
	if err := l.load(); err != nil {
		return nil, err
	}
	return l, nil
}

// load restores the saved state and the journal's records after it.
func (l *localFirst) load() error {
	var snap lfSnapshot
	if b, err := os.ReadFile(filepath.Join(l.dir, "state.json")); err == nil {
		if err := json.Unmarshal(b, &snap); err != nil {
			return fmt.Errorf("local-first state: %w", err)
		}
		for k, v := range snap.Known {
			l.known[k] = v
		}
		for k := range snap.Dirty {
			l.dirty[k] = true
		}
		for k := range snap.White {
			l.white[k] = true
		}
		for k := range snap.Opaque {
			l.opaque[k] = true
		}
	} else if !os.IsNotExist(err) {
		return err
	}
	l.seq, l.applied = snap.Journal, snap.Applied
	jpath := filepath.Join(l.dir, "journal")
	f, err := os.OpenFile(jpath, os.O_RDWR|os.O_CREATE, 0o600)
	if err != nil {
		return err
	}
	var good int64
	r := bufio.NewReader(f)
	for {
		line, err := r.ReadBytes('\n')
		if err != nil {
			break // a torn last record was never acknowledged
		}
		var rec lfRec
		if json.Unmarshal(line, &rec) != nil {
			break
		}
		good += int64(len(line))
		if rec.Seq > snap.Journal {
			l.localEffect(rec)
			l.seq = rec.Seq
		}
		if rec.Seq > snap.Applied {
			l.queue = append(l.queue, rec)
		}
	}
	if err := f.Truncate(good); err != nil {
		return err
	}
	if _, err := f.Seek(good, io.SeekStart); err != nil {
		return err
	}
	l.journal, l.jsize, l.synced = f, good, good
	if len(l.queue) > 0 {
		lfLogf("local-first: %d changes from before the restart still to upload", len(l.queue))
	}
	return nil
}

// localEffect replays a record's effect on the in-memory state at restart.
// The files themselves were already changed in the upper directory.
func (l *localFirst) localEffect(r lfRec) {
	switch r.Op {
	case "put":
		l.dirty[r.Path] = true
		if r.HasBase {
			l.known[r.Path] = r.Base
		}
	case "mkdir":
		l.opaque[r.Path] = true
	case "rm":
		l.forget(r.Path)
		l.white[r.Path] = true
	case "mv":
		l.move(r.Path, r.To)
		l.white[r.Path] = true
	}
}

// append writes a record and waits until it is on disk. Callers hold l.mu
// only while choosing the record, not while it is synced.
func (l *localFirst) record(rec lfRec) error {
	l.mu.Lock()
	end, err := l.recordLocked(rec)
	l.mu.Unlock()
	if err != nil {
		return err
	}
	return l.syncJournal(end)
}

func (l *localFirst) recordLocked(rec lfRec) (int64, error) {
	l.seq++
	rec.Seq = l.seq
	rec.At = time.Now().UnixNano()
	b, _ := json.Marshal(rec)
	b = append(b, '\n')
	l.jmu.Lock()
	_, err := l.journal.Write(b)
	l.jsize += int64(len(b))
	end := l.jsize
	l.jmu.Unlock()
	if err != nil {
		return 0, err
	}
	l.queue = append(l.queue, rec)
	l.unpin(rec.Path, rec.To)
	select {
	case l.wake <- struct{}{}:
	default:
	}
	return end, nil
}

// syncJournal fsyncs the journal up to at least end; concurrent callers
// share one fsync. Plain fsync, not F_FULLFSYNC: it survives a crash of this
// process or of macOS, not a power cut that loses the drive's own cache.
func (l *localFirst) syncJournal(end int64) error {
	l.smu.Lock()
	defer l.smu.Unlock()
	if l.synced >= end {
		return nil
	}
	l.jmu.Lock()
	upto := l.jsize
	l.jmu.Unlock()
	if err := syscall.Fsync(int(l.journal.Fd())); err != nil {
		return err
	}
	l.synced = upto
	return nil
}

// ---- paths and state ----

func (l *localFirst) up(p string) string { return filepath.Join(l.upper, filepath.FromSlash(p)) }

func lfUnder(k, p string) bool { return k == p || p == "/" || strings.HasPrefix(k, p+"/") }

func lfRebase(k, from, to string) string { return to + k[len(from):] }

// forget drops state for p and everything below it. Caller holds l.mu.
func (l *localFirst) forget(p string) {
	for _, m := range []map[string]bool{l.dirty, l.opaque} {
		for k := range m {
			if lfUnder(k, p) {
				delete(m, k)
			}
		}
	}
	for k := range l.known {
		if lfUnder(k, p) {
			delete(l.known, k)
			delete(l.knownAt, k)
		}
	}
	for k := range l.gen {
		if lfUnder(k, p) {
			delete(l.gen, k)
		}
	}
}

// move renames state for p and everything below it. Caller holds l.mu.
func (l *localFirst) move(from, to string) {
	l.forget(to)
	for _, m := range []map[string]bool{l.dirty, l.opaque} {
		for k, v := range m {
			if lfUnder(k, from) {
				delete(m, k)
				m[lfRebase(k, from, to)] = v
			}
		}
	}
	for k, v := range l.known {
		if lfUnder(k, from) {
			delete(l.known, k)
			delete(l.knownAt, k)
			l.known[lfRebase(k, from, to)] = v
		}
	}
	for k, v := range l.gen {
		if lfUnder(k, from) {
			delete(l.gen, k)
			l.gen[lfRebase(k, from, to)] = v
		}
	}
	// Deletes recorded below the old name still apply to the shared copy
	// that moves to the new name.
	for k := range l.white {
		if k != from && lfUnder(k, from) {
			l.white[lfRebase(k, from, to)] = true
		}
	}
}

// lowerHidden reports whether the shared volume's view of p is hidden by a
// local delete or a directory made here. Caller holds l.mu.
func (l *localFirst) lowerHidden(p string) bool {
	if l.white[p] {
		return true
	}
	for d := path.Dir(p); d != "/" && d != "."; d = path.Dir(d) {
		if l.white[d] || l.opaque[d] {
			return true
		}
	}
	return false
}

func (l *localFirst) hidden(p string) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.lowerHidden(p)
}

// ---- the shared volume's listings, cached and refreshed in the background ----

// fetch reads directory d's attributes, then its entries. A directory's
// time is reported from the same fetch as its entries and is never newer
// than them, so the Mac does not cache an old listing under a new time.
func (l *localFirst) fetch(d string) (map[string]os.FileInfo, os.FileInfo, error) {
	type res struct {
		self os.FileInfo
		ents []os.FileInfo
		err  error
	}
	// The parent's cached entry for d was read before this listing, so it
	// can stand for d's attributes and save a round trip.
	var self os.FileInfo
	if d != "/" {
		l.lmu.Lock()
		if c, ok := l.listings[path.Dir(d)]; ok {
			self = c.ents[path.Base(d)]
		}
		l.lmu.Unlock()
	}
	ch := make(chan res, 1)
	go func() {
		self := self
		if self == nil {
			self, _ = l.lower.Lstat(d)
		}
		ents, err := l.lower.ReadDir(d)
		ch <- res{self, ents, err}
	}()
	var r res
	select {
	case r = <-ch:
	case <-time.After(lfFetchTimeout):
		return nil, nil, syscall.EIO // the shared volume is unreachable
	}
	m := map[string]os.FileInfo{}
	if r.err != nil {
		if errors.Is(r.err, syscall.ENOENT) || errors.Is(r.err, os.ErrNotExist) || errors.Is(r.err, syscall.ENOTDIR) {
			return m, nil, nil
		}
		return nil, nil, r.err
	}
	for _, e := range r.ents {
		if !strings.HasPrefix(e.Name(), lfUploadPrefix) {
			m[e.Name()] = e
		}
	}
	if r.self == nil || !r.self.IsDir() {
		r.self = nil
	}
	return m, r.self, nil
}

// fetchRoot reads the shared volume's root attributes (refreshed every
// second with the listings).
func (l *localFirst) fetchRoot() (os.FileInfo, error) {
	ch := make(chan os.FileInfo, 1)
	go func() {
		fi, err := l.lower.Lstat("/")
		if err != nil {
			fi = nil
		}
		ch <- fi
	}()
	select {
	case fi := <-ch:
		if fi == nil {
			return nil, syscall.EIO
		}
		l.lmu.Lock()
		l.rootInfo = fi
		l.lmu.Unlock()
		l.stMu.Lock()
		l.contact = time.Now()
		l.stMu.Unlock()
		return fi, nil
	case <-time.After(lfFetchTimeout):
		return nil, syscall.EIO
	}
}

// listing is the shared volume's entries in directory d.
func (l *localFirst) listing(d string) (map[string]os.FileInfo, error) {
	l.lmu.Lock()
	c, ok := l.listings[d]
	if ok && time.Since(c.fetched) > 2*lfRefreshUsed && time.Since(l.fetchFail) > lfRefreshUsed {
		// Not refreshed lately: read it again, or use it as it is if the
		// shared volume does not answer.
		l.lmu.Unlock()
		if ents, err := l.fetchInto(d); err == nil {
			return ents, nil
		}
		l.lmu.Lock()
		c, ok = l.listings[d]
	}
	if ok {
		c.used = time.Now()
		ents := c.ents
		expand := c.ahead
		c.ahead = false
		l.lmu.Unlock()
		if expand {
			go l.readAhead(ents, d)
		}
		return ents, nil
	}
	// While the shared volume is not answering, fail at once instead of
	// waiting again for each uncached directory.
	failing := time.Since(l.fetchFail) < 5*time.Second
	l.lmu.Unlock()
	if failing {
		return nil, syscall.EIO
	}
	ents, err := l.fetchInto(d)
	if err == nil {
		go l.readAhead(ents, d)
	}
	return ents, err
}

// readAhead fetches the listings below d (up to 256 directories, 16 at a
// time), as a walk of the tree will want them next. A read-ahead listing,
// when first used, starts the same below itself.
func (l *localFirst) readAhead(ents map[string]os.FileInfo, d string) {
	budget := int32(256)
	var wg sync.WaitGroup
	var visit func(ents map[string]os.FileInfo, d string)
	visit = func(ents map[string]os.FileInfo, d string) {
		for name, fi := range ents {
			if !fi.IsDir() {
				continue
			}
			child := path.Join(d, name)
			l.lmu.Lock()
			_, cached := l.listings[child]
			l.lmu.Unlock()
			if cached || atomic.AddInt32(&budget, -1) < 0 {
				continue
			}
			wg.Add(1)
			go func(child string) {
				defer wg.Done()
				l.raSem <- struct{}{}
				ents, err := l.fetchInto(child)
				<-l.raSem
				if err != nil {
					return
				}
				l.lmu.Lock()
				if c, ok := l.listings[child]; ok {
					c.ahead = true
				}
				l.lmu.Unlock()
				visit(ents, child)
			}(child)
		}
	}
	visit(ents, d)
	wg.Wait()
}

func lfListingSum(ents map[string]os.FileInfo) string {
	names := make([]string, 0, len(ents))
	for n := range ents {
		names = append(names, n)
	}
	sort.Strings(names)
	var b strings.Builder
	for _, n := range names {
		fmt.Fprintf(&b, "%s/%v;", n, *lfSigOf(ents[n]))
	}
	return b.String()
}

// setListing stores a fetched listing. Caller holds l.lmu. JuiceFS skips
// updating a directory's time when it changed less than 100 ms before
// (--skip-dir-mtime), so a change seen here also moves the time reported.
func (l *localFirst) setListing(d string, ents map[string]os.FileInfo, self os.FileInfo, fetched time.Time) {
	sum := lfListingSum(ents)
	c, ok := l.listings[d]
	if !ok {
		l.listings[d] = &lfListing{ents: ents, self: self, sum: sum, fetched: fetched, used: fetched}
		return
	}
	if c.sum != sum {
		c.changed = time.Now()
	}
	c.ents, c.self, c.sum, c.fetched = ents, self, sum, fetched
}

// lfTimeInfo reports a directory with a later time than the shared volume's.
type lfTimeInfo struct {
	os.FileInfo
	mtime time.Time
}

func (i lfTimeInfo) ModTime() time.Time { return i.mtime }

func (l *localFirst) fetchInto(d string) (map[string]os.FileInfo, error) {
	ents, self, err := l.fetch(d)
	l.lmu.Lock()
	defer l.lmu.Unlock()
	if err != nil {
		l.fetchFail = time.Now()
		return nil, err
	}
	l.fetchFail = time.Time{}
	l.setListing(d, ents, self, time.Now())
	return ents, nil
}

// noteLower records a change this process made on the shared volume, so
// the cached listing shows it before the next refresh.
func (l *localFirst) noteLower(p string, fi os.FileInfo) {
	d, name := path.Dir(p), path.Base(p)
	l.lmu.Lock()
	defer l.lmu.Unlock()
	c, ok := l.listings[d]
	if !ok {
		return
	}
	ents := make(map[string]os.FileInfo, len(c.ents)+1)
	for k, v := range c.ents {
		ents[k] = v
	}
	if fi == nil {
		delete(ents, name)
	} else {
		ents[name] = fi
	}
	c.ents = ents
	c.sum = lfListingSum(ents)
	c.changed = time.Now()
	if fi == nil || fi.IsDir() {
		for k := range l.listings {
			if lfUnder(k, p) {
				delete(l.listings, k)
			}
		}
	}
}

func (l *localFirst) lowerLstat(p string) (os.FileInfo, error) {
	l.lmu.Lock()
	if c, ok := l.listings[p]; ok && c.self != nil {
		fi := c.self
		if c.changed.After(fi.ModTime()) {
			fi = lfTimeInfo{fi, c.changed}
		}
		l.lmu.Unlock()
		return fi, nil
	}
	l.lmu.Unlock()
	if p == "/" {
		l.lmu.Lock()
		fi := l.rootInfo
		l.lmu.Unlock()
		if fi != nil {
			return fi, nil
		}
		return l.fetchRoot()
	}
	ents, err := l.listing(path.Dir(p))
	if err != nil {
		return nil, err
	}
	if fi, ok := ents[path.Base(p)]; ok {
		return fi, nil
	}
	return nil, os.ErrNotExist
}

// refresh re-reads the listings in use, and drops this computer's clean
// copies of files another device changed or deleted.
func (l *localFirst) refresh() {
	if _, err := l.fetchRoot(); err != nil {
		l.setOnline(false, err)
		return
	}
	l.lmu.Lock()
	var dirs []string
	now := time.Now()
	l.lmu.Unlock()
	// Directories holding clean local copies stay cached and checked, so
	// another device's edit replaces the copy.
	l.mu.Lock()
	holding := map[string]bool{}
	for k, sig := range l.known {
		if sig != nil && !l.dirty[k] {
			holding[path.Dir(k)] = true
		}
	}
	l.mu.Unlock()
	l.lmu.Lock()
	for d, c := range l.listings {
		if now.Sub(c.used) > lfListingTTL && !holding[d] {
			delete(l.listings, d)
			continue
		}
		if now.Sub(c.used) <= lfRefreshUsed || now.Sub(c.fetched) >= lfRefreshUsed {
			dirs = append(dirs, d)
		}
	}
	l.lmu.Unlock()
	var wg sync.WaitGroup
	for _, d := range dirs {
		wg.Add(1)
		l.bgSem <- struct{}{}
		go func(d string) {
			defer wg.Done()
			defer func() { <-l.bgSem }()
			start := time.Now()
			ents, self, err := l.fetch(d)
			if err != nil {
				l.lmu.Lock()
				l.fetchFail = time.Now()
				l.lmu.Unlock()
				l.setOnline(false, err)
				return
			}
			l.lmu.Lock()
			l.fetchFail = time.Time{}
			if _, ok := l.listings[d]; ok {
				l.setListing(d, ents, self, start)
			}
			l.lmu.Unlock()
			l.evictStale(d, ents, start)
		}(d)
	}
	wg.Wait()
}

func (l *localFirst) evictStale(d string, ents map[string]os.FileInfo, fetched time.Time) {
	l.mu.Lock()
	defer l.mu.Unlock()
	for k, sig := range l.known {
		if path.Dir(k) != d || l.dirty[k] || sig == nil || sig.Dir || l.lowerHidden(k) {
			continue
		}
		if at, ok := l.knownAt[k]; ok && at.After(fetched) {
			continue
		}
		cur := lfSigOf(ents[path.Base(k)])
		if lfSame(cur, sig) {
			continue
		}
		if lfDebug {
			lfLogf("local-first debug: evict %s: known %+v, listing %+v", k, sig, cur)
		}
		// Another device changed or deleted it: show the shared volume's version.
		if err := os.Remove(l.up(k)); err != nil && !os.IsNotExist(err) {
			lfLogf("local-first: drop local copy of %s: %s", k, err)
			continue
		}
		delete(l.known, k)
		delete(l.knownAt, k)
		delete(l.gen, k)
	}
}

// ---- the merged view ----

type lfInfo struct {
	os.FileInfo
	name string
}

func (i lfInfo) Name() string { return i.name }

// Sys gives files held here IDs that cannot collide with the shared
// volume's inode numbers.
func (i lfInfo) Sys() interface{} {
	fi := nfsfile.GetInfo(i.FileInfo)
	out := *fi
	out.Fileid |= 1 << 63
	return &out
}

func (l *localFirst) upperLstat(p string) (os.FileInfo, bool) {
	fi, err := os.Lstat(l.up(p))
	if err != nil {
		return nil, false
	}
	return lfInfo{fi, path.Base(p)}, true
}

// lfDirInfo is a merged directory. Its time is the later of the two
// copies', so the Mac notices another device's changes in it (macOS keeps
// its cached names and listing while a directory's time is unchanged).
type lfDirInfo struct {
	lfInfo
	mtime time.Time
}

func (i lfDirInfo) ModTime() time.Time { return i.mtime }

func (l *localFirst) mergedDir(p string, up os.FileInfo) os.FileInfo {
	l.mu.Lock()
	merge := p == "/" || !l.lowerHidden(p) && !l.opaque[p]
	l.mu.Unlock()
	if !merge {
		return up
	}
	lf, err := l.lowerLstat(p)
	if err != nil || !lf.IsDir() || !lf.ModTime().After(up.ModTime()) {
		return up
	}
	return lfDirInfo{up.(lfInfo), lf.ModTime()}
}

// lfPinned holds a directory's attributes, read just before a listing of
// it was served, for the attributes go-nfs reads right after. Otherwise a
// refresh between the two could pair an old listing with a new time, and
// macOS would keep that old listing.
type lfPinned struct {
	fi os.FileInfo
	at time.Time
}

// unpin drops pinned attributes of the directories holding changed paths.
func (l *localFirst) unpin(p, to string) {
	l.lmu.Lock()
	delete(l.pinned, path.Dir(p))
	if to != "" {
		delete(l.pinned, path.Dir(to))
	}
	l.lmu.Unlock()
}

func (l *localFirst) Lstat(name string) (os.FileInfo, error) {
	p := clean(name)
	l.lmu.Lock()
	pin, ok := l.pinned[p]
	if ok && time.Since(pin.at) > 200*time.Millisecond {
		delete(l.pinned, p)
		ok = false
	}
	l.lmu.Unlock()
	if ok {
		return pin.fi, nil
	}
	return l.lstat(p)
}

func (l *localFirst) lstat(p string) (os.FileInfo, error) {
	if fi, ok := l.upperLstat(p); ok {
		if fi.IsDir() {
			return l.mergedDir(p, fi), nil
		}
		return fi, nil
	}
	if p != "/" && (l.hidden(p) || strings.HasPrefix(path.Base(p), lfUploadPrefix)) {
		return nil, os.ErrNotExist
	}
	return l.lowerLstat(p)
}

func (l *localFirst) Stat(name string) (os.FileInfo, error) {
	p := clean(name)
	for i := 0; i < 40; i++ {
		fi, err := l.Lstat(p)
		if err != nil || fi.Mode()&os.ModeSymlink == 0 {
			return fi, err
		}
		t, err := l.Readlink(p)
		if err != nil {
			return nil, err
		}
		if !path.IsAbs(t) {
			t = path.Join(path.Dir(p), t)
		}
		p = clean(t)
	}
	return nil, syscall.ELOOP
}

func (l *localFirst) ReadDir(name string) ([]os.FileInfo, error) {
	p := clean(name)
	if self, err := l.lstat(p); err == nil && self.IsDir() {
		l.lmu.Lock()
		l.pinned[p] = lfPinned{self, time.Now()}
		l.lmu.Unlock()
	}
	out := map[string]os.FileInfo{}
	upperDir := false
	if ents, err := os.ReadDir(l.up(p)); err == nil {
		upperDir = true
		for _, e := range ents {
			if fi, err := e.Info(); err == nil {
				var info os.FileInfo = lfInfo{fi, e.Name()}
				if fi.IsDir() {
					info = l.mergedDir(path.Join(p, e.Name()), info)
				}
				out[e.Name()] = info
			}
		}
	}
	l.mu.Lock()
	merge := p == "/" || !l.lowerHidden(p) && !l.opaque[p]
	l.mu.Unlock()
	if merge {
		ents, err := l.listing(p)
		if err != nil && !upperDir {
			return nil, err
		}
		var lowerDirs []string
		l.mu.Lock()
		for n, fi := range ents {
			if _, ok := out[n]; !ok && !l.white[path.Join(p, n)] {
				out[n] = fi
				if fi.IsDir() {
					lowerDirs = append(lowerDirs, n)
				}
			}
		}
		l.mu.Unlock()
		// A subdirectory's attributes come from its own listing when that
		// is cached, as in Lstat.
		for _, n := range lowerDirs {
			if self, err := l.lowerLstat(path.Join(p, n)); err == nil && self.IsDir() {
				out[n] = self
			}
		}
		if !upperDir && len(ents) == 0 {
			if _, err := l.Lstat(p); err != nil {
				return nil, err
			}
		}
	}
	list := make([]os.FileInfo, 0, len(out))
	for _, fi := range out {
		list = append(list, fi)
	}
	sort.Slice(list, func(i, j int) bool { return list[i].Name() < list[j].Name() })
	return list, nil
}

// ensureUpperDir makes directory d (which exists in the merged view) in the
// upper directory, copying its mode.
func (l *localFirst) ensureUpperDir(d string) error {
	if fi, err := os.Stat(l.up(d)); err == nil && fi.IsDir() {
		return nil
	}
	if d != "/" {
		if err := l.ensureUpperDir(path.Dir(d)); err != nil {
			return err
		}
	}
	fi, err := l.Lstat(d)
	if err != nil {
		return err
	}
	if !fi.IsDir() {
		return syscall.ENOTDIR
	}
	if err := os.Mkdir(l.up(d), fi.Mode().Perm()|0o700); err != nil && !os.IsExist(err) {
		return err
	}
	return nil
}

// copyUp brings a file that exists only on the shared volume into the
// upper directory before it is changed here.
func (l *localFirst) copyUp(p string) error {
	l.copyMu.Lock()
	defer l.copyMu.Unlock()
	if _, ok := l.upperLstat(p); ok {
		return nil
	}
	fi, err := l.lowerLstat(p)
	if err != nil {
		return err
	}
	if fi.IsDir() {
		return syscall.EISDIR
	}
	if err := l.ensureUpperDir(path.Dir(p)); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(filepath.Join(l.dir, "tmp"), "copyup-")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())
	if fi.Mode()&os.ModeSymlink != 0 {
		tmp.Close()
		t, err := l.lower.Readlink(p)
		if err != nil {
			return err
		}
		os.Remove(tmp.Name())
		if err := os.Symlink(t, tmp.Name()); err != nil {
			return err
		}
	} else {
		src, err := l.lower.Open(p)
		if err != nil {
			tmp.Close()
			return err
		}
		_, err = io.Copy(tmp, src)
		src.Close()
		if err == nil {
			err = tmp.Chmod(fi.Mode().Perm())
		}
		if cerr := tmp.Close(); err == nil {
			err = cerr
		}
		if err != nil {
			return err
		}
		_ = os.Chtimes(tmp.Name(), fi.ModTime(), fi.ModTime())
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	if err := os.Rename(tmp.Name(), l.up(p)); err != nil {
		return err
	}
	l.known[p] = lfSigOf(fi)
	l.knownAt[p] = time.Now()
	return nil
}

// touch marks p changed here and records it the first time.
func (l *localFirst) touch(p string) error {
	l.mu.Lock()
	l.gen[p]++
	l.touched[p] = time.Now()
	if l.dirty[p] {
		l.mu.Unlock()
		return nil
	}
	l.dirty[p] = true
	base, has := l.known[p]
	end, err := l.recordLocked(lfRec{Op: "put", Path: p, Base: base, HasBase: has})
	l.mu.Unlock()
	if err != nil {
		return err
	}
	return l.syncJournal(end)
}

// lfFile is a file in the upper directory as go-nfs sees it.
type lfFile struct {
	*os.File
	name  string
	l     *localFirst
	write bool
}

func (f *lfFile) Name() string  { return f.name }
func (f *lfFile) Lock() error   { return nil }
func (f *lfFile) Unlock() error { return nil }

func (f *lfFile) Close() error {
	err := f.File.Close()
	if f.write {
		if terr := f.l.touch(f.name); err == nil {
			err = terr
		}
	}
	return err
}

func (l *localFirst) Create(name string) (billy.File, error) {
	return l.OpenFile(name, os.O_RDWR|os.O_CREATE|os.O_TRUNC, 0o666)
}

func (l *localFirst) Open(name string) (billy.File, error) {
	return l.OpenFile(name, os.O_RDONLY, 0)
}

func (l *localFirst) OpenFile(name string, flag int, perm os.FileMode) (billy.File, error) {
	p := clean(name)
	write := flag&(os.O_WRONLY|os.O_RDWR) != 0
	if !write {
		if _, ok := l.upperLstat(p); ok {
			f, err := os.Open(l.up(p))
			if err != nil {
				return nil, err
			}
			return &lfFile{File: f, name: p, l: l}, nil
		}
		if l.hidden(p) {
			return nil, os.ErrNotExist
		}
		return l.lower.OpenFile(p, flag, perm)
	}
	cur, err := l.Lstat(p)
	exists := err == nil
	if err != nil && !errors.Is(err, os.ErrNotExist) && (flag&os.O_CREATE == 0 || !errors.Is(err, syscall.EIO)) {
		return nil, err
	}
	// Offline and not in a cached listing: created as new. If the shared
	// volume has the name after all, the upload keeps both versions.
	if exists && flag&os.O_CREATE != 0 && flag&os.O_EXCL != 0 {
		return nil, os.ErrExist
	}
	if exists && cur.IsDir() {
		return nil, syscall.EISDIR
	}
	_, inUpper := l.upperLstat(p)
	switch {
	case inUpper:
	case exists && flag&os.O_TRUNC == 0:
		if err := l.copyUp(p); err != nil {
			return nil, err
		}
	case exists || flag&os.O_CREATE != 0:
		if err := l.ensureUpperDir(path.Dir(p)); err != nil {
			return nil, err
		}
		l.mu.Lock()
		if _, ok := l.known[p]; !ok {
			if exists {
				l.known[p] = lfSigOf(cur)
			} else {
				l.known[p] = nil
			}
			l.knownAt[p] = time.Now()
		}
		l.mu.Unlock()
		flag |= os.O_CREATE
	default:
		return nil, os.ErrNotExist
	}
	mode := perm.Perm()
	if mode == 0 {
		mode = 0o644
	}
	// Make the local copy before recording it, so the upload that the
	// record wakes finds it.
	f, err := os.OpenFile(l.up(p), flag&^os.O_EXCL, mode)
	if err != nil {
		return nil, err
	}
	if err := l.touch(p); err != nil {
		f.Close()
		return nil, err
	}
	return &lfFile{File: f, name: p, l: l, write: true}, nil
}

// BuffersWrites and Commit: WRITE replies are UNSTABLE and COMMIT (fsync()
// and close() on the Mac) makes the local copy durable. The upload happens
// later.
func (l *localFirst) BuffersWrites() bool { return true }

func (l *localFirst) Commit(name string) error {
	p := clean(name)
	f, err := os.Open(l.up(p))
	if err != nil {
		return nil // nothing written here
	}
	defer f.Close()
	if err := syscall.Fsync(int(f.Fd())); err != nil {
		return err
	}
	if d, err := os.Open(filepath.Dir(l.up(p))); err == nil {
		_ = syscall.Fsync(int(d.Fd()))
		d.Close()
	}
	return nil
}

func (l *localFirst) MkdirAll(name string, perm os.FileMode) error {
	p := clean(name)
	if fi, err := l.Lstat(p); err == nil {
		if fi.IsDir() {
			return nil
		}
		return os.ErrExist
	}
	parent := path.Dir(p)
	if fi, err := l.Lstat(parent); err != nil {
		if err := l.MkdirAll(parent, perm); err != nil {
			return err
		}
	} else if !fi.IsDir() {
		return syscall.ENOTDIR
	}
	if err := l.ensureUpperDir(parent); err != nil {
		return err
	}
	l.mu.Lock()
	if err := os.Mkdir(l.up(p), perm.Perm()|0o700); err != nil {
		l.mu.Unlock()
		return err
	}
	l.opaque[p] = true
	end, err := l.recordLocked(lfRec{Op: "mkdir", Path: p})
	l.mu.Unlock()
	if err != nil {
		return err
	}
	return l.syncJournal(end)
}

func (l *localFirst) Remove(name string) error {
	p := clean(name)
	fi, err := l.Lstat(p)
	if err != nil {
		if lfDebug {
			_, up := l.upperLstat(p)
			lfLogf("local-first debug: remove %s: %v (upper %v, hidden %v)", p, err, up, l.hidden(p))
		}
		return err
	}
	if fi.IsDir() {
		ents, err := l.ReadDir(p)
		if err != nil {
			return err
		}
		if len(ents) > 0 {
			return syscall.ENOTEMPTY
		}
	}
	l.mu.Lock()
	inLower := false
	var base *lfSig
	if k, ok := l.known[p]; ok {
		base, inLower = k, k != nil
	} else if !l.lowerHidden(p) {
		lf, err := l.lowerLstat(p)
		if err == nil {
			inLower, base = true, lfSigOf(lf)
		} else if !errors.Is(err, os.ErrNotExist) {
			// Not known while offline. Record the delete with no known
			// version: if the shared volume has the file, the sync keeps it
			// rather than delete a version this computer never saw.
			inLower = true
		}
	}
	if err := os.Remove(l.up(p)); err != nil && !os.IsNotExist(err) {
		l.mu.Unlock()
		return err
	}
	l.forget(p)
	if !inLower {
		// Never reached the shared volume: there is nothing to delete
		// there unless an earlier record for it is still waiting.
		inLower = l.pendingFor(p)
	}
	if !inLower {
		l.unpin(p, "")
		l.mu.Unlock()
		return nil
	}
	l.white[p] = true
	end, err := l.recordLocked(lfRec{Op: "rm", Path: p, Base: base, HasBase: true})
	l.mu.Unlock()
	if err != nil {
		return err
	}
	return l.syncJournal(end)
}

// pendingFor reports whether a queued record names p. Caller holds l.mu.
func (l *localFirst) pendingFor(p string) bool {
	for _, r := range l.queue {
		if lfUnder(r.Path, p) || r.To != "" && lfUnder(r.To, p) {
			return true
		}
	}
	return false
}

func (l *localFirst) Rename(from, to string) error {
	from, to = clean(from), clean(to)
	if from == to {
		return nil
	}
	fi, err := l.Lstat(from)
	if err != nil {
		return err
	}
	if fi.IsDir() {
		l.mu.Lock()
		lowerPart := !l.opaque[from] && !l.lowerHidden(from)
		l.mu.Unlock()
		if lowerPart {
			if _, err := l.lowerLstat(from); err == nil {
				return l.renameShared(from, to)
			}
		}
	} else if _, ok := l.upperLstat(from); !ok {
		if fi.Size() > lfCopyUpLimit {
			return l.renameShared(from, to)
		}
		if err := l.copyUp(from); err != nil {
			return err
		}
	}
	if err := l.ensureUpperDir(path.Dir(to)); err != nil {
		return err
	}
	l.mu.Lock()
	var base *lfSig
	has := false
	if k, ok := l.known[to]; ok {
		base, has = k, true
	} else if !l.lowerHidden(to) {
		if lf, err := l.lowerLstat(to); err == nil {
			base, has = lfSigOf(lf), true
		} else {
			has = true // expected absent
		}
	} else {
		has = true
	}
	if err := os.Rename(l.up(from), l.up(to)); err != nil {
		l.mu.Unlock()
		return err
	}
	l.move(from, to)
	l.white[from] = true
	end, err := l.recordLocked(lfRec{Op: "mv", Path: from, To: to, Base: base, HasBase: has})
	l.mu.Unlock()
	if err != nil {
		return err
	}
	return l.syncJournal(end)
}

// renameShared renames a directory with content on the shared volume (or a
// large file held only there) on the shared volume itself, after the
// changes before it have been uploaded. It needs the shared volume online.
func (l *localFirst) renameShared(from, to string) error {
	if err := l.drain(time.Minute); err != nil {
		return err
	}
	if err := l.lower.Rename(from, to); err != nil {
		return err
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	if _, err := os.Lstat(l.up(from)); err == nil {
		if err := os.MkdirAll(filepath.Dir(l.up(to)), 0o700); err == nil {
			os.RemoveAll(l.up(to))
			if err := os.Rename(l.up(from), l.up(to)); err != nil {
				lfLogf("local-first: rename local copy %s: %s", from, err)
			}
		}
	}
	l.move(from, to)
	for k := range l.known {
		if lfUnder(k, to) {
			delete(l.known, k) // inode numbers kept, but refresh the clean copies' versions
		}
	}
	for _, p := range []string{from, to} {
		l.noteLower(p, nil)
		l.lmu.Lock()
		delete(l.listings, path.Dir(p))
		l.lmu.Unlock()
	}
	return nil
}

// drain waits until every queued change has been uploaded.
func (l *localFirst) drain(timeout time.Duration) error {
	deadline := time.Now().Add(timeout)
	for {
		l.mu.Lock()
		n := len(l.queue)
		l.mu.Unlock()
		if n == 0 {
			return nil
		}
		if time.Now().After(deadline) {
			return syscall.EIO
		}
		select {
		case l.wake <- struct{}{}:
		default:
		}
		time.Sleep(20 * time.Millisecond)
	}
}

func (l *localFirst) Symlink(target, link string) error {
	p := clean(link)
	if _, err := l.Lstat(p); err == nil {
		return os.ErrExist
	}
	if err := l.ensureUpperDir(path.Dir(p)); err != nil {
		return err
	}
	if err := os.Symlink(target, l.up(p)); err != nil {
		return err
	}
	l.mu.Lock()
	if _, ok := l.known[p]; !ok {
		l.known[p] = nil
	}
	l.mu.Unlock()
	return l.touch(p)
}

func (l *localFirst) Readlink(link string) (string, error) {
	p := clean(link)
	if t, err := os.Readlink(l.up(p)); err == nil {
		return t, nil
	}
	if l.hidden(p) {
		return "", os.ErrNotExist
	}
	return l.lower.Readlink(p)
}

func (l *localFirst) TempFile(dir, prefix string) (billy.File, error) {
	for i := 0; i < 100; i++ {
		name := path.Join(dir, prefix+time.Now().Format("150405.000000000"))
		f, err := l.OpenFile(name, os.O_RDWR|os.O_CREATE|os.O_EXCL, 0o600)
		if !errors.Is(err, os.ErrExist) {
			return f, err
		}
	}
	return nil, os.ErrExist
}

func (l *localFirst) Join(elem ...string) string { return path.Join(elem...) }
func (l *localFirst) Chroot(string) (billy.Filesystem, error) {
	return nil, billy.ErrNotSupported
}
func (l *localFirst) Root() string { return "/" }
func (l *localFirst) Capabilities() billy.Capability {
	return billy.WriteCapability | billy.ReadCapability | billy.ReadAndWriteCapability | billy.SeekCapability | billy.TruncateCapability
}

// change applies an attribute change to the local copy. Directory
// attributes stay local; a file's mode and time are uploaded with it.
func (l *localFirst) change(name string, fn func(string) error) error {
	p := clean(name)
	fi, err := l.Lstat(p)
	if err != nil {
		return err
	}
	if fi.IsDir() {
		if err := l.ensureUpperDir(p); err != nil {
			return err
		}
		return fn(l.up(p))
	}
	if err := l.copyUp(p); err != nil {
		return err
	}
	if err := fn(l.up(p)); err != nil {
		return err
	}
	return l.touch(p)
}

func (l *localFirst) Chmod(name string, mode os.FileMode) error {
	return l.change(name, func(p string) error { return os.Chmod(p, mode) })
}

func (l *localFirst) Lchown(name string, uid, gid int) error { return l.Chown(name, uid, gid) }

func (l *localFirst) Chown(name string, uid, gid int) error {
	return l.change(name, func(p string) error { return os.Lchown(p, uid, gid) })
}

func (l *localFirst) Chtimes(name string, atime, mtime time.Time) error {
	return l.change(name, func(p string) error { return os.Chtimes(p, atime, mtime) })
}

// ---- background sync ----

func (l *localFirst) start() {
	if lfDebug {
		go func() {
			ch := make(chan os.Signal, 1)
			signal.Notify(ch, syscall.SIGUSR1)
			for range ch {
				l.lmu.Lock()
				for d, c := range l.listings {
					names := make([]string, 0, len(c.ents))
					for n := range c.ents {
						names = append(names, n)
					}
					sort.Strings(names)
					lfLogf("local-first debug: listing %s fetched %v ago, used %v ago: %v", d, time.Since(c.fetched), time.Since(c.used), names)
				}
				l.lmu.Unlock()
			}
		}()
	}
	go l.syncLoop()
	every := func(fn func()) {
		t := time.NewTicker(time.Second)
		defer t.Stop()
		for {
			select {
			case <-l.stop:
				return
			case <-t.C:
				fn()
			}
		}
	}
	go every(l.refresh) // can wait for the shared volume
	go every(l.writeStatus)
}

// close stops the background sync after its current step.
func (l *localFirst) close() {
	select {
	case <-l.stop:
	default:
		close(l.stop)
	}
	select {
	case <-l.done:
	case <-time.After(5 * time.Second):
	}
	l.writeStatus()
}

func (l *localFirst) setOnline(on bool, err error) {
	l.stMu.Lock()
	defer l.stMu.Unlock()
	if on {
		l.contact = time.Now()
	}
	if on && !l.online {
		lfLogf("local-first: shared volume reachable again")
	}
	if !on && l.online {
		lfLogf("local-first: shared volume unreachable, keeping changes here: %v", err)
	}
	l.online = on
	if err != nil {
		l.lastErr = err.Error()
	} else if on {
		l.lastErr = ""
	}
}

// lfStatus is written to DIR/status.json every second for the desktop app.
type lfStatus struct {
	Pending       int     `json:"pending"`
	OldestSeconds float64 `json:"oldest_pending_seconds"`
	Online        bool    `json:"online"`
	LastError     string  `json:"last_error,omitempty"`
	Conflicts     int     `json:"conflicts"`
	LastSync      string  `json:"last_sync,omitempty"`
	Updated       string  `json:"updated"`
}

func (l *localFirst) status() lfStatus {
	l.mu.Lock()
	s := lfStatus{Pending: len(l.queue)}
	if len(l.queue) > 0 {
		s.OldestSeconds = time.Since(time.Unix(0, l.queue[0].At)).Seconds()
	}
	l.mu.Unlock()
	l.stMu.Lock()
	// A metadata server that stops answering leaves calls waiting rather
	// than failing, so no answer for 3 s also counts as offline.
	s.Online, s.LastError, s.Conflicts = l.online && time.Since(l.contact) < 3*time.Second, l.lastErr, l.conflicts
	if !l.lastSync.IsZero() {
		s.LastSync = l.lastSync.Format(time.RFC3339Nano)
	}
	l.stMu.Unlock()
	s.Updated = time.Now().Format(time.RFC3339Nano)
	return s
}

func (l *localFirst) writeStatus() {
	b, _ := json.MarshalIndent(l.status(), "", "  ")
	tmp := filepath.Join(l.dir, "status.json.tmp")
	if os.WriteFile(tmp, b, 0o644) == nil {
		os.Rename(tmp, filepath.Join(l.dir, "status.json"))
	}
}

func (l *localFirst) syncLoop() {
	defer close(l.done)
	backoff := 200 * time.Millisecond
	for {
		select {
		case <-l.stop:
			return
		default:
		}
		batch := l.nextBatch()
		if len(batch) == 0 {
			select {
			case <-l.stop:
				return
			case <-l.wake:
			case <-time.After(time.Second):
			}
			continue
		}
		err := l.applyBatch(batch)
		if lfDebug {
			lfLogf("local-first debug: batch %d..%d (%d records): %v", batch[0].Seq, batch[len(batch)-1].Seq, len(batch), err)
		}
		if err != nil {
			l.setOnline(false, err)
			select {
			case <-l.stop:
				return
			case <-time.After(backoff):
			}
			if backoff < 5*time.Second {
				backoff *= 2
			}
			continue
		}
		backoff = 200 * time.Millisecond
		l.setOnline(true, nil)
		l.stMu.Lock()
		l.lastSync = time.Now()
		l.stMu.Unlock()
		l.finishBatch(batch[len(batch)-1].Seq)
	}
}

// nextBatch is the next record, or a run of mkdir and put records on
// distinct paths, which can be applied together (directories first).
func (l *localFirst) nextBatch() []lfRec {
	l.mu.Lock()
	defer l.mu.Unlock()
	if len(l.queue) == 0 {
		return nil
	}
	first := l.queue[0]
	if first.Op != "put" && first.Op != "mkdir" {
		return []lfRec{first}
	}
	seen := map[string]bool{}
	var out []lfRec
	for _, r := range l.queue {
		if (r.Op != "put" && r.Op != "mkdir") || seen[r.Path] || len(out) >= 256 {
			break
		}
		seen[r.Path] = true
		out = append(out, r)
	}
	return out
}

func (l *localFirst) finishBatch(last uint64) {
	l.mu.Lock()
	n := 0
	for n < len(l.queue) && l.queue[n].Seq <= last {
		n++
	}
	l.queue = l.queue[n:]
	l.applied = last
	snap := lfSnapshot{Journal: l.seq, Applied: l.applied, Known: map[string]*lfSig{},
		Dirty: map[string]bool{}, White: map[string]bool{}, Opaque: map[string]bool{}}
	for k, v := range l.known {
		snap.Known[k] = v
	}
	for k, v := range l.dirty {
		if v {
			snap.Dirty[k] = true
		}
	}
	for k := range l.white {
		snap.White[k] = true
	}
	for k := range l.opaque {
		snap.Opaque[k] = true
	}
	empty := len(l.queue) == 0
	l.mu.Unlock()
	if err := l.saveSnapshot(&snap); err != nil {
		lfLogf("local-first: save state: %s", err)
		return
	}
	if empty {
		l.compact(snap.Journal)
	}
}

func (l *localFirst) saveSnapshot(s *lfSnapshot) error {
	b, err := json.Marshal(s)
	if err != nil {
		return err
	}
	tmp := filepath.Join(l.dir, "state.json.tmp")
	f, err := os.Create(tmp)
	if err != nil {
		return err
	}
	if _, err := f.Write(b); err != nil {
		f.Close()
		return err
	}
	if err := syscall.Fsync(int(f.Fd())); err != nil {
		f.Close()
		return err
	}
	f.Close()
	return os.Rename(tmp, filepath.Join(l.dir, "state.json"))
}

// compact empties the journal once everything in it is uploaded and the
// saved state covers it.
func (l *localFirst) compact(upto uint64) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.seq != upto || len(l.queue) != 0 {
		return
	}
	l.jmu.Lock()
	defer l.jmu.Unlock()
	if err := l.journal.Truncate(0); err != nil {
		return
	}
	l.journal.Seek(0, io.SeekStart)
	l.jsize = 0
	l.smu.Lock()
	l.synced = 0
	l.smu.Unlock()
}

// lfTransient reports errors worth retrying: anything but a definite
// answer from the shared volume about this path.
func lfTransient(err error) bool {
	for _, e := range []error{os.ErrNotExist, os.ErrExist, syscall.ENOTEMPTY, syscall.EINVAL,
		syscall.ENAMETOOLONG, syscall.EPERM, syscall.EACCES, syscall.ENOTDIR, syscall.EISDIR} {
		if errors.Is(err, e) {
			return false
		}
	}
	return true
}

func (l *localFirst) applyBatch(batch []lfRec) error {
	var puts []lfRec
	for _, r := range batch {
		var err error
		switch r.Op {
		case "mkdir":
			err = l.applyMkdir(r)
		case "rm":
			err = l.applyRm(r)
		case "mv":
			err = l.applyMv(r)
		case "put":
			l.mu.Lock()
			later := l.pendingLater(r.Seq, r.Path)
			l.mu.Unlock()
			if !later {
				// Otherwise what is held here now belongs after that later
				// delete or rename, and its own record uploads it.
				puts = append(puts, r)
			}
			continue
		}
		if err != nil {
			if lfTransient(err) {
				return err
			}
			lfLogf("local-first: %s %s: %s (skipped)", r.Op, r.Path, err)
		}
	}
	if len(puts) == 0 {
		return nil
	}
	errs := make(chan error, len(puts))
	sem := make(chan struct{}, 16)
	var wg sync.WaitGroup
	for _, r := range puts {
		wg.Add(1)
		sem <- struct{}{}
		go func(r lfRec) {
			defer wg.Done()
			defer func() { <-sem }()
			err := l.upload(r.Path)
			if lfDebug {
				lfLogf("local-first debug: put %d %s: %v", r.Seq, r.Path, err)
			}
			if err != nil {
				if lfTransient(err) {
					errs <- err
					return
				}
				lfLogf("local-first: upload %s: %s (skipped)", r.Path, err)
			}
		}(r)
	}
	wg.Wait()
	close(errs)
	return <-errs
}

func (l *localFirst) applyMkdir(r lfRec) error {
	if err := l.lower.MkdirAll(r.Path, 0o755); err != nil {
		return err
	}
	fi, err := l.lower.Lstat(r.Path)
	if err != nil {
		return err
	}
	l.noteLower(r.Path, fi)
	// Cache its listing now, while online, so later lookups and deletes in
	// it need no round trip (and work offline).
	// Best effort: a slow listing must not hold up the uploads.
	_, _ = l.fetchInto(r.Path)
	l.mu.Lock()
	// The shared directory now exists; merge what other devices add to it.
	delete(l.opaque, r.Path)
	l.mu.Unlock()
	return nil
}

func lfLstat(fs billy.Filesystem, p string) (os.FileInfo, error) {
	fi, err := fs.Lstat(p)
	if err != nil && (errors.Is(err, os.ErrNotExist) || errors.Is(err, syscall.ENOENT)) {
		return nil, nil
	}
	return fi, err
}

func (l *localFirst) applyRm(r lfRec) error {
	cur, err := lfLstat(l.lower, r.Path)
	if err != nil {
		return err
	}
	keep := false
	if cur != nil {
		if !cur.IsDir() && !lfSame(lfSigOf(cur), r.Base) && !l.sentIs(r.Path, cur) {
			keep = true // another device changed it after this computer last saw it
		} else if err := l.lower.Remove(r.Path); err != nil {
			if !errors.Is(err, syscall.ENOTEMPTY) {
				return err
			}
			keep = true // another device added files to it
		}
	}
	if keep {
		if lfDebug {
			l.mu.Lock()
			lfLogf("local-first debug: rm %s: base %+v, now %+v, sent %+v", r.Path, r.Base, lfSigOf(cur), l.sent[lfSigOf(cur).Ino])
			l.mu.Unlock()
		}
		lfLogf("local-first: kept %s: changed on another device after it was deleted here", r.Path)
		l.addConflict()
	}
	l.mu.Lock()
	if !l.pendingLater(r.Seq, r.Path) {
		delete(l.white, r.Path)
	}
	l.mu.Unlock()
	if keep {
		l.lmu.Lock()
		delete(l.listings, path.Dir(r.Path))
		l.lmu.Unlock()
	} else {
		l.noteLower(r.Path, nil)
	}
	return nil
}

// pendingLater reports whether a queued record after seq deletes or moves
// away p, so its whiteout must stay. Caller holds l.mu.
func (l *localFirst) pendingLater(seq uint64, p string) bool {
	for _, q := range l.queue {
		if q.Seq > seq && (q.Op == "rm" || q.Op == "mv") && q.Path == p {
			return true
		}
	}
	return false
}

// sentIs reports whether fi is the version this process uploaded to p.
func (l *localFirst) sentIs(p string, fi os.FileInfo) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	sig := lfSigOf(fi)
	s, ok := l.sent[sig.Ino]
	return ok && lfSame(s, sig)
}

func (l *localFirst) addConflict() {
	l.stMu.Lock()
	l.conflicts++
	l.stMu.Unlock()
}

func (l *localFirst) applyMv(r lfRec) error {
	src, err := lfLstat(l.lower, r.Path)
	if err != nil {
		return err
	}
	if src != nil {
		target := r.To
		dst, err := lfLstat(l.lower, r.To)
		if err != nil {
			return err
		}
		if dst != nil && !(dst.IsDir() && src.IsDir()) && r.HasBase && !lfSame(lfSigOf(dst), r.Base) && !l.sentIs(r.To, dst) {
			target = lfConflictPath(r.To, l.device)
		}
		if err := l.lower.Rename(r.Path, target); err != nil {
			if !errors.Is(err, syscall.ENOTEMPTY) && !errors.Is(err, os.ErrExist) {
				return err
			}
			target = lfConflictPath(r.To, l.device)
			if err := l.lower.Rename(r.Path, target); err != nil {
				return err
			}
		}
		fi, _ := lfLstat(l.lower, target)
		l.noteLower(r.Path, nil)
		l.noteLower(target, fi)
		if target != r.To {
			l.keepBoth(r.To, target, fi, dst)
		} else if fi != nil && !fi.IsDir() {
			l.mu.Lock()
			if _, ok := l.upperLstat(r.To); ok {
				l.known[r.To] = lfSigOf(fi)
				l.knownAt[r.To] = time.Now()
			}
			l.mu.Unlock()
		}
	}
	l.mu.Lock()
	if !l.pendingLater(r.Seq, r.Path) {
		delete(l.white, r.Path)
	}
	if src == nil && r.HasBase {
		// Never uploaded under the old name: what is held here replaces
		// the version of the target this computer last saw.
		if fi, ok := l.upperLstat(r.To); ok && !fi.IsDir() {
			l.known[r.To] = r.Base
		}
	}
	l.mu.Unlock()
	return l.reconcile(r.To)
}

// reconcile uploads what is held here under p and not yet on the shared
// volume: changes recorded under an earlier name before a rename.
func (l *localFirst) reconcile(p string) error {
	root := l.up(p)
	return filepath.Walk(root, func(fp string, fi os.FileInfo, err error) error {
		if err != nil {
			return nil // moved or deleted since; later records cover it
		}
		rel, _ := filepath.Rel(l.upper, fp)
		vp := "/" + filepath.ToSlash(rel)
		if fi.IsDir() {
			l.mu.Lock()
			made := l.opaque[vp]
			l.mu.Unlock()
			if made {
				if err := l.lower.MkdirAll(vp, 0o755); err != nil {
					return err
				}
				l.mu.Lock()
				delete(l.opaque, vp)
				l.mu.Unlock()
				l.noteLower(vp, nil)
			}
			return nil
		}
		return l.upload(vp)
	})
}

// keepBoth: the other device's version stays at p and this computer's goes
// to conflict. Moves the local copy to match.
func (l *localFirst) keepBoth(p, conflict string, mine, theirs os.FileInfo) {
	l.addConflict()
	lfLogf("local-first: %s changed on another device too; this computer's version saved as %s", p, conflict)
	l.mu.Lock()
	defer l.mu.Unlock()
	if err := os.Rename(l.up(p), l.up(conflict)); err != nil && !os.IsNotExist(err) {
		lfLogf("local-first: move local copy to %s: %s", conflict, err)
	}
	l.move(p, conflict)
	if mine != nil {
		l.known[conflict] = lfSigOf(mine)
		l.knownAt[conflict] = time.Now()
	}
	delete(l.dirty, conflict)
	if theirs != nil {
		l.known[p] = lfSigOf(theirs)
	}
	l.lmu.Lock()
	delete(l.listings, path.Dir(p))
	l.lmu.Unlock()
}

// lfConflictPath matches crates/sync: `a/b/report.pdf` becomes
// `a/b/report (from Mac mini).pdf`.
func lfConflictPath(p, device string) string {
	dir, name := path.Split(p)
	stem, ext := name, ""
	if i := strings.LastIndex(name, "."); i > 0 {
		stem, ext = name[:i], name[i:]
	}
	device = strings.Map(func(r rune) rune {
		if r == '/' || r == '\\' || r < 0x20 || r == 0x7f {
			return '-'
		}
		return r
	}, device)
	return dir + stem + " (from " + device + ")" + ext
}

func lfSameContent(a string, b io.Reader) bool {
	fa, err := os.Open(a)
	if err != nil {
		return false
	}
	defer fa.Close()
	ba, bb := make([]byte, 1<<20), make([]byte, 1<<20)
	for {
		na, ea := io.ReadFull(fa, ba)
		nb, eb := io.ReadFull(b, bb)
		if na != nb || !bytes.Equal(ba[:na], bb[:nb]) {
			return false
		}
		if ea != nil || eb != nil {
			return (ea == io.EOF || ea == io.ErrUnexpectedEOF) && (eb == io.EOF || eb == io.ErrUnexpectedEOF)
		}
	}
}

// upload sends this computer's copy of p to the shared volume if it changed
// here, keeping both versions if another device changed it first.
func (l *localFirst) upload(p string) error {
	// Wait until the file has been quiet for a moment, so a file still
	// being written is sent once, whole, rather than in pieces.
	for deadline := time.Now().Add(10 * time.Second); time.Now().Before(deadline); {
		l.mu.Lock()
		quiet := time.Since(l.touched[p])
		l.mu.Unlock()
		if quiet >= lfQuiet {
			break
		}
		time.Sleep(lfQuiet - quiet)
	}
	l.mu.Lock()
	delete(l.touched, p)
	if !l.dirty[p] {
		l.mu.Unlock()
		return nil
	}
	g := l.gen[p]
	base, hasBase := l.known[p]
	l.mu.Unlock()
	lp := l.up(p)
	fi, err := os.Lstat(lp)
	if err != nil {
		return nil // renamed or deleted since; later records cover it
	}
	cur, err := lfLstat(l.lower, p)
	if err != nil {
		return err
	}
	target := p
	if hasBase && !lfSame(lfSigOf(cur), base) && (cur == nil || !l.sentIs(p, cur)) {
		same := false
		if cur != nil && cur.Mode().IsRegular() && fi.Mode().IsRegular() && cur.Size() == fi.Size() {
			if rf, err := l.lower.Open(p); err == nil {
				same = lfSameContent(lp, rf)
				rf.Close()
			}
		}
		if same {
			// Already there (an upload finished before a restart).
			return l.settled(p, g, cur)
		}
		target = lfConflictPath(p, l.device)
	}
	var sent os.FileInfo
	if fi.Mode()&os.ModeSymlink != 0 {
		t, err := os.Readlink(lp)
		if err != nil {
			return nil
		}
		if old, _ := lfLstat(l.lower, target); old != nil {
			if err := l.lower.Remove(target); err != nil {
				return err
			}
		}
		if err := l.lower.Symlink(t, target); err != nil {
			return err
		}
	} else if fi.Mode().IsRegular() {
		tmp := path.Join(path.Dir(target), fmt.Sprintf("%s%d-%s", lfUploadPrefix, time.Now().UnixNano(), path.Base(target)))
		if len(path.Base(tmp)) > 255 {
			tmp = path.Join(path.Dir(target), fmt.Sprintf("%s%d", lfUploadPrefix, time.Now().UnixNano()))
		}
		src, err := os.Open(lp)
		if err != nil {
			return nil
		}
		dst, err := l.lower.OpenFile(tmp, os.O_RDWR|os.O_CREATE|os.O_TRUNC, fi.Mode().Perm())
		if err != nil {
			src.Close()
			return err
		}
		_, err = io.Copy(dst, src)
		src.Close()
		if cerr := dst.Close(); err == nil {
			err = cerr
		}
		if c, ok := l.lower.(interface{ Commit(string) error }); ok && err == nil {
			err = c.Commit(tmp)
		}
		if err == nil {
			err = l.lower.Chtimes(tmp, fi.ModTime(), fi.ModTime())
		}
		if err == nil {
			err = l.lower.Rename(tmp, target)
		}
		if err != nil {
			_ = l.lower.Remove(tmp)
			return err
		}
	} else {
		return nil
	}
	sent, err = lfLstat(l.lower, target)
	if err != nil {
		return err
	}
	l.noteLower(target, sent)
	l.mu.Lock()
	if len(l.sent) > 1<<16 {
		l.sent = map[uint64]*lfSig{}
	}
	sig := lfSigOf(sent)
	l.sent[sig.Ino] = sig
	l.mu.Unlock()
	if target != p {
		l.keepBoth(p, target, sent, cur)
		return nil
	}
	return l.settled(p, g, sent)
}

// settled records that the shared volume holds generation g of p.
func (l *localFirst) settled(p string, g uint64, sig os.FileInfo) error {
	l.mu.Lock()
	if _, ok := l.upperLstat(p); !ok {
		l.mu.Unlock()
		return nil
	}
	l.known[p] = lfSigOf(sig)
	l.knownAt[p] = time.Now()
	if l.gen[p] != g {
		// Changed again during the upload: send it again.
		end, err := l.recordLocked(lfRec{Op: "put", Path: p, Base: l.known[p], HasBase: true})
		l.mu.Unlock()
		if err != nil {
			return err
		}
		return l.syncJournal(end)
	}
	l.dirty[p] = false
	delete(l.dirty, p)
	l.mu.Unlock()
	return nil
}
