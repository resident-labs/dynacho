use dyna_machines_contracts::MachineProbe;

pub(crate) const PROBE_COMMAND: &str = concat!(
    "s=$(uname -s 2>/dev/null || echo unknown); ",
    "m=$(uname -m 2>/dev/null || echo unknown); ",
    "printf 'os=%s\\narch=%s\\n' \"$s\" \"$m\"; ",
    "if [ \"$s\" = \"Darwin\" ]; then ",
    "printf 'cpu=%s\\n' \"$(sysctl -n hw.ncpu 2>/dev/null || echo 0)\"; ",
    "printf 'mem_bytes=%s\\n' \"$(sysctl -n hw.memsize 2>/dev/null || echo 0)\"; ",
    "else ",
    "printf 'cpu=%s\\n' \"$(nproc 2>/dev/null || echo 0)\"; ",
    "awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2} ",
    "END{printf \"mem_kb_total=%d\\nmem_kb_free=%d\\n\", t+0, a+0}' ",
    "/proc/meminfo 2>/dev/null || true; ",
    "fi"
);

pub(crate) fn unreachable_probe(checked_at_ms: i64, detail: impl Into<String>) -> MachineProbe {
    MachineProbe {
        reachable: false,
        checked_at_ms,
        os: "unknown".to_owned(),
        arch: "unknown".to_owned(),
        cpu_count: None,
        memory_mb_total: None,
        memory_mb_free: None,
        detail: Some(detail.into()),
    }
}

pub(crate) fn parse_probe_output(stdout: &str, checked_at_ms: i64) -> MachineProbe {
    let mut os = "unknown".to_owned();
    let mut arch = "unknown".to_owned();
    let mut cpu_count = None;
    let mut mem_kb_total = None;
    let mut mem_kb_free = None;
    let mut mem_bytes = None;
    for line in stdout.lines() {
        let Some((key, val)) = line.trim().split_once('=') else {
            continue;
        };
        let value = val.trim();
        match key {
            "os" => os = normalize_os(value),
            "arch" => arch = normalize_arch(value),
            "cpu" => cpu_count = parse_positive_u32(value),
            "mem_kb_total" => mem_kb_total = parse_positive_u64(value).and_then(kib_to_mib),
            "mem_kb_free" => mem_kb_free = parse_positive_u64(value).and_then(kib_to_mib),
            "mem_bytes" => mem_bytes = parse_positive_u64(value).and_then(bytes_to_mib),
            _ => {}
        }
    }
    MachineProbe {
        reachable: true,
        checked_at_ms,
        os,
        arch,
        cpu_count,
        memory_mb_total: mem_kb_total.or(mem_bytes),
        memory_mb_free: mem_kb_free,
        detail: None,
    }
}

fn normalize_os(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "linux" => "linux".to_owned(),
        "darwin" | "macos" => "macos".to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn normalize_arch(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "x86_64" | "amd64" => "x86_64".to_owned(),
        "aarch64" | "arm64" => "aarch64".to_owned(),
        "" | "unknown" => "unknown".to_owned(),
        other
            if other.len() <= 32
                && other
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) =>
        {
            other.to_owned()
        }
        _ => "unknown".to_owned(),
    }
}

fn parse_positive_u32(raw: &str) -> Option<u32> {
    raw.parse::<u32>().ok().filter(|&n| n > 0)
}

fn parse_positive_u64(raw: &str) -> Option<u64> {
    raw.parse::<u64>().ok().filter(|&n| n > 0)
}

fn kib_to_mib(kib: u64) -> Option<u64> {
    let mib = kib / 1024;
    (mib > 0).then_some(mib)
}

fn bytes_to_mib(bytes: u64) -> Option<u64> {
    let mib = bytes / (1024 * 1024);
    (mib > 0).then_some(mib)
}
