// Copied into JuiceFS's cmd package by nfs/build.sh. It exposes a JuiceFS
// volume through go-nfs, so macOS can mount it with its own NFS client and
// without macFUSE.
//
// go-nfs opens, uses and closes a file for every WRITE call. Done naively
// against JuiceFS, every WRITE call (tens of KiB from macOS) becomes a flush
// and a separate object upload. So writes to a file share one open handle,
// flushed after it has been idle for --write-flush-delay and before anything
// else touches the file.

package cmd

import (
	"errors"
	"io"
	"os"
	"path"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/go-git/go-billy/v5"
	"github.com/juicedata/juicefs/pkg/fs"
	"github.com/juicedata/juicefs/pkg/meta"
	"github.com/juicedata/juicefs/pkg/vfs"
	nfsfile "github.com/willscott/go-nfs/file"
)

// jfsBilly is the billy.Filesystem that go-nfs serves. Paths are absolute
// within the volume.
type jfsBilly struct {
	fs      *fs.FileSystem
	ctx     meta.Context
	writers *writeHandles // nil when every WRITE is flushed
}

func newJfsBilly(jfs *fs.FileSystem, flushDelay time.Duration) *jfsBilly {
	ctx := meta.NewContext(uint32(os.Getpid()), uint32(os.Getuid()), []uint32{uint32(os.Getgid())})
	b := &jfsBilly{fs: jfs, ctx: ctx}
	if flushDelay > 0 {
		b.writers = newWriteHandles(ctx, flushDelay)
	}
	return b
}

func errOf(e syscall.Errno) error {
	if e == 0 {
		return nil
	}
	return e
}

func clean(p string) string {
	if p == "" {
		return "/"
	}
	return path.Clean("/" + p)
}

// fileInfo reports JuiceFS's inode, owner and link count to go-nfs, so file
// handles and attributes stay stable across renames and restarts.
type fileInfo struct {
	*fs.FileStat
	name string
	size int64
}

func (i fileInfo) Name() string { return i.name }
func (i fileInfo) Size() int64  { return i.size }
func (i fileInfo) Sys() interface{} {
	a := i.FileStat.Attr()
	return &nfsfile.FileInfo{Nlink: a.Nlink, UID: a.Uid, GID: a.Gid, Fileid: uint64(i.FileStat.Inode())}
}

// info wraps a JuiceFS stat for go-nfs. A file with buffered writes reports
// the length it will have once flushed, so its size never appears to shrink.
func (b *jfsBilly) info(st *fs.FileStat, p, name string) os.FileInfo {
	size := st.Size()
	if b.writers != nil {
		if n, ok := b.writers.pendingLength(p); ok && n > size {
			size = n
		}
	}
	return fileInfo{st, name, size}
}

// pendingInfo answers a stat of a file with buffered writes from its open
// handle. go-nfs stats the file before and after every WRITE call, and a
// metadata lookup for each would cost a round trip to a remote database.
func (b *jfsBilly) pendingInfo(p string) (os.FileInfo, bool) {
	if b.writers == nil {
		return nil, false
	}
	st, ok := b.writers.stat(p)
	if !ok {
		return nil, false
	}
	return fileInfo{st, path.Base(p), st.Size()}, true
}

// settle flushes and closes the buffered writers for p and everything below
// it, before an operation that must see the stored state or changes it.
func (b *jfsBilly) settle(p string) error {
	if b.writers != nil {
		return b.writers.flush(p)
	}
	return nil
}

func (b *jfsBilly) Create(name string) (billy.File, error) {
	return b.OpenFile(name, os.O_RDWR|os.O_CREATE|os.O_TRUNC, 0o666)
}

func (b *jfsBilly) Open(name string) (billy.File, error) {
	return b.OpenFile(name, os.O_RDONLY, 0)
}

