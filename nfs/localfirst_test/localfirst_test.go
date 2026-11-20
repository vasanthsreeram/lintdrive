package cmd

import (
	"bytes"
	"errors"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/go-git/go-billy/v5"
)

// dirLower is a shared volume kept in a plain directory. offline makes
// every call fail as if the metadata server were unreachable.
type dirLower struct {
	root    string
	offline atomic.Bool
}

func (d *dirLower) p(name string) string { return filepath.Join(d.root, filepath.FromSlash(clean(name))) }
func (d *dirLower) check() error {
	if d.offline.Load() {
		return syscall.EIO
	}
	return nil
}

type dirFile struct {
	*os.File
	name string
}

func (f *dirFile) Name() string  { return f.name }
func (f *dirFile) Lock() error   { return nil }
func (f *dirFile) Unlock() error { return nil }

func (d *dirLower) Create(n string) (billy.File, error) {
	return d.OpenFile(n, os.O_RDWR|os.O_CREATE|os.O_TRUNC, 0o666)
}
func (d *dirLower) Open(n string) (billy.File, error) { return d.OpenFile(n, os.O_RDONLY, 0) }
func (d *dirLower) OpenFile(n string, flag int, perm os.FileMode) (billy.File, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	f, err := os.OpenFile(d.p(n), flag, perm)
	if err != nil {
		return nil, err
	}
	return &dirFile{f, n}, nil
}
func (d *dirLower) Stat(n string) (os.FileInfo, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	return os.Stat(d.p(n))
}
func (d *dirLower) Lstat(n string) (os.FileInfo, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	return os.Lstat(d.p(n))
}
func (d *dirLower) Rename(a, b string) error {
	if err := d.check(); err != nil {
		return err
	}
	return os.Rename(d.p(a), d.p(b))
}
func (d *dirLower) Remove(n string) error {
	if err := d.check(); err != nil {
		return err
	}
	return os.Remove(d.p(n))
}
func (d *dirLower) Join(e ...string) string { return filepath.Join(e...) }
func (d *dirLower) TempFile(string, string) (billy.File, error) {
	return nil, billy.ErrNotSupported
}
func (d *dirLower) ReadDir(n string) ([]os.FileInfo, error) {
	if err := d.check(); err != nil {
		return nil, err
	}
	ents, err := os.ReadDir(d.p(n))
	if err != nil {
		return nil, err
	}
	var out []os.FileInfo
	for _, e := range ents {
		if fi, err := e.Info(); err == nil {
			out = append(out, fi)
		}
	}
	return out, nil
}
func (d *dirLower) MkdirAll(n string, perm os.FileMode) error {
	if err := d.check(); err != nil {
		return err
	}
	return os.MkdirAll(d.p(n), perm)
}
func (d *dirLower) Symlink(t, l string) error {
	if err := d.check(); err != nil {
		return err
	}
	return os.Symlink(t, d.p(l))
}
func (d *dirLower) Readlink(l string) (string, error) {
	if err := d.check(); err != nil {
		return "", err
	}
	return os.Readlink(d.p(l))
}
func (d *dirLower) Chroot(string) (billy.Filesystem, error) { return nil, billy.ErrNotSupported }
func (d *dirLower) Root() string                             { return "/" }
func (d *dirLower) Chmod(n string, m os.FileMode) error {
	if err := d.check(); err != nil {
		return err
	}
	return os.Chmod(d.p(n), m)
}
func (d *dirLower) Lchown(n string, u, g int) error { return d.check() }
func (d *dirLower) Chown(n string, u, g int) error  { return d.check() }
func (d *dirLower) Chtimes(n string, a, m time.Time) error {
	if err := d.check(); err != nil {
		return err
	}
	return os.Chtimes(d.p(n), a, m)
}

func setup(t *testing.T) (*dirLower, string) {
	t.Helper()
	base := t.TempDir()
	lower := &dirLower{root: filepath.Join(base, "shared")}
	if err := os.MkdirAll(lower.root, 0o755); err != nil {
		t.Fatal(err)
	}
	return lower, filepath.Join(base, "state")
}

