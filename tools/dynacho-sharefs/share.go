package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"time"

	_ "github.com/rclone/rclone/backend/local"
	"github.com/rclone/rclone/backend/webdav"
	_ "github.com/rclone/rclone/cmd/mount2"
	"github.com/rclone/rclone/cmd/mountlib"
	_ "github.com/rclone/rclone/cmd/serve/webdav"
	"github.com/rclone/rclone/fs"
	"github.com/rclone/rclone/fs/config"
	"github.com/rclone/rclone/fs/config/configmap"
	"github.com/rclone/rclone/fs/filter"
	"github.com/rclone/rclone/fs/rc"
	"github.com/rclone/rclone/vfs/vfscommon"
	"github.com/spf13/pflag"
)

const (
	dirCacheTime  = 5 * time.Second
	attrTimeout   = time.Second
	writeBack     = 2 * time.Second
	cacheMaxSize  = 10 * fs.Gibi
	serveDirCache = time.Second
	filePerms     = 0o777
)

func init() {
	pflag.CommandLine = pflag.NewFlagSet("dynacho-sharefs", pflag.ContinueOnError)
}

func sharedOnly(ctx context.Context) (context.Context, error) {
	only, err := filter.NewFilter(nil)
	if err != nil {
		return nil, err
	}
	if err := only.Add(true, "/*/shared/**"); err != nil {
		return nil, err
	}
	if err := only.Add(false, "/**"); err != nil {
		return nil, err
	}
	return filter.ReplaceConfig(ctx, only), nil
}

// Serve serves each shared folder under root on a Unix socket until ctx ends.
// Symlinks are skipped so they cannot escape root.
func Serve(ctx context.Context, root, socket string) error {
	if err := os.Remove(socket); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	if err := os.MkdirAll(root, 0o700); err != nil {
		return err
	}
	ctx, err := sharedOnly(ctx)
	if err != nil {
		return err
	}
	_, err = rc.Calls.Get("serve/start").Fn(ctx, rc.Params{
		"type":           "webdav",
		"fs":             ":local,skip_links:" + root,
		"addr":           "unix://" + socket,
		"dir_cache_time": serveDirCache.String(),
	})
	if err != nil {
		return err
	}
	<-ctx.Done()
	return nil
}

// Mount mounts the server behind socket at dir and returns when unmounted.
// Requests wait briefly across server restarts via the local relay socket.
func Mount(ctx context.Context, socket, dir, cache string) error {
	if err := config.SetCacheDir(cache); err != nil {
		return err
	}
	local := filepath.Join(cache, "relay.sock")
	if err := relay(ctx, local, socket, holdServer); err != nil {
		return err
	}
	remote, err := webdav.NewFs(ctx, "share", "", configmap.Simple{
		"url":         "http://localhost",
		"vendor":      "rclone",
		"unix_socket": local,
	})
	if err != nil {
		return err
	}
	method, mount := mountlib.ResolveMountMethod("mount2")
	if mount == nil {
		return fmt.Errorf("no mount method %q", method)
	}
	options := mountlib.Opt
	options.AllowOther = true
	options.AttrTimeout = fs.Duration(attrTimeout)
	cached := vfscommon.Opt
	cached.CacheMode = vfscommon.CacheModeFull
	cached.CacheMaxSize = cacheMaxSize
	cached.DirCacheTime = fs.Duration(dirCacheTime)
	cached.WriteBack = fs.Duration(writeBack)
	cached.FilePerms = filePerms
	point := mountlib.NewMountPoint(mount, dir, remote, &options, &cached)
	if _, err := point.Mount(); err != nil {
		return err
	}
	return point.Wait()
}
