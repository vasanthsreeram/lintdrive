// Copied into JuiceFS's cmd package by nfs/build.sh, which also registers
// cmdNFS() beside cmdWebDav().

package cmd

import (
	"net"
	"os"
	"os/signal"
	"path"
	"syscall"
	"time"

	"github.com/go-git/go-billy/v5"
	"github.com/juicedata/juicefs/pkg/chunk"
	"github.com/juicedata/juicefs/pkg/fs"
	"github.com/juicedata/juicefs/pkg/meta"
	"github.com/juicedata/juicefs/pkg/object"
	"github.com/juicedata/juicefs/pkg/utils"
	"github.com/urfave/cli/v2"
	nfs "github.com/willscott/go-nfs"
	nfshelper "github.com/willscott/go-nfs/helpers"
)

func cmdNFS() *cli.Command {
	selfFlags := []cli.Flag{
		&cli.StringFlag{
			Name:  "log",
			Usage: "path for NFS server log",
			Value: path.Join(getDefaultLogDir(), "juicefs-nfs.log"), //nolint:typecheck
		},
		&cli.StringFlag{
			Name:  "access-log",
			Usage: "path for JuiceFS access log",
		},
		&cli.BoolFlag{
			Name:    "background",
			Aliases: []string{"d"},
			Usage:   "run in background",
		},
		&cli.StringFlag{
			Name:  "mountpoint",
			Value: "nfs",
			Usage: "the mount point for current volume (to follow symlink)",
		},
		&cli.IntFlag{
			Name:  "handle-limit",
			Value: 1 << 20,
			Usage: "number of NFS file handles to remember; a handle that falls out reads as stale",
		},
		&cli.StringFlag{
			Name:  "write-flush-delay",
			Value: "1s",
			Usage: "keep a file open for writing between NFS WRITE calls and flush it after this much idle time (0 flushes every WRITE)",
		},
		&cli.StringFlag{
			Name:  "local-first",
			Usage: "answer changes from this local directory and upload them in the background (see docs/local-first.md); off by default",
		},
		&cli.StringFlag{
			Name:  "device-name",
			Usage: "name used for conflict copies in local-first mode, as in name (from DEVICE).ext (default: host name)",
		},
	}
	return &cli.Command{
		Name:      "nfs",
		Action:    nfsServe,
		Category:  "SERVICE",
		Usage:     "Serve a volume over NFSv3 for clients without FUSE",
		ArgsUsage: "META-URL ADDRESS",
		Description: `
Serves the volume to one trusted local client. There is no authentication,
so listen on 127.0.0.1 only.

Examples:
$ juicefs nfs sqlite3://myjfs.db 127.0.0.1:19003
$ mount_nfs -o port=19003,mountport=19003,tcp,vers=3,nolocks,locallocks,actimeo=1 127.0.0.1:/ ~/LintDrive`,
		// A 1 s entry cache, like the directory and attribute caches: without it
		// every NFS call on a file looks its name up in the metadata database.
		Flags: expandFlags(selfFlags, clientFlags(1), shareInfoFlags()),
	}
}

