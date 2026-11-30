pub const MAX_COMMENT_TEXT: usize = 2000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum HtmlState {
    Normal,
    Block,
    Comment,
    Tag(Option<u8>),
}

#[derive(Clone, Copy)]
struct Fence {
    marker: u8,
    len: usize,
}

struct Stripper {
    fence: Option<Fence>,
    html: HtmlState,
    list_indent: usize,
}

pub fn shorten(body: &str) -> String {
    let raw_lines: Vec<&str> = body.split('\n').collect();
    let mut stripper = Stripper {
        fence: None,
        html: HtmlState::Normal,
        list_indent: 0,
    };
    let mut cleaned = Vec::with_capacity(raw_lines.len());
    for (idx, line) in raw_lines.iter().enumerate() {
        let rest = &raw_lines[idx + 1..];
        cleaned.push(stripper.process_line(line, rest));
    }
    let collapsed = collapse_blank_lines(&cleaned);
    truncate_chars(&collapsed, MAX_COMMENT_TEXT)
}

impl Stripper {
    fn process_line(&mut self, line: &str, rest: &[&str]) -> String {
        let (prefix, content) = self.split_container(line);
        if let Some(fence) = self.fence {
            if is_closing_fence(content, fence) {
                self.fence = None;
            }
            return line.to_string();
        }
        if content.trim().is_empty() {
            if self.html == HtmlState::Block {
                self.html = HtmlState::Normal;
            }
            return line.to_string();
        }
        if self.html == HtmlState::Normal {
            if let Some(fence) = opening_fence(content) {
                self.fence = Some(fence);
                return line.to_string();
            }
            if is_indented_code(content) {
                return line.to_string();
            }
            if starts_html_block(content) {
                self.html = HtmlState::Block;
            }
        }
        let mut out = String::with_capacity(line.len());
        out.push_str(prefix);
        self.strip_inline(content, rest, &mut out);
        out
    }

    fn split_container<'a>(&mut self, line: &'a str) -> (&'a str, &'a str) {
        let bytes = line.as_bytes();
        let mut pos = 0;
        let mut saw_quote = false;
        while let Some(next) = skip_blockquote_marker(bytes, pos) {
            pos = next;
            saw_quote = true;
        }
        if saw_quote {
            self.list_indent = 0;
            return (&line[..pos], &line[pos..]);
        }
        if self.fence.is_none() && self.html == HtmlState::Normal {
            if let Some(next) = skip_list_marker(bytes, pos) {
                self.list_indent = next;
                return (&line[..next], &line[next..]);
            }
            self.list_indent = 0;
            return ("", line);
        }
        if self.list_indent > 0 && has_leading_spaces(bytes, self.list_indent) {
            return (&line[..self.list_indent], &line[self.list_indent..]);
        }
        ("", line)
    }

    fn strip_inline(&mut self, content: &str, rest: &[&str], out: &mut String) {
        let bytes = content.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match self.html {
                HtmlState::Comment => {
                    if let Some(end) = find_subslice(&bytes[i..], b"-->") {
                        i += end + 3;
                        self.html = HtmlState::Normal;
                    } else {
                        return;
                    }
                }
                HtmlState::Tag(quote) => {
                    let (next_i, next_quote, closed) = scan_tag_tail(bytes, i, quote);
                    if closed {
                        i = next_i;
                        self.html = HtmlState::Normal;
                    } else {
                        self.html = HtmlState::Tag(next_quote);
                        return;
                    }
                }
                HtmlState::Normal | HtmlState::Block => {
                    if bytes[i] == b'`' {
                        i = copy_code_span(content, i, out);
                    } else if bytes[i] == b'<' {
                        i = self.handle_angle(content, i, rest, out);
                    } else {
                        let ch_len = next_char_len(content, i);
                        out.push_str(&content[i..i + ch_len]);
                        i += ch_len;
                    }
                }
            }
        }
    }

    fn handle_angle(&mut self, content: &str, start: usize, rest: &[&str], out: &mut String) -> usize {
        let bytes = content.as_bytes();
        if bytes[start..].starts_with(b"<!--") {
            if let Some(rel) = find_subslice(&bytes[start + 4..], b"-->") {
                return start + 4 + rel + 3;
            }
            if has_comment_close(rest) {
                self.html = HtmlState::Comment;
                return bytes.len();
            }
            out.push('<');
            return start + 1;
        }
        if let Some(after_name) = parse_tag_name(bytes, start) {
            return self.handle_tag_after_name(content, (start, after_name), rest, out);
        }
        out.push('<');
        start + 1
    }

    fn handle_tag_after_name(
        &mut self,
        content: &str,
        span: (usize, usize),
        rest: &[&str],
        out: &mut String,
    ) -> usize {
        let (start, after_name) = span;
        let bytes = content.as_bytes();
        if after_name == bytes.len() {
            let is_closing = bytes.get(start + 1) == Some(&b'/');
            if !is_closing && has_tag_close(rest, None) {
                self.html = HtmlState::Tag(None);
                return bytes.len();
            }
            out.push('<');
            return start + 1;
        }
        if bytes[after_name] == b'>' {
            return after_name + 1;
        }
        if bytes[after_name..].starts_with(b"/>") {
            return after_name + 2;
        }
        if matches!(bytes[after_name], b' ' | b'\t' | b'\r') {
            let (next_i, quote, closed) = scan_tag_tail(bytes, after_name, None);
            if closed {
                return next_i;
            }
            if has_tag_close(rest, quote) {
                self.html = HtmlState::Tag(quote);
                return bytes.len();
            }
        }
        out.push('<');
        start + 1
    }
}

