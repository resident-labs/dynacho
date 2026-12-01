use crate::manifest::{MOUNT_UNIT_PREFIX, SERVER_UNIT_PREFIX};

pub(crate) const SHARE_NEEDS: &str = concat!(
    "[ -c /dev/fuse ] || { echo \"/dev/fuse is missing\"; exit 1; }\n",
    "command -v fusermount3 >/dev/null || { echo \"fusermount3 is missing: install fuse3\"; exit 1; }\n",
    "[ \"$EUID\" = 0 ] || [ -u \"$(command -v fusermount3)\" ] || { echo \"fusermount3 is not setuid, so FUSE mounts fail with Operation not permitted\"; exit 2; }\n",
    "grep -Eq '^[[:space:]]*user_allow_other' /etc/fuse.conf 2>/dev/null || { echo \"user_allow_other is not set in /etc/fuse.conf\"; exit 1; }\n",
);

pub(crate) const PODMAN_SEES_SCRIPT: &str = concat!(
    "command -v podman >/dev/null || exit 0\n",
    "sees() {\n",
    "  want=$(mountpoint -d -- \"$1\" 2>/dev/null) && [ -n \"$want\" ] && [ \"$(podman unshare mountpoint -d -- \"$1\" 2>/dev/null)\" = \"$want\" ]\n",
    "}\n",
    "sees \"$1\" && exit 0\n",
    "mkdir -p -- \"$2\" && exec 9>\"$2/podman-namespace.lock\" && flock 9 || exit 1\n",
    "sees \"$1\" && exit 0\n",
    "running=$(podman ps -q) || { echo \"podman ps failed\"; exit 1; }\n",
    "if [ -n \"$running\" ]; then\n",
    "  echo \"Podman's namespace is older than the mount and cannot see it; it is renewed once no container runs on this host\"\n",
    "  exit 1\n",
    "fi\n",
    "if ! out=$(podman system migrate 2>&1); then\n",
    "  echo \"podman system migrate failed\"\n",
    "  printf '%s\\n' \"$out\" | tail -n 3\n",
    "  exit 1\n",
    "fi\n",
    "sees \"$1\" && exit 0\n",
    "echo \"Podman cannot see the mount even in a new namespace\"\n",
    "exit 1\n",
);

pub(crate) const MOUNT_FOLDER_SCRIPT: &str = "if [ -n \"$2\" ] && ! mountpoint -q -- \"$2\" 2>/dev/null; then exit 253; fi; if [ ! -e \"$1\" ]; then mkdir -p -m 0700 -- \"$1\"; fi";

pub(crate) const REMOTE_HEALTH_SCRIPT: &str = concat!(
    "[ -S \"$1\" ] || { echo \"remote socket missing\"; exit 11; }\n",
    "mountpoint -q -- \"$2\" 2>/dev/null || { echo \"mount is down\"; exit 12; }\n",
);

pub(crate) fn server_unit(instance_id: &str) -> String {
    format!("{SERVER_UNIT_PREFIX}{instance_id}.service")
}

pub(crate) fn mount_unit(instance_id: &str) -> String {
    format!("{MOUNT_UNIT_PREFIX}{instance_id}.service")
}

pub(crate) fn share_server_script(instance_id: &str) -> String {
    let unit = server_unit(instance_id);
    format!(
        "systemctl --user -q is-active {unit} && exit 0\n\
         systemd-run --user --quiet --collect --unit={unit} -- \"$1\" serve --rooms \"$2\" --listen \"$3\"\n"
    )
}

pub(crate) fn share_script(instance_id: &str) -> String {
    let unit = mount_unit(instance_id);
    format!(
        "{SHARE_NEEDS}up() {{ mountpoint -q -- \"$1\" 2>/dev/null; }}\n\
         if ! up \"$1\"; then\n\
           if ! systemctl --user -q is-active {unit}; then\n\
             fusermount3 -uz -- \"$1\" 2>/dev/null\n\
             mkdir -p -- \"$1\" \"$2\" || exit 1\n\
             systemd-run --user --quiet --collect --unit={unit} -- \"$3\" mount --server \"$4\" --dir \"$1\" --cache \"$2\" || exit 1\n\
           fi\n\
           for _ in {{1..100}}; do up \"$1\" && break; sleep 0.1; done\n\
           if ! up \"$1\"; then\n\
             echo \"the mount did not come up\"\n\
             journalctl --user -u {unit} -n 5 -o cat --no-pager 2>/dev/null\n\
             exit 1\n\
           fi\n\
         fi\n\
         {PODMAN_SEES_SCRIPT}"
    )
}

pub(crate) fn server_active_command(instance_id: &str) -> String {
    format!("systemctl --user -q is-active {}", server_unit(instance_id))
}

pub(crate) fn stop_server_command(instance_id: &str, socket: &str) -> String {
    let unit = server_unit(instance_id);
    format!(
        "systemctl --user stop {unit} 2>/dev/null || true; \
         systemctl --user reset-failed {unit} 2>/dev/null || true; \
         rm -f -- {} 2>/dev/null || true",
        shell_quote(socket),
    )
}

pub(crate) fn unmount_script(instance_id: &str) -> String {
    let unit = mount_unit(instance_id);
    format!(
        "systemctl --user stop {unit} 2>/dev/null || true\n\
         systemctl --user reset-failed {unit} 2>/dev/null || true\n\
         fusermount3 -uz -- \"$1\" 2>/dev/null || true\n\
         rm -f -- \"$2\" 2>/dev/null || true\n"
    )
}

pub(crate) fn share_server_command(
    instance_id: &str,
    binary: &str,
    rooms: &str,
    socket: &str,
) -> String {
    let script = share_server_script(instance_id);
    format!(
        "bash -c {} dynacho-share-server {} {} {}",
        shell_quote(&script),
        shell_quote(binary),
        shell_quote(rooms),
        shell_quote(socket),
    )
}

pub(crate) fn local_mkdir_command(path: &str) -> String {
    format!("mkdir -p -m 0700 -- {}", shell_quote(path))
}

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