func open(t *testing.T, lower *dirLower, state, device string) *localFirst {
	t.Helper()
	l, err := newLocalFirst(lower, state, device)
	if err != nil {
		t.Fatal(err)
	}
	return l
}

func write(t *testing.T, fs billy.Filesystem, name string, data []byte) {
	t.Helper()
	f, err := fs.OpenFile(name, os.O_RDWR|os.O_CREATE|os.O_TRUNC, 0o644)
	if err != nil {
		t.Fatalf("create %s: %v", name, err)
	}
	if _, err := f.Write(data); err != nil {
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
	if c, ok := fs.(interface{ Commit(string) error }); ok {
		if err := c.Commit(name); err != nil {
			t.Fatal(err)
		}
	}
}

func read(fs billy.Filesystem, name string) ([]byte, error) {
	f, err := fs.Open(name)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	var b bytes.Buffer
	_, err = b.ReadFrom(f)
	return b.Bytes(), err
}

// tree lists every file under root with its content, skipping upload temps.
func tree(t *testing.T, fs billy.Filesystem, root string) map[string]string {
	t.Helper()
	out := map[string]string{}
	var walk func(string)
	walk = func(d string) {
		ents, err := fs.ReadDir(d)
		if err != nil {
			t.Fatalf("readdir %s: %v", d, err)
		}
		for _, e := range ents {
			p := strings.TrimSuffix(d, "/") + "/" + e.Name()
			if strings.HasPrefix(e.Name(), lfUploadPrefix) {
				t.Errorf("upload temp left behind: %s", p)
				continue
			}
			if e.IsDir() {
				out[p+"/"] = ""
				walk(p)
			} else {
				b, err := read(fs, p)
				if err != nil {
					t.Fatalf("read %s: %v", p, err)
				}
				out[p] = string(b)
			}
		}
	}
	walk(root)
	return out
}

func keys(m map[string]string) []string {
	var k []string
	for x := range m {
		k = append(k, x)
	}
	sort.Strings(k)
	return k
}

func sameTree(t *testing.T, what string, got, want map[string]string) {
	t.Helper()
	if len(got) != len(want) {
		t.Fatalf("%s: got %v, want %v", what, keys(got), keys(want))
	}
	for k, v := range want {
		if got[k] != v {
			t.Fatalf("%s: %s = %q, want %q (all: %v)", what, k, got[k], v, keys(got))
		}
	}
}

func syncAll(t *testing.T, l *localFirst) {
	t.Helper()
	l.start()
	if err := l.drain(10 * time.Second); err != nil {
		l.mu.Lock()
		q := append([]lfRec(nil), l.queue...)
		l.mu.Unlock()
		t.Fatalf("drain: %v (status %+v) queue %+v", err, l.status(), q)
	}
	l.close()
}

func TestWritesAreLocalThenUploaded(t *testing.T) {
	lower, state := setup(t)
	l := open(t, lower, state, "Mac")
	if err := l.MkdirAll("/proj/src", 0o755); err != nil {
		t.Fatal(err)
	}
	write(t, l, "/proj/src/a.txt", []byte("alpha"))
	write(t, l, "/proj/b.txt", []byte("beta"))
	// Visible here at once, not yet on the shared volume.
	if b, _ := read(l, "/proj/src/a.txt"); string(b) != "alpha" {
		t.Fatalf("local read %q", b)
	}
	if _, err := os.Stat(filepath.Join(lower.root, "proj")); !os.IsNotExist(err) {
		t.Fatalf("uploaded before the background sync ran: %v", err)
	}
	if s := l.status(); s.Pending == 0 {
		t.Fatal("nothing pending")
	}
	syncAll(t, l)
	want := map[string]string{"/proj/": "", "/proj/src/": "", "/proj/src/a.txt": "alpha", "/proj/b.txt": "beta"}
	sameTree(t, "shared", tree(t, lower, "/"), want)
	sameTree(t, "local", tree(t, l, "/"), want)
	if s := l.status(); s.Pending != 0 || s.OldestSeconds != 0 {
		t.Fatalf("status after sync %+v", s)
	}
}

func TestSharedFilesMergeAndCopyUp(t *testing.T) {
	lower, state := setup(t)
	os.MkdirAll(filepath.Join(lower.root, "docs"), 0o755)
	os.WriteFile(filepath.Join(lower.root, "docs/old.md"), []byte("old"), 0o644)
	os.WriteFile(filepath.Join(lower.root, "docs/edit.md"), []byte("0123456789"), 0o644)
	l := open(t, lower, state, "Mac")
	if b, _ := read(l, "/docs/old.md"); string(b) != "old" {
		t.Fatalf("shared file read %q", b)
	}
	// In-place edit of a shared file (go-nfs opens O_RDWR for each WRITE).
	f, err := l.OpenFile("/docs/edit.md", os.O_RDWR, 0)
	if err != nil {
		t.Fatal(err)
	}
	f.(*lfFile).WriteAt([]byte("AB"), 2)
	f.Close()
	write(t, l, "/docs/new.md", []byte("new"))
	if err := l.Remove("/docs/old.md"); err != nil {
		t.Fatal(err)
	}
	want := map[string]string{"/docs/": "", "/docs/edit.md": "01AB456789", "/docs/new.md": "new"}
	sameTree(t, "local before sync", tree(t, l, "/"), want)
	syncAll(t, l)
	sameTree(t, "shared", tree(t, lower, "/"), want)
	sameTree(t, "local", tree(t, l, "/"), want)
}

// Chains of create, rename and delete reach the shared volume in order and
// end in the same state as here.
func TestOrderingChains(t *testing.T) {
	lower, state := setup(t)
	os.MkdirAll(filepath.Join(lower.root, "keep"), 0o755)
	os.WriteFile(filepath.Join(lower.root, "keep/shared.txt"), []byte("s"), 0o644)
	l := open(t, lower, state, "Mac")
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	// create -> rename -> delete
	write(t, l, "/x1", []byte("1"))
	must(l.Rename("/x1", "/x2"))
	must(l.Remove("/x2"))
	// create -> rename -> rename back -> edit
	write(t, l, "/y1", []byte("1"))
	must(l.Rename("/y1", "/y2"))
	must(l.Rename("/y2", "/y1"))
	write(t, l, "/y1", []byte("y-final"))
	// new directory with files, renamed before upload, then a file deleted
	must(l.MkdirAll("/d1/sub", 0o755))
	write(t, l, "/d1/sub/f", []byte("f"))
	write(t, l, "/d1/g", []byte("g"))
	must(l.Rename("/d1", "/d2"))
	must(l.Remove("/d2/g"))
	// editor save: temp, rename over a shared file
	write(t, l, "/keep/shared.txt.swp", []byte("edited"))
	must(l.Rename("/keep/shared.txt.swp", "/keep/shared.txt"))
	// delete and re-create the same name
	write(t, l, "/z", []byte("first"))
	must(l.Remove("/z"))
	write(t, l, "/z", []byte("second"))
	// rename shared file, then delete the directory content
	write(t, l, "/keep/tmp", []byte("t"))
	must(l.Remove("/keep/tmp"))

	want := map[string]string{
		"/y1": "y-final", "/d2/": "", "/d2/sub/": "", "/d2/sub/f": "f",
		"/keep/": "", "/keep/shared.txt": "edited", "/z": "second",
	}
	sameTree(t, "local before sync", tree(t, l, "/"), want)
	syncAll(t, l)
	sameTree(t, "shared", tree(t, lower, "/"), want)
	sameTree(t, "local after sync", tree(t, l, "/"), want)

	// The same chains, uploaded one step at a time (sync running throughout).
	lower2, state2 := setup(t)
	l2 := open(t, lower2, state2, "Mac")
	l2.start()
	write(t, l2, "/a", []byte("1"))
	must(l2.Rename("/a", "/b"))
	must(l2.MkdirAll("/dir", 0o755))
	must(l2.Rename("/b", "/dir/c"))
	time.Sleep(50 * time.Millisecond)
	write(t, l2, "/dir/c", []byte("2"))
	must(l2.Rename("/dir/c", "/e"))
	must(l2.Remove("/dir"))
	must(l2.drain(10 * time.Second))
	l2.close()
	sameTree(t, "shared (live)", tree(t, lower2, "/"), map[string]string{"/e": "2"})
}

// A crash after acknowledging loses nothing: the journal is replayed on
// restart and uploaded in order.
func TestCrashReplay(t *testing.T) {
	lower, state := setup(t)
	l := open(t, lower, state, "Mac")
	l.MkdirAll("/c", 0o755)
	for i := 0; i < 20; i++ {
		write(t, l, "/c/f"+string(rune('a'+i)), bytes.Repeat([]byte{byte(i)}, 1000+i))
	}
	l.Rename("/c/fa", "/c/renamed")
	l.Remove("/c/fb")
	want := tree(t, l, "/")
	// "kill -9": the first instance stops without saving anything more, and
	// a torn record is left at the end of the journal.
	jf, _ := os.OpenFile(filepath.Join(state, "journal"), os.O_WRONLY|os.O_APPEND, 0)
	jf.Write([]byte(`{"q":999,"o":"put","p":"/torn`))
	jf.Close()

	l2 := open(t, lower, state, "Mac")
	if s := l2.status(); s.Pending == 0 {
		t.Fatal("restart lost the pending changes")
	}
	sameTree(t, "local after restart", tree(t, l2, "/"), want)
	syncAll(t, l2)
	sameTree(t, "shared", tree(t, lower, "/"), want)

	// Crash in the middle of uploading: the saved state lags the shared
	// volume. Replaying must not make conflict copies of its own uploads.
	l3 := open(t, lower, state, "Mac")
	write(t, l3, "/c/fc", []byte("changed"))
	snap, _ := os.ReadFile(filepath.Join(state, "state.json"))
	journal, _ := os.ReadFile(filepath.Join(state, "journal"))
	syncAll(t, l3)
	os.WriteFile(filepath.Join(state, "state.json"), snap, 0o600)
	os.WriteFile(filepath.Join(state, "journal"), journal, 0o600)
	l4 := open(t, lower, state, "Mac")
	syncAll(t, l4)
	want["/c/fc"] = "changed"
	sameTree(t, "shared after replayed upload", tree(t, lower, "/"), want)
	if l4.status().Conflicts != 0 {
		t.Fatal("replay made a conflict copy of its own upload")
	}
}

// Another device changed or deleted files before this one uploaded: both kept.
func TestConflicts(t *testing.T) {
	lower, state := setup(t)
	os.WriteFile(filepath.Join(lower.root, "plan.md"), []byte("v1"), 0o644)
	os.WriteFile(filepath.Join(lower.root, "gone.md"), []byte("keep me"), 0o644)
	l := open(t, lower, state, "Mac mini")
	write(t, l, "/plan.md", []byte("mine"))
	write(t, l, "/both-new.txt", []byte("mine too"))
	if err := l.Remove("/gone.md"); err != nil {
		t.Fatal(err)
	}
	// Meanwhile on another device (mtime moved on so the change is seen).
	later := time.Now().Add(2 * time.Second)
	os.WriteFile(filepath.Join(lower.root, "plan.md"), []byte("theirs"), 0o644)
	os.Chtimes(filepath.Join(lower.root, "plan.md"), later, later)
	os.WriteFile(filepath.Join(lower.root, "both-new.txt"), []byte("their new"), 0o644)
	os.WriteFile(filepath.Join(lower.root, "gone.md"), []byte("edited elsewhere"), 0o644)
	os.Chtimes(filepath.Join(lower.root, "gone.md"), later, later)
	syncAll(t, l)
	want := map[string]string{
		"/plan.md":                      "theirs",
		"/plan (from Mac mini).md":      "mine",
		"/both-new.txt":                 "their new",
		"/both-new (from Mac mini).txt": "mine too",
		"/gone.md":                      "edited elsewhere",
	}
	sameTree(t, "shared", tree(t, lower, "/"), want)
	l.lmu.Lock()
	l.listings = map[string]*lfListing{}
	l.lmu.Unlock()
	sameTree(t, "local", tree(t, l, "/"), want)
	if c := l.status().Conflicts; c != 3 {
		t.Fatalf("conflicts %d, want 3", c)
	}
}

// Another device's edit replaces this computer's clean copy.
func TestRemoteEditReplacesCleanCopy(t *testing.T) {
	lower, state := setup(t)
	l := open(t, lower, state, "Mac")
	write(t, l, "/f.txt", []byte("mine"))
	l.start()
	defer l.close()
	if err := l.drain(5 * time.Second); err != nil {
		t.Fatal(err)
	}
	if _, err := l.ReadDir("/"); err != nil { // keep the listing in use
		t.Fatal(err)
	}
	later := time.Now().Add(2 * time.Second)
	os.WriteFile(filepath.Join(lower.root, "f.txt"), []byte("theirs, longer"), 0o644)
	os.Chtimes(filepath.Join(lower.root, "f.txt"), later, later)
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		l.ReadDir("/")
		if b, _ := read(l, "/f.txt"); string(b) == "theirs, longer" {
			return
		}
		time.Sleep(100 * time.Millisecond)
	}
	b, _ := read(l, "/f.txt")
	t.Fatalf("still reading %q", b)
}

