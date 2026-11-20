// Copied into JuiceFS's cmd package by nfs/build.sh, which also registers
// cmdNFS() beside cmdWebDav().

package cmd

import (
	"net"
	"path"
	"time"

	nfs "github.com/willscott/go-nfs"
	nfshelper "github.com/willscott/go-nfs/helpers"
	"github.com/urfave/cli/v2"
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
			Name:  "read-handle-ttl",
			Value: "1s",
			Usage: "how long to reuse an open read-only handle between NFS READ calls (0 to disable)",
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
		Flags: expandFlags(selfFlags, clientFlags(0), shareInfoFlags()),
	}
}

func nfsServe(c *cli.Context) error {
	setup(c, 2)
	metaUrl := c.Args().Get(0)
	listenAddr := c.Args().Get(1)
	_, jfs := initForSvc(c, c.String("mountpoint"), "nfs", metaUrl, listenAddr)
	listener, err := net.Listen("tcp", listenAddr)
	if err != nil {
		logger.Fatalf("listen on %s: %s", listenAddr, err)
	}
	ttl := time.Duration(0)
	if s := c.String("read-handle-ttl"); s != "" && s != "0" {
		ttl = parseDuration(s)
	}
	bfs := newJfsBilly(jfs, ttl)
	handler := nfshelper.NewCachingHandler(nfshelper.NewNullAuthHandler(bfs), c.Int("handle-limit"))
	logger.Infof("NFS server listening on %s", listener.Addr())
	err = nfs.Serve(listener, handler)
	_ = jfs.Meta().CloseSession()
	return err
}

func parseDuration(s string) time.Duration {
	d, err := time.ParseDuration(s)
	if err != nil {
		logger.Fatalf("invalid duration %q: %s", s, err)
	}
	return d
}
