// Copied into JuiceFS's cmd package by nfs/build.sh, which also registers
// cmdMetaServe() beside cmdWebDav(). See nfs/meta_rpc.go.

package cmd

import (
	"crypto/tls"
	"net"
	"os"
	"os/signal"
	"syscall"
	"time"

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

Every connection is TLS and must sign in with a LintDrive device session
token (from lintdrive-connect, in LINTDRIVE_SESSION_TOKEN on the client). The
server asks the portal (--portal) whose token it is and accepts only tokens of
the account that owns this volume (--account). It asks again every
--auth-recheck for each open connection and closes it once the token is
revoked or expired.

Example:
$ juicefs meta-serve --tls-cert cert.pem --tls-key key.pem --account operator \
    "postgres://localhost/jfs?host=/run/postgresql" 0.0.0.0:17460
$ LINTDRIVE_SESSION_TOKEN=... juicefs nfs ldrpc://meta.example:17460 127.0.0.1:19003 --no-bgjob`,
		Flags: expandFlags(clientFlags(0), shareInfoFlags(), []cli.Flag{
			&cli.StringFlag{Name: "tls-cert", Usage: "TLS certificate (PEM) the server presents"},
			&cli.StringFlag{Name: "tls-key", Usage: "private key (PEM) of --tls-cert"},
			&cli.StringFlag{Name: "portal", Value: "http://127.0.0.1:8787", Usage: "LintDrive portal that checks device tokens"},
			&cli.StringFlag{Name: "account", Usage: "portal account that owns this volume (\"operator\" for the operator's devices)"},
			&cli.DurationFlag{Name: "auth-recheck", Value: 15 * time.Second, Usage: "how often each connection's token is checked again"},
		}),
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

	if c.String("tls-cert") == "" || c.String("tls-key") == "" || c.String("account") == "" {
		logger.Fatalf("meta-serve needs --tls-cert, --tls-key and --account: it never serves without TLS and sign-in")
	}
	cert, err := tls.LoadX509KeyPair(c.String("tls-cert"), c.String("tls-key"))
	if err != nil {
		logger.Fatalf("TLS certificate: %s", err)
	}
	recheck := c.Duration("auth-recheck")
	auth := &meta.RPCAuth{
		TLS:     &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13},
		Verify:  meta.NewPortalVerifier(c.String("portal"), recheck),
		Account: c.String("account"),
		Recheck: recheck,
	}
	listener, err := net.Listen("tcp", listenAddr)
	if err != nil {
		logger.Fatalf("listen on %s: %s", listenAddr, err)
	}
	logger.Infof("Metadata server listening on %s (TLS, device sign-in for account %q)", listener.Addr(), auth.Account)
	return meta.ServeRPC(metaCli, listener, auth)
}
