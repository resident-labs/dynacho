package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/signal"
	"syscall"
)

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := run(ctx, os.Args[1:], os.Stderr); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func run(ctx context.Context, args []string, stderr io.Writer) error {
	if len(args) == 0 {
		return errors.New("usage: dynacho-sharefs <serve|mount> [flags]")
	}
	switch args[0] {
	case "serve":
		return runServe(ctx, args[1:], stderr)
	case "mount":
		return runMount(ctx, args[1:], stderr)
	default:
		return fmt.Errorf("unknown subcommand %q (expected serve or mount)", args[0])
	}
}

func runServe(ctx context.Context, args []string, stderr io.Writer) error {
	fs := flag.NewFlagSet("serve", flag.ContinueOnError)
	fs.SetOutput(stderr)
	rooms := fs.String("rooms", "", "root directory containing shared folders")
	listen := fs.String("listen", "", "Unix socket path to listen on")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if *rooms == "" || *listen == "" {
		return errors.New("serve requires --rooms and --listen")
	}
	return Serve(ctx, *rooms, *listen)
}

func runMount(ctx context.Context, args []string, stderr io.Writer) error {
	fs := flag.NewFlagSet("mount", flag.ContinueOnError)
	fs.SetOutput(stderr)
	server := fs.String("server", "", "Unix socket path of the WebDAV server")
	dir := fs.String("dir", "", "directory to mount onto")
	cache := fs.String("cache", "", "VFS cache directory")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if *server == "" || *dir == "" || *cache == "" {
		return errors.New("mount requires --server, --dir, and --cache")
	}
	return Mount(ctx, *server, *dir, *cache)
}
