package main

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"testing"
	"time"
)

type fakeBackend struct {
	gotCapacity chan int
	deleted     chan string
}

func (f *fakeBackend) Listen(ctx context.Context, _, _, _ string, scale ScaleFunc) error {
	cap := scale(ctx, 2)
	f.gotCapacity <- cap
	<-ctx.Done()
	return context.Canceled
}

func (f *fakeBackend) JIT(_ context.Context, _, _, _, name string) (int64, string, error) {
	return 99, "jit-" + name, nil
}

func (f *fakeBackend) Delete(_ context.Context, _, repo, set string) error {
	f.deleted <- repo + " " + set
	return nil
}

func TestMissingCredentialRefused(t *testing.T) {
	inR, inW := io.Pipe()
	outR, outW := io.Pipe()
	h := newHelper(&fakeBackend{}, outW)
	done := make(chan error, 1)
	go func() {
		done <- h.serve(context.Background(), inR)
		_ = outW.Close()
	}()
	enc := json.NewEncoder(inW)
	dec := json.NewDecoder(bufio.NewReader(outR))

	for _, cmd := range []command{
		{Op: "listen", ID: "l1", Repo: "o/r", Set: "dyna-small"},
		{Op: "jit", ReqID: "r1", Repo: "o/r", Set: "dyna-small", Name: "run1"},
		{Op: "delete", ReqID: "r2", Repo: "o/r", Set: "dyna-small"},
	} {
		if err := enc.Encode(cmd); err != nil {
			t.Fatal(err)
		}
		var ev event
		if err := dec.Decode(&ev); err != nil {
			t.Fatal(err)
		}
		if ev.Error != errNoGitHubCredential.Error() {
			t.Fatalf("cmd %s: got error %q, want %q", cmd.Op, ev.Error, errNoGitHubCredential.Error())
		}
	}
	_ = inW.Close()
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}

func TestNDJSONRoundTripWithFakeBackend(t *testing.T) {
	inR, inW := io.Pipe()
	outR, outW := io.Pipe()
	fb := &fakeBackend{
		gotCapacity: make(chan int, 1),
		deleted:     make(chan string, 1),
	}
	h := newHelper(fb, outW)
	done := make(chan error, 1)
	go func() {
		done <- h.serve(context.Background(), inR)
		_ = outW.Close()
	}()
	enc := json.NewEncoder(inW)
	dec := json.NewDecoder(bufio.NewReader(outR))

	_ = enc.Encode(command{Op: "init", Token: "secret-tok"})
	_ = enc.Encode(command{Op: "listen", ID: "l1", Repo: "o/r", Set: "dyna-large"})

	var scaleReq event
	if err := dec.Decode(&scaleReq); err != nil {
		t.Fatal(err)
	}
	if scaleReq.Op != "scale_req" || scaleReq.ID != "l1" || scaleReq.Assigned != 2 {
		t.Fatalf("unexpected scale_req: %+v", scaleReq)
	}
	_ = enc.Encode(command{Op: "scale_reply", ReqID: scaleReq.ReqID, Capacity: 4})
	if cap := <-fb.gotCapacity; cap != 4 {
		t.Fatalf("got capacity %d, want 4", cap)
	}

	_ = enc.Encode(command{Op: "jit", ReqID: "j1", Repo: "o/r", Set: "dyna-large", Name: "r1"})
	var jitRes event
	if err := dec.Decode(&jitRes); err != nil {
		t.Fatal(err)
	}
	if jitRes.Op != "jit_res" || jitRes.RunnerID != 99 || jitRes.Config != "jit-r1" || jitRes.Error != "" {
		t.Fatalf("unexpected jit_res: %+v", jitRes)
	}

	_ = enc.Encode(command{Op: "stop", ID: "l1"})
	var exited event
	if err := dec.Decode(&exited); err != nil {
		t.Fatal(err)
	}
	if exited.Op != "listener_exited" || exited.ID != "l1" || exited.Error != "" {
		t.Fatalf("unexpected listener_exited: %+v", exited)
	}

	_ = enc.Encode(command{Op: "delete", ReqID: "d1", Repo: "o/r", Set: "dyna-large"})
	var delRes event
	if err := dec.Decode(&delRes); err != nil {
		t.Fatal(err)
	}
	if delRes.Op != "delete_res" || delRes.Error != "" {
		t.Fatalf("unexpected delete_res: %+v", delRes)
	}
	if got := <-fb.deleted; got != "o/r dyna-large" {
		t.Fatalf("deleted %q", got)
	}

	_ = inW.Close()
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}

type testClosingSession struct {
	closeFn func(context.Context) error
}

func (s testClosingSession) Close(ctx context.Context) error { return s.closeFn(ctx) }

func TestCloseMessageSessionUsesFiveSecondDeadlineAfterCancel(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	called := false
	closeMessageSession(ctx, testClosingSession{closeFn: func(closeCtx context.Context) error {
		called = true
		if closeCtx.Err() != nil {
			t.Fatalf("expected non-cancelled context, got %v", closeCtx.Err())
		}
		deadline, ok := closeCtx.Deadline()
		if !ok {
			t.Fatal("expected deadline on close context")
		}
		rem := time.Until(deadline)
		if rem <= 3*time.Second || rem > 5*time.Second {
			t.Fatalf("unexpected deadline remaining: %v", rem)
		}
		return nil
	}})
	if !called {
		t.Fatal("Close was not called")
	}
}
