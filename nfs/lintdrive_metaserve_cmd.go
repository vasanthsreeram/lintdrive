// Copied into JuiceFS's cmd package by nfs/build.sh, which also registers
// cmdMetaServe() beside cmdWebDav(). See nfs/meta_rpc.go.

package cmd

import (
	"net"
	"os"
	"os/signal"
	"syscall"

	"github.com/juicedata/juicefs/pkg/chunk"
	"github.com/juicedata/juicefs/pkg/meta"
	"github.com/juicedata/juicefs/pkg/object"
	"github.com/urfave/cli/v2"
)

func cmdMetaServe() *cli.Command {
	return &cli.Command{
		Name:      "meta-serve",
		Action:    metaServe,
		Category:  "SERVICE",
		Usage:     "Serve a volume's SQL metadata to ldrpc:// clients, one request per operation",
		ArgsUsage: "META-URL ADDRESS",
		Description: `
Runs next to the metadata database. Clients use ldrpc://ADDRESS as their
META-URL; each metadata operation is one request, and its transaction runs
here against the database. The server also deletes the data of removed files
and runs the volume's background jobs, so it needs the object store too.

There is no authentication: listen on 127.0.0.1 and reach it over an
authenticated tunnel.

Example:
$ juicefs meta-serve "postgres://localhost/jfs?host=/run/postgresql" 127.0.0.1:17460
$ juicefs nfs ldrpc://127.0.0.1:17460 127.0.0.1:19003 --no-bgjob`,
		Flags: expandFlags(clientFlags(0), shareInfoFlags()),
	}
}

func metaServe(c *cli.Context) error {
	setup(c, 2)
	metaUrl := c.Args().Get(0)
	listenAddr := c.Args().Get(1)
	removePassword(metaUrl)
	metaConf := getMetaConf(c, "meta-serve", false)
	metaCli := meta.NewClient(metaUrl, metaConf)
	format, err := metaCli.Load(true)
	if err != nil {
		logger.Fatalf("load setting: %s", err)
	}
	registerer, _ := wrapRegister(c, "meta-serve", format.Name)
	blob, err := NewReloadableStorage(format, metaCli, updateFormat(c))
	if err != nil {
		logger.Fatalf("object storage: %s", err)
	}
	chunkConf := getChunkConf(c, format)
	store := chunk.NewCachedStore(blob, *chunkConf, registerer)
	registerMetaMsg(metaCli, store, chunkConf)
	if err := metaCli.NewSession(true); err != nil {
		logger.Fatalf("new session: %s", err)
	}

	signals := make(chan os.Signal, 1)
	signal.Notify(signals, syscall.SIGTERM, syscall.SIGINT, syscall.SIGHUP)
	go func() {
		sig := <-signals
		logger.Infof("Received signal %s, exiting...", sig.String())
		_ = metaCli.CloseSession()
		object.Shutdown(blob)
		os.Exit(0)
	}()

	listener, err := net.Listen("tcp", listenAddr)
	if err != nil {
		logger.Fatalf("listen on %s: %s", listenAddr, err)
	}
	logger.Infof("Metadata server listening on %s", listener.Addr())
	return meta.ServeRPC(metaCli, listener)
}
