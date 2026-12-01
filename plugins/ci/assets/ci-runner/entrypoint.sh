#!/bin/bash
set -euo pipefail

bash -n "$ACTIONS_RUNNER_HOOK_JOB_STARTED"

socat TCP-LISTEN:3128,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/run/dyna-egress/egress.sock &
socat TCP-LISTEN:3129,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/run/dyna-build-cache/cache.sock &

root=$HOME/actions-runner
mkdir "$root"
cp -a /opt/actions-runner/bin /opt/actions-runner/*.sh /opt/actions-runner/*.template "$root"/
ln -s /opt/actions-runner/externals "$root/externals"
cd "$root"

exec timeout --kill-after=30s 6h ./run.sh