func nfsServe(c *cli.Context) error {
	setup(c, 2)
	metaUrl := c.Args().Get(0)
	listenAddr := c.Args().Get(1)
	flushDelay := optionalDuration(c.String("write-flush-delay"))

	var bfs *jfsBilly
	jfs, blob := nfsInitForSvc(c, c.String("mountpoint"), metaUrl, listenAddr)
	bfs = newJfsBilly(jfs, flushDelay)
	var served billy.Filesystem = bfs
	var lf *localFirst
	if dir := c.String("local-first"); dir != "" {
		lfLogf = logger.Infof
		var err error
		if lf, err = newLocalFirst(bfs, dir, c.String("device-name")); err != nil {
			logger.Fatalf("local-first: %s", err)
		}
		lf.start()
		served = lf
		logger.Infof("Local-first: changes kept in %s and uploaded in the background", dir)
	}

	// Unlike initForSvc, flush buffered writes before the process exits.
	signal.Ignore(syscall.SIGPIPE)
	signals := make(chan os.Signal, 1)
	signal.Notify(signals, syscall.SIGTERM, syscall.SIGINT, syscall.SIGHUP)
	go func() {
		sig := <-signals
		logger.Infof("Received signal %s, flushing and exiting...", sig.String())
		if lf != nil {
			lf.close()
		}
		bfs.flushAll()
		if err := jfs.Meta().CloseSession(); err != nil {
			logger.Errorf("close session: %s", err)
		}
		object.Shutdown(blob)
		os.Exit(0)
	}()

	listener, err := net.Listen("tcp", listenAddr)
	if err != nil {
		logger.Fatalf("listen on %s: %s", listenAddr, err)
	}
	handler := nfshelper.NewCachingHandler(nfshelper.NewNullAuthHandler(served), c.Int("handle-limit"))
	logger.Infof("NFS server listening on %s", listener.Addr())
	err = nfs.Serve(listener, handler)
	bfs.flushAll()
	_ = jfs.Meta().CloseSession()
	return err
}

// nfsInitForSvc is initForSvc from cmd/gateway.go (JuiceFS 1.4.2) without
// its signal handler, which exits before buffered writes are flushed.
func nfsInitForSvc(c *cli.Context, mp, metaUrl, listenAddr string) (*fs.FileSystem, object.ObjectStorage) {
	removePassword(metaUrl)
	metaConf := getMetaConf(c, mp, c.Bool("read-only"))
	metaCli := meta.NewClient(metaUrl, metaConf)
	if c.Bool("background") {
		if err := makeDaemonForSvc(c, metaCli, metaUrl, listenAddr); err != nil {
			logger.Fatalf("make daemon: %s", err)
		}
	}
	format, err := metaCli.Load(true)
	if err != nil {
		logger.Fatalf("load setting: %s", err)
	}
	if st := metaCli.Chroot(meta.Background(), metaConf.Subdir); st != 0 {
		logger.Fatalf("Chroot to %q: %s", metaConf.Subdir, st)
	}
	registerer, registry := wrapRegister(c, "nfs", format.Name)
	blob, err := NewReloadableStorage(format, metaCli, updateFormat(c))
	if err != nil {
		logger.Fatalf("object storage: %s", err)
	}
	logger.Infof("Data use %s", blob)
	chunkConf := getChunkConf(c, format)
	store := chunk.NewCachedStore(blob, *chunkConf, registerer)
	registerMetaMsg(metaCli, store, chunkConf)
	if err := metaCli.NewSession(true); err != nil {
		logger.Fatalf("new session: %s", err)
	}
	metaCli.OnReload(func(fmt *meta.Format) {
		updateFormat(c)(fmt)
		store.UpdateLimit(fmt.UploadLimit, fmt.DownloadLimit)
	})
	vfsConf := getVfsConf(c, metaConf, format, chunkConf)
	vfsConf.AccessLog = c.String("access-log")
	vfsConf.AttrTimeout = utils.Duration(c.String("attr-cache"))
	vfsConf.EntryTimeout = utils.Duration(c.String("entry-cache"))
	vfsConf.DirEntryTimeout = utils.Duration(c.String("dir-entry-cache"))
	vfsConf.Mountpoint = mp
	initBackgroundTasks(c, vfsConf, metaConf, metaCli, blob, registerer, registry)
	jfs, err := fs.NewFileSystem(vfsConf, metaCli, store, registry)
	if err != nil {
		logger.Fatalf("Initialize failed: %s", err)
	}
	jfs.InitMetrics(registerer)
	return jfs, blob
}

func optionalDuration(s string) time.Duration {
	if s == "" || s == "0" {
		return 0
	}
	d, err := time.ParseDuration(s)
	if err != nil {
		logger.Fatalf("invalid duration %q: %s", s, err)
	}
	return d
}