// With the shared volume unreachable, writes and reads of local copies go
// on, and everything is uploaded on reconnect.
func TestOffline(t *testing.T) {
	lower, state := setup(t)
	os.WriteFile(filepath.Join(lower.root, "seen.txt"), []byte("seen"), 0o644)
	l := open(t, lower, state, "Mac")
	write(t, l, "/mine.txt", []byte("v1"))
	if _, err := l.ReadDir("/"); err != nil {
		t.Fatal(err)
	}
	l.start()
	defer l.close()
	if err := l.drain(5 * time.Second); err != nil {
		t.Fatal(err)
	}
	lower.offline.Store(true)
	start := time.Now()
	write(t, l, "/mine.txt", []byte("v2 offline"))
	if err := l.MkdirAll("/new", 0o755); err != nil {
		t.Fatal(err)
	}
	write(t, l, "/new/a", []byte("a"))
	if err := l.Rename("/new/a", "/new/b"); err != nil {
		t.Fatal(err)
	}
	if b, err := read(l, "/mine.txt"); err != nil || string(b) != "v2 offline" {
		t.Fatalf("offline read %q %v", b, err)
	}
	if _, err := l.Lstat("/seen.txt"); err != nil {
		t.Fatalf("cached listing offline: %v", err)
	}
	if d := time.Since(start); d > time.Second {
		t.Fatalf("offline writes took %v", d)
	}
	time.Sleep(1500 * time.Millisecond)
	s := l.status()
	if s.Online || s.Pending == 0 || s.OldestSeconds < 1 {
		t.Fatalf("offline status %+v", s)
	}
	lower.offline.Store(false)
	if err := l.drain(15 * time.Second); err != nil {
		t.Fatalf("after reconnect: %v %+v", err, l.status())
	}
	want := map[string]string{"/seen.txt": "seen", "/mine.txt": "v2 offline", "/new/": "", "/new/b": "a"}
	sameTree(t, "shared after reconnect", tree(t, lower, "/"), want)
	if !l.status().Online {
		t.Fatal("still offline")
	}
}

