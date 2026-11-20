// Added to go-nfs by LintDrive's nfs/build.sh.
//
// go-nfs answers the requests on a connection one at a time, and macOS sends
// all of a mount's requests over one connection. With metadata in a remote
// database each request waits for at least one network round trip, so one
// slow request (a COMMIT waiting for an upload) held up every other file
// operation on the mount. serveConcurrent reads each request in full and
// handles up to maxInFlight at once, like an in-kernel NFS server's threads.
// Replies carry the request's xid, so they may go out in any order.

package nfs

import (
	"bufio"
	"bytes"
	"context"
	"io"
	"sync"
)

const maxInFlight = 64

func (c *conn) serveConcurrent(ctx context.Context) {
	connCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	c.writeSerializer = make(chan []byte, 1)
	go c.serializeWrites(connCtx)

	var inFlight sync.WaitGroup
	defer inFlight.Wait()
	slots := make(chan struct{}, maxInFlight)
	var closeOnce sync.Once
	fail := func() { closeOnce.Do(func() { c.Close(); cancel() }) }

	bio := bufio.NewReader(c.Conn)
	for {
		w, err := c.readRequestHeader(connCtx, bio)
		if err != nil {
			if err == io.EOF {
				fail()
			}
			return
		}
		body, ok := w.req.Body.(*io.LimitedReader)
		if !ok {
			fail()
			return
		}
		buf := make([]byte, body.N)
		if _, err := io.ReadFull(body, buf); err != nil {
			fail()
			return
		}
		w.req.Body = &io.LimitedReader{R: bytes.NewReader(buf), N: int64(len(buf))}

		select {
		case slots <- struct{}{}:
		case <-connCtx.Done():
			return
		}
		inFlight.Add(1)
		go func(w *response) {
			defer func() { <-slots; inFlight.Done() }()
			Log.Tracef("request: %v", w.req)
			err := c.handle(connCtx, w)
			respErr := w.finish(connCtx)
			if err != nil {
				Log.Errorf("error handling req: %v", err)
				fail()
			} else if respErr != nil {
				Log.Errorf("error sending response: %v", respErr)
				fail()
			}
		}(w)
	}
}