func (b *jfsBilly) OpenFile(name string, flag int, perm os.FileMode) (billy.File, error) {
	p := clean(name)
	write := flag&(os.O_WRONLY|os.O_RDWR) != 0
	plainWrite := write && flag&(os.O_CREATE|os.O_TRUNC|os.O_APPEND|os.O_EXCL) == 0

	// go-nfs opens with O_RDWR and no other flags for each WRITE call.
	if plainWrite && b.writers != nil {
		return b.writers.get(b.fs, p)
	}
	if err := b.settle(p); err != nil {
		return nil, err
	}
	if flag&os.O_CREATE != 0 {
		f, e := b.fs.Create(b.ctx, p, uint16(perm.Perm()), 0)
		if e == 0 {
			if b.writers != nil {
				// Keep the new file's handle for the WRITE calls that follow,
				// so they and the stats around them skip a metadata lookup.
				return b.writers.adopt(p, f), nil
			}
			return &jfsFile{f: f, ctx: b.ctx, name: p}, nil
		}
		if e != syscall.EEXIST || flag&os.O_EXCL != 0 {
			return nil, e
		}
	}
	var mode uint32 = vfs.MODE_MASK_R
	if flag&os.O_WRONLY != 0 {
		mode = vfs.MODE_MASK_W
	} else if flag&os.O_RDWR != 0 {
		mode = vfs.MODE_MASK_R | vfs.MODE_MASK_W
	}
	f, e := b.fs.Open(b.ctx, p, mode)
	if e != 0 {
		return nil, e
	}
	jf := &jfsFile{f: f, ctx: b.ctx, name: p}
	if flag&os.O_TRUNC != 0 && write {
		if e := f.Truncate(b.ctx, 0); e != 0 {
			f.Close(b.ctx)
			return nil, e
		}
	}
	if flag&os.O_APPEND != 0 {
		if _, err := jf.Seek(0, io.SeekEnd); err != nil {
			jf.Close()
			return nil, err
		}
	}
	return jf, nil
}

// BuffersWrites and Commit are used by the patched go-nfs (see build.sh):
// WRITE replies are UNSTABLE while writes are buffered, and COMMIT, which the
// client sends for fsync() and close(), flushes the file to storage.
func (b *jfsBilly) BuffersWrites() bool { return b.writers != nil }

func (b *jfsBilly) Commit(name string) error { return b.settle(clean(name)) }

func (b *jfsBilly) Stat(name string) (os.FileInfo, error) {
	p := clean(name)
	if fi, ok := b.pendingInfo(p); ok {
		return fi, nil
	}
	st, e := b.fs.Stat(b.ctx, p)
	if e != 0 {
		return nil, e
	}
	return b.info(st, p, path.Base(p)), nil
}

func (b *jfsBilly) Lstat(name string) (os.FileInfo, error) {
	p := clean(name)
	if fi, ok := b.pendingInfo(p); ok {
		return fi, nil
	}
	st, e := b.fs.Lstat(b.ctx, p)
	if e != 0 {
		return nil, e
	}
	return b.info(st, p, path.Base(p)), nil
}

func (b *jfsBilly) Rename(from, to string) error {
	from, to = clean(from), clean(to)
	if err := b.settle(from); err != nil {
		return err
	}
	if err := b.settle(to); err != nil {
		return err
	}
	return errOf(b.fs.Rename(b.ctx, from, to, 0))
}

func (b *jfsBilly) Remove(name string) error {
	p := clean(name)
	if err := b.settle(p); err != nil {
		return err
	}
	return errOf(b.fs.Delete(b.ctx, p))
}

func (b *jfsBilly) Join(elem ...string) string { return path.Join(elem...) }

func (b *jfsBilly) TempFile(dir, prefix string) (billy.File, error) {
	for i := 0; i < 100; i++ {
		name := path.Join(dir, prefix+time.Now().Format("150405.000000000"))
		f, err := b.OpenFile(name, os.O_RDWR|os.O_CREATE|os.O_EXCL, 0o600)
		if !errors.Is(err, syscall.EEXIST) {
			return f, err
		}
	}
	return nil, syscall.EEXIST
}

func (b *jfsBilly) ReadDir(name string) ([]os.FileInfo, error) {
	p := clean(name)
	d, e := b.fs.Open(b.ctx, p, 0)
	if e != 0 {
		return nil, e
	}
	defer d.Close(b.ctx)
	entries, e := d.Readdir(b.ctx, 0)
	if e != 0 {
		return nil, e
	}
	out := make([]os.FileInfo, 0, len(entries))
	for _, entry := range entries {
		if st, ok := entry.(*fs.FileStat); ok {
			out = append(out, b.info(st, path.Join(p, st.Name()), st.Name()))
		}
	}
	return out, nil
}

// MkdirAll creates the directory first and its parents only if they are
// missing: go-nfs calls it for every MKDIR, and creating each parent from
// the root costs a metadata round trip per path component.
func (b *jfsBilly) MkdirAll(name string, perm os.FileMode) error {
	return errOf(b.fs.MkdirAll0(b.ctx, clean(name), uint16(perm.Perm()), 0, true))
}

func (b *jfsBilly) Symlink(target, link string) error {
	return errOf(b.fs.Symlink(b.ctx, target, clean(link)))
}

func (b *jfsBilly) Readlink(link string) (string, error) {
	t, e := b.fs.Readlink(b.ctx, clean(link))
	return string(t), errOf(e)
}