func TestConflictPathMatchesDesktopSync(t *testing.T) {
	for in, want := range map[string]string{
		"/a/b/report.pdf": "/a/b/report (from Mac).pdf",
		"/Makefile":       "/Makefile (from Mac)",
		"/.env":           "/.env (from Mac)",
	} {
		if got := lfConflictPath(in, "Mac"); got != want {
			t.Errorf("%s: %s, want %s", in, got, want)
		}
	}
	if got := lfConflictPath("/x", "a/b"); got != "/x (from a-b)" {
		t.Errorf("device with slash: %s", got)
	}
}

func TestExclusiveCreateAndErrors(t *testing.T) {
	lower, state := setup(t)
	os.WriteFile(filepath.Join(lower.root, "s"), []byte("s"), 0o644)
	l := open(t, lower, state, "Mac")
	if _, err := l.OpenFile("/s", os.O_RDWR|os.O_CREATE|os.O_EXCL, 0o644); !errors.Is(err, os.ErrExist) {
		t.Fatalf("exclusive create over a shared file: %v", err)
	}
	if _, err := l.OpenFile("/nodir/x", os.O_RDWR|os.O_CREATE, 0o644); err == nil {
		t.Fatal("created a file in a missing directory")
	}
	l.MkdirAll("/d", 0o755)
	write(t, l, "/d/x", []byte("x"))
	if err := l.Remove("/d"); !errors.Is(err, syscall.ENOTEMPTY) {
		t.Fatalf("remove non-empty directory: %v", err)
	}
}

