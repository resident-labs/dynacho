package main

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"sync"
	"sync/atomic"
	"time"

	"github.com/actions/scaleset"
	"github.com/actions/scaleset/listener"
)

const defaultRunnerGroup = 1

var errNoGitHubCredential = errors.New("no GitHub credential")

type ScaleFunc func(ctx context.Context, assigned int) int

type Backend interface {
	Listen(ctx context.Context, token, repo, set string, scale ScaleFunc) error
	JIT(ctx context.Context, token, repo, set, name string) (int64, string, error)
	Delete(ctx context.Context, token, repo, set string) error
}

type command struct {
	Op       string `json:"op"`
	Token    string `json:"token,omitempty"`
	ID       string `json:"id,omitempty"`
	ReqID    string `json:"req_id,omitempty"`
	Repo     string `json:"repo,omitempty"`
	Set      string `json:"set,omitempty"`
	Name     string `json:"name,omitempty"`
	Capacity int    `json:"capacity,omitempty"`
}

type event struct {
	Op       string `json:"op"`
	ReqID    string `json:"req_id,omitempty"`
	ID       string `json:"id,omitempty"`
	Assigned int    `json:"assigned,omitempty"`
	RunnerID int64  `json:"runner_id,omitempty"`
	Config   string `json:"config,omitempty"`
	Error    string `json:"error,omitempty"`
}

type helper struct {
	backend Backend
	writeMu sync.Mutex
	out     io.Writer

	mu        sync.Mutex
	token     string
	listeners map[string]context.CancelFunc
	pending   map[string]chan int
	seq       atomic.Uint64
}

func newHelper(backend Backend, out io.Writer) *helper {
	return &helper{
		backend:   backend,
		out:       out,
		listeners: make(map[string]context.CancelFunc),
		pending:   make(map[string]chan int),
	}
}

func (h *helper) emit(ev event) {
	data, err := json.Marshal(ev)
	if err != nil {
		return
	}
	h.writeMu.Lock()
	defer h.writeMu.Unlock()
	_, _ = h.out.Write(append(data, '\n'))
}

func (h *helper) getToken() string {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.token
}

func (h *helper) serve(ctx context.Context, in io.Reader) error {
	scanner := bufio.NewScanner(in)
	scanner.Buffer(make([]byte, 0, 64<<10), 1<<20)
	var wg sync.WaitGroup
	defer func() {
		h.stopAll()
		wg.Wait()
	}()
	for scanner.Scan() {
		line := scanner.Bytes()
		if len(line) == 0 {
			continue
		}
		var cmd command
		if err := json.Unmarshal(line, &cmd); err != nil {
			continue
		}
		h.dispatch(ctx, cmd, &wg)
	}
	return scanner.Err()
}

func (h *helper) stopAll() {
	h.mu.Lock()
	defer h.mu.Unlock()
	for id, cancel := range h.listeners {
		cancel()
		delete(h.listeners, id)
	}
}

func (h *helper) dispatch(ctx context.Context, cmd command, wg *sync.WaitGroup) {
	switch cmd.Op {
	case "init":
		h.mu.Lock()
		h.token = cmd.Token
		h.mu.Unlock()
	case "listen":
		h.startListen(ctx, cmd, wg)
	case "stop":
		h.mu.Lock()
		if cancel, ok := h.listeners[cmd.ID]; ok {
			cancel()
			delete(h.listeners, cmd.ID)
		}
		h.mu.Unlock()
	case "scale_reply":
		h.mu.Lock()
		if ch, ok := h.pending[cmd.ReqID]; ok {
			delete(h.pending, cmd.ReqID)
			select {
			case ch <- cmd.Capacity:
			default:
			}
		}
		h.mu.Unlock()
	case "jit":
		wg.Add(1)
		go func() {
			defer wg.Done()
			token := h.getToken()
			if token == "" {
				h.emit(event{Op: "jit_res", ReqID: cmd.ReqID, Error: errNoGitHubCredential.Error()})
				return
			}
			id, cfg, err := h.backend.JIT(ctx, token, cmd.Repo, cmd.Set, cmd.Name)
			ev := event{Op: "jit_res", ReqID: cmd.ReqID, RunnerID: id, Config: cfg}
			if err != nil {
				ev.Error = err.Error()
			}
			h.emit(ev)
		}()
	case "delete":
		wg.Add(1)
		go func() {
			defer wg.Done()
			token := h.getToken()
			if token == "" {
				h.emit(event{Op: "delete_res", ReqID: cmd.ReqID, Error: errNoGitHubCredential.Error()})
				return
			}
			err := h.backend.Delete(ctx, token, cmd.Repo, cmd.Set)
			ev := event{Op: "delete_res", ReqID: cmd.ReqID}
			if err != nil {
				ev.Error = err.Error()
			}
			h.emit(ev)
		}()
	}
}

func (h *helper) startListen(ctx context.Context, cmd command, wg *sync.WaitGroup) {
	token := h.getToken()
	if token == "" {
		h.emit(event{Op: "listener_exited", ID: cmd.ID, Error: errNoGitHubCredential.Error()})
		return
	}
	lctx, cancel := context.WithCancel(ctx)
	h.mu.Lock()
	if prev, ok := h.listeners[cmd.ID]; ok {
		prev()
	}
	h.listeners[cmd.ID] = cancel
	h.mu.Unlock()

	wg.Add(1)
	go func() {
		defer wg.Done()
		defer cancel()
		err := h.backend.Listen(lctx, token, cmd.Repo, cmd.Set, func(sctx context.Context, assigned int) int {
			return h.askScale(sctx, cmd.ID, assigned)
		})
		h.mu.Lock()
		delete(h.listeners, cmd.ID)
		h.mu.Unlock()
		ev := event{Op: "listener_exited", ID: cmd.ID}
		if err != nil && !errors.Is(err, context.Canceled) {
			ev.Error = err.Error()
		}
		h.emit(ev)
	}()
}

