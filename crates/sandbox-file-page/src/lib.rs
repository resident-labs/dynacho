use std::num::NonZeroUsize;

use nacho_contracts::llm::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

const DATA_BYTES: usize = 8 * 1024;

pub fn definition() -> ToolDef {
    ToolDef {
        name: "read_file".to_owned(),
        description: "Read text inside the sandbox. Returns up to 8 KiB of file text (including its original line endings), followed by a read_file notice with the byte span and either the next page or end of range. To continue, keep path and end_line and use the reported start_line and start_byte.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute path or path relative to the sandbox workspace" },
                "start_line": { "type": "integer", "minimum": 1, "default": 1, "description": "First line, 1-based" },
                "end_line": { "type": "integer", "minimum": 1, "description": "Last line, inclusive; omit to read to EOF" },
                "start_byte": { "type": "integer", "minimum": 0, "default": 0, "description": "Zero-based UTF-8 byte offset within start_line; use the reported offset to resume a long line" }
            },
            "required": ["path"]
        }),
    }
}

#[derive(Deserialize)]
pub struct ReadArgs<'a> {
    path: &'a str,
    #[serde(default = "first_line")]
    start_line: NonZeroUsize,
    #[serde(default = "last_line")]
    end_line: NonZeroUsize,
    #[serde(default)]
    start_byte: usize,
}

fn first_line() -> NonZeroUsize {
    NonZeroUsize::MIN
}

fn last_line() -> NonZeroUsize {
    NonZeroUsize::MAX
}

impl<'a> ReadArgs<'a> {
    pub fn parse(arguments: &'a Value) -> Result<Self, &'static str> {
        let mut args = Self::deserialize(arguments).map_err(|_| {
            "Expected path, positive integer start_line and end_line, and nonnegative integer start_byte"
        })?;
        args.path = args.path.trim();
        if args.path.is_empty() {
            return Err("path is required");
        }
        if args.end_line < args.start_line {
            return Err("end_line must be at or after start_line");
        }
        Ok(args)
    }

    pub fn path(&self) -> &str {
        self.path
    }

    pub fn render(&self, content: &str) -> Result<String, &'static str> {
        self.page(content).map(Page::render)
    }

    fn page(&self, content: &str) -> Result<Page, &'static str> {
        let first = self.start_line.get();
        let last = self.end_line.get();
        let mut lines = content
            .split_inclusive('\n')
            .enumerate()
            .skip(first - 1)
            .take(last - (first - 1))
            .peekable();
        if self.start_byte != 0 && lines.peek().is_none() {
            return Err("start_byte requires a start_line within the file");
        }
        let mut page = Page::default();
        for (index, line) in lines {
            let number = index + 1;
            let byte = if number == first { self.start_byte } else { 0 };
            let remaining = line
                .get(byte..)
                .ok_or("start_byte must be a UTF-8 boundary within start_line")?;
            if remaining.is_empty() {
                continue;
            }
            let start = Position { line: number, byte };
            let cap = DATA_BYTES - page.data.len();
            if remaining.len() > cap && !page.data.is_empty() {
                page.next = Some(start);
                break;
            }
            let bytes = prefix_bytes(remaining, cap);
            let end = Position {
                line: number,
                byte: byte + bytes,
            };
            page.data.push_str(&remaining[..bytes]);
            page.span = Some((page.span.map_or(start, |(first, _)| first), end));
            if bytes < remaining.len() {
                page.next = Some(end);
                break;
            }
        }
        Ok(page)
    }
}

fn prefix_bytes(text: &str, cap: usize) -> usize {
    let mut end = text.floor_char_boundary(cap);
    if end > 0 && text.as_bytes().get(end - 1..=end) == Some(b"\r\n".as_slice()) {
        end -= 1;
    }
    end
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Position {
    line: usize,
    byte: usize,
}

#[derive(Default)]
struct Page {
    data: String,
    span: Option<(Position, Position)>,
    next: Option<Position>,
}

impl Page {
    fn render(self) -> String {
        use std::fmt::Write;

        let mut output = self.data;
        if let Some((start, end)) = self.span {
            let _ = write!(
                output,
                "\n[read_file: line {} byte {} to line {} byte {} (exclusive)",
                start.line, start.byte, end.line, end.byte
            );
        } else {
            output.push_str("[read_file: no bytes returned");
        }
        if let Some(next) = self.next {
            let _ = write!(
                output,
                "; next: start_line={}, start_byte={}]",
                next.line, next.byte
            );
        } else {
            output.push_str("; end of requested range]");
        }
        output
    }
}

#[cfg(test)]
mod tests;
