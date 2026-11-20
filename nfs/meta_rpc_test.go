// Copied into JuiceFS's pkg/meta by nfs/build.sh. Run with:
//   go test -race -run TestRPC ./pkg/meta/

package meta

import (
	"fmt"
	"net"
	"path"
	"sync"
	"syscall"
	"testing"
	"time"

	"xorm.io/xorm"
)

// rpcPair starts a metadata server on a fresh SQLite volume and returns two
// ldrpc clients with sessions, as two devices would have.
func rpcPair(t *testing.T) (server *dbMeta, a, b Meta) {
	sm, err := newSQLMeta("sqlite3", path.Join(t.TempDir(), "rpc.db"), testConfig())
	if err != nil {
		t.Fatalf("create meta: %s", err)
	}
	if err := sm.Init(testFormat(), true); err != nil {
		t.Fatalf("init: %s", err)
	}
	server = sm.(*dbMeta)
	deleted := make(chan uint64, 1000)
	server.OnMsg(DeleteSlice, func(args ...interface{}) error {
		deleted <- args[0].(uint64)
		return nil
	})
	if err := server.NewSession(true); err != nil {
		t.Fatalf("server session: %s", err)
	}
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	go func() { _ = ServeRPC(server, l) }()
	t.Cleanup(func() { _ = l.Close(); _ = server.CloseSession() })
	client := func() Meta {
		conf := testConfig()
		conf.NoBGJob = true
		m := NewClient("ldrpc://"+l.Addr().String(), conf)
		if _, err := m.Load(true); err != nil {
			t.Fatalf("load: %s", err)
		}
		if err := m.NewSession(true); err != nil {
			t.Fatalf("session: %s", err)
		}
		t.Cleanup(func() { _ = m.CloseSession() })
		return m
	}
	return server, client(), client()
}

func TestRPCFileOps(t *testing.T) {
	_, a, b := rpcPair(t)
	ctx := Background()
	var dir, ino Ino
	attr := &Attr{}
	if st := a.Mkdir(ctx, RootInode, "d", 0755, 022, 0, &dir, attr); st != 0 {
		t.Fatalf("mkdir: %s", st)
	}
	// a missed lookup lists the directory; creating the name afterwards must
	// still be visible to this client at once
	if st := a.Lookup(ctx, dir, "f", &ino, attr, false); st != syscall.ENOENT {
		t.Fatalf("lookup missing: %s", st)
	}
	if st := a.Create(ctx, dir, "f", 0644, 022, 0, &ino, attr); st != 0 {
		t.Fatalf("create: %s", st)
	}
	var got Ino
	if st := a.Lookup(ctx, dir, "f", &got, attr, false); st != 0 || got != ino {
		t.Fatalf("lookup after create: %s %d != %d", st, got, ino)
	}
	if st := a.Lookup(ctx, dir, "._f", &got, attr, false); st != syscall.ENOENT {
		t.Fatalf("lookup ._f: %s", st)
	}
	// write a slice and read it back
	var sliceID uint64
	if st := a.NewSlice(ctx, &sliceID); st != 0 {
		t.Fatalf("new slice: %s", st)
	}
	if st := a.Write(ctx, ino, 0, 0, Slice{Id: sliceID, Size: 100, Len: 100}, time.Now()); st != 0 {
		t.Fatalf("write: %s", st)
	}
	if st := a.GetAttr(ctx, ino, attr); st != 0 || attr.Length != 100 {
		t.Fatalf("length after write: %s %d", st, attr.Length)
	}
	var slices []Slice
	if st := a.Read(ctx, ino, 0, &slices); st != 0 || len(slices) != 1 || slices[0].Id != sliceID {
		t.Fatalf("read: %s %+v", st, slices)
	}
	if st := a.Close(ctx, ino); st != 0 {
		t.Fatalf("close: %s", st)
	}
	// rename, then readdir from the same client and from the other one
	if st := a.Rename(ctx, dir, "f", dir, "g", 0, &got, attr); st != 0 || got != ino {
		t.Fatalf("rename: %s", st)
	}
	if st := a.Lookup(ctx, dir, "f", &got, attr, false); st != syscall.ENOENT {
		t.Fatalf("old name after rename: %s", st)
	}
	names := func(m Meta) map[string]Ino {
		var entries []*Entry
		if st := m.Readdir(ctx, dir, 1, &entries); st != 0 {
			t.Fatalf("readdir: %s", st)
		}
		out := map[string]Ino{}
		for _, e := range entries {
			out[string(e.Name)] = e.Inode
		}
		return out
	}
	if n := names(a); n["g"] != ino || len(n) != 3 { // ".", "..", "g"
		t.Fatalf("readdir a: %v", n)
	}
	if n := names(b); n["g"] != ino {
		t.Fatalf("readdir b: %v", n)
	}
	if st := b.GetAttr(ctx, ino, attr); st != 0 || attr.Length != 100 {
		t.Fatalf("b getattr: %s %d", st, attr.Length)
	}
	// truncate and setattr
	if st := a.Truncate(ctx, ino, 0, 10, attr, false); st != 0 || attr.Length != 10 {
		t.Fatalf("truncate: %s %d", st, attr.Length)
	}
	attr.Mode = 0600
	if st := a.SetAttr(ctx, ino, SetAttrMode, 0, attr); st != 0 || attr.Mode&0777 != 0600 {
		t.Fatalf("chmod: %s %o", st, attr.Mode)
	}
	if st := a.GetAttr(ctx, ino, attr); st != 0 || attr.Length != 10 || attr.Mode&0777 != 0600 {
		t.Fatalf("getattr after changes: %s %d %o", st, attr.Length, attr.Mode)
	}
	// errors come back as errnos
	if st := a.Mkdir(ctx, dir, "g", 0755, 022, 0, &got, attr); st != syscall.EEXIST {
		t.Fatalf("mkdir over file: %s", st)
	}
	if st := a.Rmdir(ctx, RootInode, "d"); st != syscall.ENOTEMPTY {
		t.Fatalf("rmdir non-empty: %s", st)
	}
	if st := a.Unlink(ctx, dir, "g"); st != 0 {
		t.Fatalf("unlink: %s", st)
	}
	if st := a.Lookup(ctx, dir, "g", &got, attr, false); st != syscall.ENOENT {
		t.Fatalf("lookup after unlink: %s", st)
	}
	if st := a.Rmdir(ctx, RootInode, "d"); st != 0 {
		t.Fatalf("rmdir: %s", st)
	}
}