func (b *jfsBilly) Chroot(string) (billy.Filesystem, error) { return nil, billy.ErrNotSupported }
func (b *jfsBilly) Root() string                             { return "/" }

func (b *jfsBilly) Capabilities() billy.Capability {
	return billy.WriteCapability | billy.ReadCapability | billy.ReadAndWriteCapability | billy.SeekCapability | billy.TruncateCapability
}

// billy.Change, used by NFS SETATTR.

func (b *jfsBilly) withFile(name string, fn func(*fs.File) syscall.Errno) error {
	p := clean(name)
	if err := b.settle(p); err != nil {
		return err
	}
	f, e := b.fs.Open(b.ctx, p, 0)
	if e != 0 {
		return e
	}
	defer f.Close(b.ctx)
	return errOf(fn(f))
}

func (b *jfsBilly) Chmod(name string, mode os.FileMode) error {
	return b.withFile(name, func(f *fs.File) syscall.Errno { return f.Chmod(b.ctx, uint16(mode.Perm())) })
}

func (b *jfsBilly) Lchown(name string, uid, gid int) error { return b.Chown(name, uid, gid) }

func (b *jfsBilly) Chown(name string, uid, gid int) error {
	return b.withFile(name, func(f *fs.File) syscall.Errno { return f.Chown(b.ctx, uint32(uid), uint32(gid)) })
}

func (b *jfsBilly) Chtimes(name string, atime, mtime time.Time) error {
	return b.withFile(name, func(f *fs.File) syscall.Errno {
		return f.Utime2(b.ctx, atime.Unix(), int64(atime.Nanosecond()), mtime.Unix(), int64(mtime.Nanosecond()))
	})
}

func (b *jfsBilly) flushAll() {
	if b.writers != nil {
		b.writers.flushAll()
	}
}

// jfsFile is a billy.File over a JuiceFS file. It keeps its own offset and
// uses positional reads and writes, so concurrent NFS calls that share a
// pooled JuiceFS handle cannot move each other's position.
type jfsFile struct {
	f       *fs.File
	ctx     meta.Context
	name    string
	off     int64
	release func() // set when the JuiceFS handle is pooled
}

func (j *jfsFile) Name() string { return j.name }

func (j *jfsFile) Read(p []byte) (int, error) {
	n, err := j.ReadAt(p, j.off)
	j.off += int64(n)
	return n, err
}

func (j *jfsFile) ReadAt(p []byte, off int64) (int, error) {
	n, err := j.f.Pread(j.ctx, p, off)
	if err == nil && n < len(p) {
		err = io.EOF
	}
	return n, err
}

func (j *jfsFile) Write(p []byte) (int, error) {
	n, err := j.WriteAt(p, j.off)
	j.off += int64(n)
	return n, err
}

func (j *jfsFile) WriteAt(p []byte, off int64) (int, error) {
	n, e := j.f.Pwrite(j.ctx, p, off)
	return n, errOf(e)
}

func (j *jfsFile) Seek(off int64, whence int) (int64, error) {
	switch whence {
	case io.SeekStart:
	case io.SeekCurrent:
		off += j.off
	case io.SeekEnd:
		info, _ := j.f.Stat()
		off += info.Size()
	default:
		return 0, syscall.EINVAL
	}
	if off < 0 {
		return 0, syscall.EINVAL
	}
	j.off = off
	return off, nil
}

func (j *jfsFile) Close() error {
	if j.release != nil {
		j.release()
		return nil
	}
	return errOf(j.f.Close(j.ctx))
}

func (j *jfsFile) Lock() error   { return nil }
func (j *jfsFile) Unlock() error { return nil }

func (j *jfsFile) Truncate(size int64) error { return errOf(j.f.Truncate(j.ctx, uint64(size))) }

// pooled is one JuiceFS handle shared by several WRITE calls.
type pooled struct {
	f       *fs.File
	refs    int
	used    time.Time
	dead    bool
}

func underPath(k, p string) bool { return k == p || strings.HasPrefix(k, p+"/") }

// writeHandles keeps one read-write handle per file between WRITE calls.
// JuiceFS uploads each full 4 MiB block in the background as it fills; the
// rest is flushed when the file has been idle for `delay`, when anything
// else touches the file, and when the server shuts down. A write is
// acknowledged to the client before that flush, so a crash of this process
// loses at most the last `delay` of writes to a file.
type writeHandles struct {
	ctx   meta.Context
	delay time.Duration
	mu    sync.Mutex
	m     map[string]*pooled
}

