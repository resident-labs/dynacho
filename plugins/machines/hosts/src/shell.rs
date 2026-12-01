pub(crate) fn quote(arg: &str) -> String {
    let escaped = arg.replace('\'', "'\\''");
    format!("'{escaped}'")
}

pub(crate) fn join_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn ssh_command(target: &str, argv: &[String]) -> String {
    let remote = join_argv(argv);
    format!(
        "mkdir -p -m 700 \"${{XDG_RUNTIME_DIR:-/tmp}}/dyna-ssh-$(id -u)\" && ssh -o ControlMaster=auto -o ControlPersist=60s -o ControlPath=\"${{XDG_RUNTIME_DIR:-/tmp}}/dyna-ssh-$(id -u)/%C\" -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 {} -- {}",
        quote(target),
        quote(&remote)
    )
}

pub(crate) fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

pub(crate) fn probe_argv() -> Vec<String> {
    let script = concat!(
        "if [ -r /proc/meminfo ]; then ",
        "nproc; awk '/^MemTotal:|^MemAvailable:/ {print $1,$2}' /proc/meminfo; ",
        "elif command -v sysctl >/dev/null 2>&1; then ",
        "sysctl -n hw.ncpu; printf 'MemBytes: %s\\n' \"$(sysctl -n hw.memsize)\"; vm_stat 2>/dev/null; ",
        "fi"
    );
    vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()]
}

#[derive(Default)]
struct ProbeAcc {
    cpus: Option<u32>,
    mem_total_mb: Option<u64>,
    mem_avail_mb: Option<u64>,
    page_size: u64,
    vm_avail_pages: u64,
}

pub(crate) fn parse_probe_output(stdout: &str) -> Option<(u32, u64, u64)> {
    let mut acc = ProbeAcc {
        page_size: 4096,
        ..ProbeAcc::default()
    };
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        parse_probe_line(&mut acc, line);
    }
    let cpu_milli = acc.cpus?.saturating_mul(1000);
    let total = acc.mem_total_mb?;
    if cpu_milli == 0 || total == 0 {
        return None;
    }
    let vm_free_mb = (acc.vm_avail_pages > 0)
        .then(|| acc.vm_avail_pages.saturating_mul(acc.page_size) / (1024 * 1024));
    let free = acc.mem_avail_mb.or(vm_free_mb).unwrap_or(total).min(total);
    Some((cpu_milli, total, free))
}

fn parse_probe_line(acc: &mut ProbeAcc, line: &str) {
    if let Some(rest) = line.strip_prefix("MemTotal:") {
        acc.mem_total_mb = parse_kb_to_mb(rest);
    } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
        acc.mem_avail_mb = parse_kb_to_mb(rest);
    } else if let Some(rest) = line.strip_prefix("MemBytes:") {
        acc.mem_total_mb = parse_bytes_to_mb(rest);
    } else if let Some(size) = parse_vm_page_size(line) {
        acc.page_size = size;
    } else if let Some(pages) = parse_vm_avail_pages(line) {
        acc.vm_avail_pages = acc.vm_avail_pages.saturating_add(pages);
    } else if acc.cpus.is_none()
        && let Ok(parsed) = line.parse::<u32>()
    {
        acc.cpus = Some(parsed);
    }
}

fn parse_kb_to_mb(rest: &str) -> Option<u64> {
    let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
    Some(kb / 1024)
}

fn parse_bytes_to_mb(rest: &str) -> Option<u64> {
    let bytes = rest.split_whitespace().next()?.parse::<u64>().ok()?;
    Some(bytes / (1024 * 1024))
}

fn parse_vm_page_size(line: &str) -> Option<u64> {
    let (_, after) = line.split_once("page size of ")?;
    after.split_whitespace().next()?.parse::<u64>().ok()
}

fn parse_vm_avail_pages(line: &str) -> Option<u64> {
    let rest = line
        .strip_prefix("Pages free:")
        .or_else(|| line.strip_prefix("Pages inactive:"))
        .or_else(|| line.strip_prefix("Pages speculative:"))?;
    rest.trim().trim_end_matches('.').parse::<u64>().ok()
}
