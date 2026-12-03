use nacho_contracts::agent::SystemPromptSection;

use super::{FakeHost, HEADER, SESSION, appended, emit_prompt, pre_model_at};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn range(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            usize::try_from(self.next() % (max as u64)).unwrap_or(0)
        }
    }
}

fn parse_hunk_header(line: &str) -> (usize, usize) {
    let rest = line
        .strip_prefix("@@ -")
        .and_then(|s| s.split(" +").next())
        .expect("valid unified hunk header");
    let (start_s, len_s) = rest.split_once(',').expect("start,len");
    (start_s.parse().unwrap(), len_s.parse().unwrap())
}

fn apply_unified_diff(baseline: &str, update: &str) -> String {
    let body = update
        .strip_prefix(&format!("{HEADER}\n"))
        .expect("update starts with header");
    let old_lines: Vec<&str> = baseline.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let mut lines = body.lines().peekable();
    while let Some(header) = lines.next() {
        let (old_start, old_len) = parse_hunk_header(header);
        let hunk_idx = if old_len == 0 {
            old_start
        } else {
            old_start - 1
        };
        while cursor < hunk_idx {
            out.push(old_lines[cursor].to_owned());
            cursor += 1;
        }
        let mut consumed = 0usize;
        while let Some(&line) = lines.peek() {
            if line.starts_with("@@ ") {
                break;
            }
            let entry = lines.next().unwrap();
            if let Some(removed) = entry.strip_prefix('-') {
                assert_eq!(old_lines[cursor], removed);
                cursor += 1;
                consumed += 1;
            } else if let Some(added) = entry.strip_prefix('+') {
                out.push(added.to_owned());
            } else if let Some(kept) = entry.strip_prefix(' ') {
                assert_eq!(old_lines[cursor], kept);
                out.push(kept.to_owned());
                cursor += 1;
                consumed += 1;
            }
        }
        assert_eq!(consumed, old_len);
    }
    while cursor < old_lines.len() {
        out.push(old_lines[cursor].to_owned());
        cursor += 1;
    }
    out.join("\n")
}

fn normalize_lines(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join("\n")
}

fn random_sections(rng: &mut Rng) -> Vec<SystemPromptSection> {
    let count = rng.range(6);
    let mut sections = Vec::with_capacity(count);
    for idx in 0..count {
        let line_count = rng.range(8);
        let content = (0..line_count)
            .map(|_| format!("tok_{}", rng.range(12)))
            .collect::<Vec<_>>()
            .join("\n");
        let priority = i32::try_from(rng.range(5)).unwrap_or(0) * 10 - 10;
        sections.push(SystemPromptSection {
            id: format!("sec_{idx}"),
            priority,
            content,
        });
    }
    sections
}

#[test]
fn random_section_edits_reconstruct_exact_rendered_prompt_from_baseline_plus_diff() {
    let host = FakeHost::default();
    let mut rng = Rng(0xD1FF_5EED_2026_1203);
    host.set_base("base-0");
    *host.sections.lock().unwrap() = random_sections(&mut rng);
    emit_prompt(&host);
    let mut tracked = host.baseline(SESSION).unwrap().0;

    for turn in 1u64..=200 {
        let next_base = match rng.range(4) {
            0 => String::new(),
            1 => format!("base-{}\nline-{}", rng.range(4), rng.range(6)),
            _ => tracked.lines().next().unwrap_or("base").to_owned(),
        };
        host.set_base(&next_base);
        *host.sections.lock().unwrap() = random_sections(&mut rng);

        let msgs = appended(&pre_model_at(&host, turn, 0));
        let expected = host.baseline(SESSION).unwrap().0;
        if normalize_lines(&tracked) == normalize_lines(&expected) {
            assert!(msgs.is_empty(), "turn {turn}: unexpected phantom diff");
        } else {
            assert_eq!(msgs.len(), 1, "turn {turn}: expected one diff message");
            let reconstructed = apply_unified_diff(&tracked, &msgs[0].content);
            assert_eq!(
                reconstructed,
                normalize_lines(&expected),
                "turn {turn}: diff did not reconstruct current prompt"
            );
        }
        tracked = expected;
    }
}