// Another client's change shows up once the short-lived caches expire.
func TestRPCOtherClientVisibility(t *testing.T) {
	_, a, b := rpcPair(t)
	ctx := Background()
	var ino, got Ino
	attr := &Attr{}
	if st := b.Lookup(ctx, RootInode, "x", &got, attr, false); st != syscall.ENOENT {
		t.Fatalf("lookup: %s", st)
	}
	if st := a.Create(ctx, RootInode, "x", 0644, 022, 0, &ino, attr); st != 0 {
		t.Fatalf("create: %s", st)
	}
	deadline := time.Now().Add(rpcListTTL + 500*time.Millisecond)
	for {
		st := b.Lookup(ctx, RootInode, "x", &got, attr, false)
		if st == 0 && got == ino {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("b never saw x: %s", st)
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// A file removed while open on the client keeps its data until it is closed
// (the server must see the client's open files, not its own).
func TestRPCUnlinkOpenFile(t *testing.T) {
	server, a, _ := rpcPair(t)
	ctx := Background()
	var ino Ino
	attr := &Attr{}
	if st := a.Create(ctx, RootInode, "open", 0644, 022, 0, &ino, attr); st != 0 {
		t.Fatalf("create: %s", st)
	}
	if st := a.Unlink(ctx, RootInode, "open"); st != 0 {
		t.Fatalf("unlink: %s", st)
	}
	var n int64
	if err := server.roTxn(ctx, func(s *xorm.Session) error {
		var err error
		n, err = s.Table(&sustained{}).Where("inode = ?", ino).Count()
		return err
	}); err != nil {
		t.Fatal(err)
	}
	if n != 1 {
		t.Fatalf("open file removed without a sustained record (%d)", n)
	}
	if st := a.Close(ctx, ino); st != 0 {
		t.Fatalf("close: %s", st)
	}
}

func TestRPCConcurrentCreates(t *testing.T) {
	_, a, b := rpcPair(t)
	ctx := Background()
	var wg sync.WaitGroup
	errs := make(chan error, 200)
	for c, m := range []Meta{a, b} {
		for w := 0; w < 4; w++ {
			wg.Add(1)
			go func(c, w int, m Meta) {
				defer wg.Done()
				for i := 0; i < 25; i++ {
					var ino Ino
					attr := &Attr{}
					name := fmt.Sprintf("c%d-w%d-%d", c, w, i)
					if st := m.Create(ctx, RootInode, name, 0644, 022, 0, &ino, attr); st != 0 {
						errs <- fmt.Errorf("create %s: %s", name, st)
						return
					}
					if st := m.Close(ctx, ino); st != 0 {
						errs <- fmt.Errorf("close %s: %s", name, st)
						return
					}
					var got Ino
					if st := m.Lookup(ctx, RootInode, name, &got, attr, false); st != 0 || got != ino {
						errs <- fmt.Errorf("lookup %s: %s", name, st)
						return
					}
				}
			}(c, w, m)
		}
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatal(err)
	}
	time.Sleep(rpcListTTL + 100*time.Millisecond)
	var entries []*Entry
	if st := a.Readdir(ctx, RootInode, 0, &entries); st != 0 || len(entries) != 2+200 {
		t.Fatalf("readdir: %s %d", st, len(entries))
	}
}

// A listing B fetched a moment ago must not hide a file A creates after it:
// a stale "missing" answer can stick in macOS's cache of missing names.
func TestRPCListingDoesNotHideNewNames(t *testing.T) {
	_, a, b := rpcPair(t)
	ctx := Background()
	var ino, got Ino
	attr := &Attr{}
	if st := b.Lookup(ctx, RootInode, "other", &got, attr, false); st != syscall.ENOENT {
		t.Fatalf("lookup: %s", st) // fetches and keeps the root's listing
	}
	if st := a.Create(ctx, RootInode, "new", 0644, 022, 0, &ino, attr); st != 0 {
		t.Fatalf("create: %s", st)
	}
	switch {
	case rpcListingMissing && rpcNoWatch:
		// opted in: the listing may answer "missing" until it expires
		time.Sleep(rpcListTTL)
	case !rpcNoWatch:
		// the server's change notice reaches b within moments
		waitFor(t, "b sees new", func() bool { return b.Lookup(ctx, RootInode, "new", &got, attr, false) == 0 })
	}
	if st := b.Lookup(ctx, RootInode, "new", &got, attr, false); st != 0 || got != ino {
		t.Fatalf("b lookup right after a's create: %s", st)
	}
	if st := b.Lookup(ctx, RootInode, "._new", &got, attr, false); st != syscall.ENOENT {
		t.Fatalf("b lookup of ._new: %s", st)
	}
}

func waitFor(t *testing.T, what string, ok func() bool) {
	t.Helper()
	deadline := time.Now().Add(200 * time.Millisecond)
	for !ok() {
		if time.Now().After(deadline) {
			t.Fatalf("%s: not within 200 ms", what)
		}
		time.Sleep(5 * time.Millisecond)
	}
}

// With change notices a client keeps entries for seconds; another client's
// removal, write or rename must still reach it within moments.
func TestRPCChangeNotices(t *testing.T) {
	if rpcNoWatch {
		t.Skip("change notices are off (LDRPC_NO_WATCH)")
	}
	_, a, b := rpcPair(t)
	ctx := Background()
	var ino, got Ino
	attr := &Attr{}
	if st := a.Create(ctx, RootInode, "f", 0644, 022, 0, &ino, attr); st != 0 {
		t.Fatalf("create: %s", st)
	}
	_ = a.Close(ctx, ino)
	waitFor(t, "b sees f", func() bool { return b.Lookup(ctx, RootInode, "f", &got, attr, false) == 0 })
	waitFor(t, "b is watching", func() bool { bm := b.(*rpcMeta); bm.cache.Lock(); defer bm.cache.Unlock(); return bm.cache.watching })
	// b now has f cached: a writes to it
	var sliceID uint64
	if st := a.NewSlice(ctx, &sliceID); st != 0 {
		t.Fatalf("new slice: %s", st)
	}
	if st := a.Write(ctx, ino, 0, 0, Slice{Id: sliceID, Size: 50, Len: 50}, time.Now()); st != 0 {
		t.Fatalf("write: %s", st)
	}
	waitFor(t, "b sees the new length", func() bool { return b.GetAttr(ctx, ino, attr) == 0 && attr.Length == 50 })
	// a renames it away, then removes it
	if st := a.Rename(ctx, RootInode, "f", RootInode, "g", 0, &got, attr); st != 0 {
		t.Fatalf("rename: %s", st)
	}
	waitFor(t, "b loses f", func() bool { return b.Lookup(ctx, RootInode, "f", &got, attr, false) == syscall.ENOENT })
	waitFor(t, "b sees g", func() bool { return b.Lookup(ctx, RootInode, "g", &got, attr, false) == 0 })
	if st := a.Unlink(ctx, RootInode, "g"); st != 0 {
		t.Fatalf("unlink: %s", st)
	}
	waitFor(t, "b loses g", func() bool { return b.Lookup(ctx, RootInode, "g", &got, attr, false) == syscall.ENOENT })
	var entries []*Entry
	waitFor(t, "b's listing is empty", func() bool {
		entries = nil
		return b.Readdir(ctx, RootInode, 0, &entries) == 0 && len(entries) == 2
	})
}