func (h *helper) askScale(ctx context.Context, id string, assigned int) int {
	reqID := fmt.Sprintf("s-%d", h.seq.Add(1))
	ch := make(chan int, 1)
	h.mu.Lock()
	h.pending[reqID] = ch
	h.mu.Unlock()
	h.emit(event{Op: "scale_req", ReqID: reqID, ID: id, Assigned: assigned})
	select {
	case cap := <-ch:
		return cap
	case <-ctx.Done():
		h.mu.Lock()
		delete(h.pending, reqID)
		h.mu.Unlock()
		return 0
	}
}

type realBackend struct {
	mu   sync.Mutex
	sets map[string]*openedSet
}

type openedSet struct {
	client *scaleset.Client
	id     int
	token  string
}

func (b *realBackend) open(ctx context.Context, token, repo, name string) (*openedSet, error) {
	if token == "" {
		return nil, errNoGitHubCredential
	}
	key := repo + " " + name
	b.mu.Lock()
	defer b.mu.Unlock()
	if found := b.sets[key]; found != nil {
		if found.token == token {
			return found, nil
		}
		delete(b.sets, key)
	}
	client, err := scaleset.NewClientWithPersonalAccessToken(scaleset.NewClientWithPersonalAccessTokenConfig{
		GitHubConfigURL:     "https://github.com/" + repo,
		PersonalAccessToken: token,
		SystemInfo:          scaleset.SystemInfo{System: "dyna"},
	})
	if err != nil {
		return nil, err
	}
	found, err := client.GetRunnerScaleSet(ctx, defaultRunnerGroup, name)
	if err != nil {
		return nil, err
	}
	if found == nil {
		found, err = client.CreateRunnerScaleSet(ctx, &scaleset.RunnerScaleSet{
			Name:          name,
			RunnerGroupID: defaultRunnerGroup,
			Labels:        []scaleset.Label{{Name: name}},
		})
		if err != nil {
			return nil, err
		}
	}
	opened := &openedSet{client: client, id: found.ID, token: token}
	if b.sets == nil {
		b.sets = make(map[string]*openedSet)
	}
	b.sets[key] = opened
	return opened, nil
}

func (b *realBackend) forget(repo, name string) {
	b.mu.Lock()
	defer b.mu.Unlock()
	delete(b.sets, repo+" "+name)
}

type scaler struct {
	listener *listener.Listener
	scale    ScaleFunc
}

func (scaler) HandleJobStarted(context.Context, *scaleset.JobStarted) error     { return nil }
func (scaler) HandleJobCompleted(context.Context, *scaleset.JobCompleted) error { return nil }

func (s scaler) HandleDesiredRunnerCount(ctx context.Context, count int) (int, error) {
	capacity := s.scale(ctx, count)
	s.listener.SetMaxRunners(capacity)
	return capacity, nil
}

func closeMessageSession(ctx context.Context, session interface{ Close(context.Context) error }) {
	closeCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
	defer cancel()
	_ = session.Close(closeCtx)
}

func (b *realBackend) Listen(ctx context.Context, token, repo, name string, scale ScaleFunc) error {
	opened, err := b.open(ctx, token, repo, name)
	if err != nil {
		return err
	}
	owner, err := os.Hostname()
	if err != nil {
		return err
	}
	session, err := opened.client.MessageSessionClient(ctx, opened.id, owner)
	if err != nil {
		b.forget(repo, name)
		return err
	}
	defer closeMessageSession(ctx, session)
	poll, err := listener.New(session, listener.Config{ScaleSetID: opened.id})
	if err != nil {
		return err
	}
	if err := poll.Run(ctx, scaler{poll, scale}); !errors.Is(err, context.Canceled) {
		b.forget(repo, name)
		return err
	}
	return nil
}

func (b *realBackend) JIT(ctx context.Context, token, repo, setName, name string) (int64, string, error) {
	opened, err := b.open(ctx, token, repo, setName)
	if err != nil {
		return 0, "", err
	}
	cfg, err := opened.client.GenerateJitRunnerConfig(ctx, &scaleset.RunnerScaleSetJitRunnerSetting{
		Name:       name,
		WorkFolder: "/home/runner/work",
	}, opened.id)
	if err != nil {
		return 0, "", err
	}
	if cfg == nil || cfg.Runner == nil || cfg.EncodedJITConfig == "" {
		return 0, "", fmt.Errorf("GitHub returned an invalid JIT config for %s", name)
	}
	return int64(cfg.Runner.ID), cfg.EncodedJITConfig, nil
}

func (b *realBackend) Delete(ctx context.Context, token, repo, name string) error {
	opened, err := b.open(ctx, token, repo, name)
	if err != nil {
		return err
	}
	b.forget(repo, name)
	return opened.client.DeleteRunnerScaleSet(ctx, opened.id)
}

func main() {
	h := newHelper(&realBackend{}, os.Stdout)
	if err := h.serve(context.Background(), os.Stdin); err != nil {
		fmt.Fprintf(os.Stderr, "scaleset-helper: %v\n", err)
		os.Exit(1)
	}
}