fn skip_blockquote_marker(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    let mut spaces = 0;
    while pos < bytes.len() && bytes[pos] == b' ' && spaces < 3 {
        pos += 1;
        spaces += 1;
    }
    if bytes.get(pos) != Some(&b'>') {
        return None;
    }
    pos += 1;
    if bytes.get(pos) == Some(&b' ') {
        pos += 1;
    }
    Some(pos)
}

fn skip_list_marker(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    let mut spaces = 0;
    while pos < bytes.len() && bytes[pos] == b' ' && spaces < 3 {
        pos += 1;
        spaces += 1;
    }
    let ch = *bytes.get(pos)?;
    if matches!(ch, b'-' | b'*' | b'+') && bytes.get(pos + 1) == Some(&b' ') {
        return Some(pos + 2);
    }
    None
}

fn has_leading_spaces(bytes: &[u8], count: usize) -> bool {
    bytes.len() >= count && bytes[..count].iter().all(|b| *b == b' ')
}

fn is_indented_code(content: &str) -> bool {
    content.starts_with('\t') || content.starts_with("    ")
}

fn opening_fence(content: &str) -> Option<Fence> {
    let bytes = content.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() && bytes[pos] == b' ' && pos < 3 {
        pos += 1;
    }
    let marker = *bytes.get(pos)?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let mut len = 0;
    while pos + len < bytes.len() && bytes[pos + len] == marker {
        len += 1;
    }
    if len < 3 {
        return None;
    }
    if marker == b'`' && bytes[pos + len..].contains(&b'`') {
        return None;
    }
    Some(Fence { marker, len })
}

fn is_closing_fence(content: &str, fence: Fence) -> bool {
    let bytes = content.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() && bytes[pos] == b' ' && pos < 3 {
        pos += 1;
    }
    let mut len = 0;
    while pos + len < bytes.len() && bytes[pos + len] == fence.marker {
        len += 1;
    }
    if len < fence.len {
        return false;
    }
    bytes[pos + len..].iter().all(|b| matches!(*b, b' ' | b'\t' | b'\r'))
}

fn starts_html_block(content: &str) -> bool {
    let bytes = content.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() && bytes[pos] == b' ' && pos < 3 {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'<') {
        return false;
    }
    if bytes[pos..].starts_with(b"<!--") {
        return true;
    }
    parse_tag_name(bytes, pos).is_some()
}

fn parse_tag_name(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start + 1;
    if bytes.get(pos) == Some(&b'/') {
        pos += 1;
    }
    if !bytes.get(pos).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    pos += 1;
    while bytes
        .get(pos)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        pos += 1;
    }
    Some(pos)
}

fn scan_tag_tail(bytes: &[u8], start: usize, mut quote: Option<u8>) -> (usize, Option<u8>, bool) {
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return (i + 1, None, true);
        }
        i += 1;
    }
    (i, quote, false)
}

fn has_comment_close(rest: &[&str]) -> bool {
    rest.iter().any(|line| line.contains("-->"))
}

fn has_tag_close(rest: &[&str], mut quote: Option<u8>) -> bool {
    for line in rest {
        let bytes = line.as_bytes();
        let mut pos = 0;
        while let Some(next) = skip_blockquote_marker(bytes, pos) {
            pos = next;
        }
        let (_, next_quote, closed) = scan_tag_tail(&bytes[pos..], 0, quote);
        if closed {
            return true;
        }
        quote = next_quote;
    }
    false
}

fn copy_code_span(content: &str, start: usize, out: &mut String) -> usize {
    let bytes = content.as_bytes();
    let mut ticks = 0;
    while start + ticks < bytes.len() && bytes[start + ticks] == b'`' {
        ticks += 1;
    }
    let mut pos = start + ticks;
    while pos < bytes.len() {
        if bytes[pos] == b'`' {
            let mut run = 0;
            while pos + run < bytes.len() && bytes[pos + run] == b'`' {
                run += 1;
            }
            if run == ticks {
                let end = pos + run;
                out.push_str(&content[start..end]);
                return end;
            }
            pos += run;
        } else {
            pos += 1;
        }
    }
    out.push_str(&content[start..start + ticks]);
    start + ticks
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn next_char_len(s: &str, start: usize) -> usize {
    s[start..].chars().next().map_or(1, char::len_utf8)
}

fn collapse_blank_lines(lines: &[String]) -> String {
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    let mut blank = false;
    for line in lines {
        if line.trim().is_empty() {
            blank = !kept.is_empty();
            continue;
        }
        if blank {
            kept.push("");
        }
        kept.push(line.as_str());
        blank = false;
    }
    kept.join("\n")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}