func newWriteHandles(ctx meta.Context, delay time.Duration) *writeHandles {
	w := &writeHandles{ctx: ctx, delay: delay, m: map[string]*pooled{}}
	tick := delay / 4
	if tick < 20*time.Millisecond {
		tick = 20 * time.Millisecond
	}
	go func() {
		for range time.Tick(tick) {
			w.sweep()
		}
	}()
	return w
}

func (w *writeHandles) get(jfs *fs.FileSystem, p string) (billy.File, error) {
	w.mu.Lock()
	if h, ok := w.m[p]; ok && !h.dead {
		h.refs++
		h.used = time.Now()
		w.mu.Unlock()
		return &jfsFile{f: h.f, ctx: w.ctx, name: p, release: func() { w.release(h) }}, nil
	}
	w.mu.Unlock()
	f, e := jfs.Open(w.ctx, p, vfs.MODE_MASK_R|vfs.MODE_MASK_W)
	if e != 0 {
		return nil, e
	}
	h := &pooled{f: f, refs: 1, used: time.Now()}
	w.mu.Lock()
	if old, ok := w.m[p]; ok && !old.dead {
		// Another call opened it first; use that one.
		old.refs++
		old.used = time.Now()
		w.mu.Unlock()
		f.Close(w.ctx)
		return &jfsFile{f: old.f, ctx: w.ctx, name: p, release: func() { w.release(old) }}, nil
	}
	w.m[p] = h
	w.mu.Unlock()
	return &jfsFile{f: f, ctx: w.ctx, name: p, release: func() { w.release(h) }}, nil
}

// adopt pools a handle the caller already opened for writing, such as a
// newly created file, replacing any idle handle for the same path.
func (w *writeHandles) adopt(p string, f *fs.File) billy.File {
	stale := w.take(func(k string, _ *pooled) bool { return k == p })
	if err := w.closeAll(stale); err != nil {
		logger.Errorf("flush %s: %s", p, err)
	}
	h := &pooled{f: f, refs: 1, used: time.Now()}
	w.mu.Lock()
	w.m[p] = h
	w.mu.Unlock()
	return &jfsFile{f: f, ctx: w.ctx, name: p, release: func() { w.release(h) }}
}

func (w *writeHandles) release(h *pooled) {
	w.mu.Lock()
	h.refs--
	h.used = time.Now()
	w.mu.Unlock()
}

// stat is the open handle's view of a file with buffered writes.
func (w *writeHandles) stat(p string) (*fs.FileStat, bool) {
	w.mu.Lock()
	h, ok := w.m[p]
	w.mu.Unlock()
	if !ok || h.dead {
		return nil, false
	}
	info, _ := h.f.Stat()
	st, ok := info.(*fs.FileStat)
	return st, ok
}

// pendingLength is the length a file with buffered writes will have.
func (w *writeHandles) pendingLength(p string) (int64, bool) {
	w.mu.Lock()
	h, ok := w.m[p]
	w.mu.Unlock()
	if !ok {
		return 0, false
	}
	info, _ := h.f.Stat()
	return info.Size(), true
}

// take removes the handles for p and everything below it from the pool and
// waits for in-flight calls on them to finish.
func (w *writeHandles) take(match func(string, *pooled) bool) []*pooled {
	var out []*pooled
	w.mu.Lock()
	for k, h := range w.m {
		if match(k, h) {
			delete(w.m, k)
			h.dead = true
			out = append(out, h)
		}
	}
	w.mu.Unlock()
	for _, h := range out {
		for {
			w.mu.Lock()
			busy := h.refs > 0
			w.mu.Unlock()
			if !busy {
				break
			}
			time.Sleep(time.Millisecond)
		}
	}
	return out
}

func (w *writeHandles) closeAll(hs []*pooled) error {
	var first error
	for _, h := range hs {
		if e := h.f.Close(w.ctx); e != 0 && first == nil {
			first = e
		}
	}
	return first
}

func (w *writeHandles) flush(p string) error {
	return w.closeAll(w.take(func(k string, _ *pooled) bool { return underPath(k, p) }))
}

func (w *writeHandles) flushAll() {
	if err := w.closeAll(w.take(func(string, *pooled) bool { return true })); err != nil {
		logger.Errorf("flush on exit: %s", err)
	}
}

func (w *writeHandles) sweep() {
	now := time.Now()
	idle := w.take(func(_ string, h *pooled) bool { return h.refs == 0 && now.Sub(h.used) >= w.delay })
	if err := w.closeAll(idle); err != nil {
		logger.Errorf("flush: %s", err)
	}
}
