// Copied into JuiceFS's cmd package by nfs/build.sh. It exposes a JuiceFS
// volume through go-nfs, so macOS can mount it with its own NFS client and
// without macFUSE.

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
	handles *readHandles
}

func newJfsBilly(jfs *fs.FileSystem, handleTTL time.Duration) *jfsBilly {
	ctx := meta.NewContext(uint32(os.Getpid()), uint32(os.Getuid()), []uint32{uint32(os.Getgid())})
	b := &jfsBilly{fs: jfs, ctx: ctx}
	if handleTTL > 0 {
		b.handles = newReadHandles(ctx, handleTTL)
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
}

func (i fileInfo) Name() string { return i.name }
func (i fileInfo) Sys() interface{} {
	a := i.FileStat.Attr()
	return &nfsfile.FileInfo{Nlink: a.Nlink, UID: a.Uid, GID: a.Gid, Fileid: uint64(i.FileStat.Inode())}
}

func wrapInfo(st *fs.FileStat, p string) os.FileInfo {
	return fileInfo{st, path.Base(p)}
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
	if write || flag&os.O_CREATE != 0 {
		b.forget(p)
	}
	if flag&os.O_CREATE != 0 {
		f, e := b.fs.Create(b.ctx, p, uint16(perm.Perm()), 0)
		if e == 0 {
			return &jfsFile{f: f, ctx: b.ctx, name: p}, nil
		}
		if e != syscall.EEXIST || flag&os.O_EXCL != 0 {
			return nil, e
		}
	}
	if !write && b.handles != nil {
		if f := b.handles.get(b.fs, p); f != nil {
			return f, nil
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
	if flag&os.O_TRUNC != 0 && write {
		if e := f.Truncate(b.ctx, 0); e != 0 {
			f.Close(b.ctx)
			return nil, e
		}
	}
	jf := &jfsFile{f: f, ctx: b.ctx, name: p}
	if flag&os.O_APPEND != 0 {
		if _, err := jf.Seek(0, io.SeekEnd); err != nil {
			jf.Close()
			return nil, err
		}
	}
	return jf, nil
}

func (b *jfsBilly) Stat(name string) (os.FileInfo, error) {
	p := clean(name)
	st, e := b.fs.Stat(b.ctx, p)
	if e != 0 {
		return nil, e
	}
	return wrapInfo(st, p), nil
}

func (b *jfsBilly) Lstat(name string) (os.FileInfo, error) {
	p := clean(name)
	st, e := b.fs.Lstat(b.ctx, p)
	if e != 0 {
		return nil, e
	}
	return wrapInfo(st, p), nil
}

func (b *jfsBilly) Rename(from, to string) error {
	from, to = clean(from), clean(to)
	b.forget(from)
	b.forget(to)
	return errOf(b.fs.Rename(b.ctx, from, to, 0))
}

func (b *jfsBilly) Remove(name string) error {
	p := clean(name)
	b.forget(p)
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
			out = append(out, fileInfo{st, st.Name()})
		}
	}
	return out, nil
}

func (b *jfsBilly) MkdirAll(name string, perm os.FileMode) error {
	p := clean(name)
	cur := ""
	for _, part := range strings.Split(strings.Trim(p, "/"), "/") {
		if part == "" {
			continue
		}
		cur += "/" + part
		if e := b.fs.Mkdir(b.ctx, cur, uint16(perm.Perm()), 0); e != 0 && e != syscall.EEXIST {
			return e
		}
	}
	return nil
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
	b.forget(p)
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

func (b *jfsBilly) forget(p string) {
	if b.handles != nil {
		b.handles.forget(p)
	}
}

// jfsFile is a billy.File over a JuiceFS file.
type jfsFile struct {
	f      *fs.File
	ctx    meta.Context
	name   string
	shared *sharedHandle // set when the handle is borrowed from readHandles
}

func (j *jfsFile) Name() string { return j.name }

func (j *jfsFile) Read(p []byte) (int, error) { return j.f.Read(j.ctx, p) }

func (j *jfsFile) ReadAt(p []byte, off int64) (int, error) {
	n, err := j.f.Pread(j.ctx, p, off)
	if err == nil && n < len(p) {
		err = io.EOF
	}
	return n, err
}

func (j *jfsFile) Write(p []byte) (int, error) {
	n, e := j.f.Write(j.ctx, p)
	return n, errOf(e)
}

func (j *jfsFile) WriteAt(p []byte, off int64) (int, error) {
	n, e := j.f.Pwrite(j.ctx, p, off)
	return n, errOf(e)
}

func (j *jfsFile) Seek(off int64, whence int) (int64, error) { return j.f.Seek(j.ctx, off, whence) }

func (j *jfsFile) Close() error {
	if j.shared != nil {
		j.shared.release()
		return nil
	}
	return errOf(j.f.Close(j.ctx))
}

func (j *jfsFile) Lock() error   { return nil }
func (j *jfsFile) Unlock() error { return nil }

func (j *jfsFile) Truncate(size int64) error { return errOf(j.f.Truncate(j.ctx, uint64(size))) }

// readHandles keeps read-only JuiceFS handles open for a short time. go-nfs
// opens and closes the file on every READ call, and a 4 MiB file arrives as
// many READ calls; reusing the handle saves a metadata open for each one.
// Any write, rename, removal or attribute change through this server drops
// the cached handle. Changes made by other clients are seen once the handle
// expires, the same window as JuiceFS's own --open-cache.
type readHandles struct {
	ctx meta.Context
	ttl time.Duration
	mu  sync.Mutex
	m   map[string]*sharedHandle
}

type sharedHandle struct {
	owner   *readHandles
	f       *fs.File
	path    string
	refs    int
	expires time.Time
	dead    bool
}

func newReadHandles(ctx meta.Context, ttl time.Duration) *readHandles {
	r := &readHandles{ctx: ctx, ttl: ttl, m: map[string]*sharedHandle{}}
	go func() {
		for range time.Tick(ttl) {
			r.sweep()
		}
	}()
	return r
}

func (r *readHandles) get(jfs *fs.FileSystem, p string) *jfsFile {
	r.mu.Lock()
	if h, ok := r.m[p]; ok && time.Now().Before(h.expires) {
		h.refs++
		r.mu.Unlock()
		return &jfsFile{f: h.f, ctx: r.ctx, name: p, shared: h}
	}
	r.mu.Unlock()
	f, e := jfs.Open(r.ctx, p, vfs.MODE_MASK_R)
	if e != 0 {
		return nil
	}
	if st, err := f.Stat(); err != nil || st.IsDir() {
		f.Close(r.ctx)
		return nil
	}
	h := &sharedHandle{owner: r, f: f, path: p, refs: 1, expires: time.Now().Add(r.ttl)}
	r.mu.Lock()
	if old, ok := r.m[p]; ok {
		old.kill()
	}
	r.m[p] = h
	r.mu.Unlock()
	return &jfsFile{f: f, ctx: r.ctx, name: p, shared: h}
}

// kill marks a handle unused by the cache; it is closed once its last reader
// returns it. The caller holds r.mu.
func (h *sharedHandle) kill() {
	h.dead = true
	if h.refs == 0 {
		go h.f.Close(h.owner.ctx)
	}
}

func (h *sharedHandle) release() {
	r := h.owner
	r.mu.Lock()
	defer r.mu.Unlock()
	h.refs--
	if h.dead && h.refs == 0 {
		go h.f.Close(r.ctx)
	}
}

func (r *readHandles) forget(p string) {
	r.mu.Lock()
	defer r.mu.Unlock()
	for k, h := range r.m {
		if k == p || strings.HasPrefix(k, p+"/") {
			delete(r.m, k)
			h.kill()
		}
	}
}

func (r *readHandles) sweep() {
	now := time.Now()
	r.mu.Lock()
	defer r.mu.Unlock()
	for k, h := range r.m {
		if now.After(h.expires) {
			delete(r.m, k)
			h.kill()
		}
	}
}