// Files created while the background sync runs all arrive (the sync used to
// wake on the record before the local copy existed and drop the upload).
func TestCreatesWhileSyncRuns(t *testing.T) {
	lower, state := setup(t)
	l := open(t, lower, state, "Mac")
	l.start()
	defer l.close()
	l.MkdirAll("/live", 0o755)
	want := map[string]string{"/live/": ""}
	for i := 0; i < 300; i++ {
		name := "/live/f" + string(rune('a'+i%26)) + string(rune('a'+i/26))
		write(t, l, name, []byte(name))
		want[name] = name
	}
	if err := l.drain(20 * time.Second); err != nil {
		t.Fatal(err)
	}
	sameTree(t, "shared", tree(t, lower, "/"), want)
}

// A directory held here shows a new time when another device changes it,
// so the Mac drops its cached names and listing.
func TestDirectoryTimeFollowsSharedChanges(t *testing.T) {
	lower, state := setup(t)
	os.MkdirAll(filepath.Join(lower.root, "d"), 0o755)
	l := open(t, lower, state, "Mac")
	write(t, l, "/d/mine", []byte("x"))
	l.start()
	defer l.close()
	before, err := l.Lstat("/d")
	if err != nil {
		t.Fatal(err)
	}
	rootBefore, _ := l.Lstat("/")
	later := time.Now().Add(3 * time.Second)
	os.WriteFile(filepath.Join(lower.root, "d", "theirs"), []byte("t"), 0o644)
	os.Chtimes(filepath.Join(lower.root, "d"), later, later)
	os.Mkdir(filepath.Join(lower.root, "new"), 0o755)
	os.Chtimes(lower.root, later, later)
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		after, _ := l.Lstat("/d")
		rootAfter, _ := l.Lstat("/")
		if after.ModTime().After(before.ModTime()) && rootAfter.ModTime().After(rootBefore.ModTime()) {
			if _, err := l.Lstat("/d/theirs"); err != nil {
				t.Fatalf("new shared file not visible: %v", err)
			}
			return
		}
		time.Sleep(100 * time.Millisecond)
	}
	t.Fatal("directory time did not change")
}

// Repeated editor saves while the sync runs are never taken for another
// device's change (seen once in 20 saves on the Mac).
func TestEditorSavesWhileSyncRuns(t *testing.T) {
	lower, state := setup(t)
	l := open(t, lower, state, "Mac")
	write(t, l, "/conf.py", []byte("v0"))
	l.start()
	defer l.close()
	var body []byte
	for i := 0; i < 60; i++ {
		body = []byte(strings.Repeat("x", i) + "edit")
		write(t, l, "/conf.py.swp", body)
		if err := l.Rename("/conf.py.swp", "/conf.py"); err != nil {
			t.Fatal(err)
		}
		time.Sleep(time.Duration(i%4) * time.Millisecond)
	}
	if err := l.drain(20 * time.Second); err != nil {
		t.Fatal(err)
	}
	sameTree(t, "shared", tree(t, lower, "/"), map[string]string{"/conf.py": string(body)})
	if c := l.status().Conflicts; c != 0 {
		t.Fatalf("%d false conflicts", c)
	}
}
