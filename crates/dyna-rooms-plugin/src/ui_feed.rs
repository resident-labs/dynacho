use dyna_room::time::Clock;
use dyna_room::types::Principal;
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, Justify, NodeColors, NodeStyle, OverflowMode, PositionSpec, SurfaceBg,
    TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::chat::header::clean_title;
use crate::chat::{events, nodes};
use crate::host::{Host, HostError};
use crate::models::FeedEntry;
use crate::ops::SessionSummary;
use crate::store::{self, NS_INDEX};
use crate::ui_identity::{ACCENT_INK, TINT_OPACITY, color, initials};

const FEED_TAIL: u64 = 50;
const TILE: u16 = 40;
const NAME_CHARS: usize = 36;
const NAME_MAX_WIDTH: u16 = 320;
const LINE_HEIGHT: u16 = 18;
const LINE_GAP: u16 = 8;
const TEXT_COLUMN_AT_920: u16 = 508;
const CHAR_TENTHS_PX: u16 = 66;

enum Face {
    Owner,
    Root,
    Hue,
}

struct Author {
    name: String,
    face: Face,
}

struct Feed<'a> {
    sessions: &'a [SessionSummary],
    clock: Clock,
}

pub(crate) async fn window<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Vec<FeedEntry>, HostError> {
    let head: Option<u64> = store::get_kv(host, NS_INDEX, &store::feed_head_key(room_id)).await?;
    let Some(head) = head else {
        return Ok(Vec::new());
    };
    let tail = head.saturating_sub(FEED_TAIL) / FEED_TAIL * FEED_TAIL;
    store::read_feed(host, room_id, tail, Some(2 * FEED_TAIL as usize)).await
}

pub(crate) fn build(
    entries: &[FeedEntry],
    sessions: &[SessionSummary],
    clock: Clock,
) -> Vec<UiNode> {
    let feed = Feed { sessions, clock };
    entries
        .chunk_by(|a, b| {
            a.from == b.from && matches!(a.from, Principal::Owner | Principal::Session { .. })
        })
        .filter_map(|run| feed.run(run))
        .collect()
}

impl Feed<'_> {
    fn run(&self, run: &[FeedEntry]) -> Option<UiNode> {
        let (first, _) = run.split_first()?;
        let text = &first.post.text;
        let author = match &first.from {
            Principal::Engine => return Some(nodes::text(text, TextSize::Xs, UiTone::Muted)),
            Principal::Service { name } => {
                let line = format!("{name}: {text}");
                return Some(nodes::text(line, TextSize::Xs, UiTone::Muted));
            }
            Principal::Owner => Author {
                name: "owner".to_owned(),
                face: Face::Owner,
            },
            Principal::Session { session } => self.author(session),
        };
        let last = run.len() - 1;
        let rows = run
            .iter()
            .enumerate()
            .map(|(idx, entry)| self.post(entry, &author, idx == 0, idx == last))
            .collect();
        Some(nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                gap: Some(6),
                ..NodeStyle::default()
            },
            rows,
        ))
    }

    fn author(&self, session: &str) -> Author {
        let summary = self.sessions.iter().find(|s| s.session.id == session);
        let name = summary.map_or_else(|| "Former session".to_owned(), |s| s.session.name.clone());
        let face = if summary.is_some_and(|s| s.session.parent.is_none()) {
            Face::Root
        } else {
            Face::Hue
        };
        Author { name, face }
    }

    fn label(&self, principal: &Principal) -> String {
        match principal {
            Principal::Owner => "owner".to_owned(),
            Principal::Engine => "engine".to_owned(),
            Principal::Service { name } => name.clone(),
            Principal::Session { session } => self.author(session).name,
        }
    }

    fn post(&self, entry: &FeedEntry, author: &Author, first: bool, last: bool) -> UiNode {
        let event = SessionEvent {
            seq: entry.seq,
            session_id: String::new(),
            kind: "assistant_message".to_owned(),
            payload: json!({ "content": entry.post.text }),
        };
        let mut column = Vec::new();
        if first {
            column.push(self.name_line(entry, author));
        }
        column.push(events::assistant_message(&event, last));
        let group = format!("post-{}", entry.seq);
        let gutter = if first {
            tile(author)
        } else {
            self.follow_time(entry, &group)
        };
        let body = nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                flex_grow: Some(1),
                gap: Some(2),
                ..NodeStyle::default()
            },
            column,
        );
        nodes::boxed(
            NodeStyle {
                axis: Axis::Horizontal,
                gap: Some(16),
                hover_group: Some(group),
                ..NodeStyle::default()
            },
            vec![gutter, body],
        )
    }

    fn name_line(&self, entry: &FeedEntry, author: &Author) -> UiNode {
        let (tone, hue) = match author.face {
            Face::Owner => (UiTone::Accent, None),
            Face::Root | Face::Hue => (UiTone::Default, Some(color(&author.name))),
        };
        let title = clean_title(&author.name, NAME_CHARS);
        let stamp = self.clock.stamp(entry.created_at_ms);
        let used = title.chars().count() + stamp.chars().count();
        let name = UiNode::RichText {
            value: title,
            size: TextSize::Sm,
            tone,
            bold: true,
            mono: false,
            color: hue,
            size_px: None,
            weight: None,
        };
        let time = nodes::text(stamp, TextSize::Xs, UiTone::Muted);
        let mut children = vec![
            line_box(
                NodeStyle {
                    max_width: Some(NAME_MAX_WIDTH),
                    ..NodeStyle::default()
                },
                name,
            ),
            line_box(
                NodeStyle {
                    padding_y: Some(1),
                    ..NodeStyle::default()
                },
                time,
            ),
        ];
        if !entry.post.mentions.is_empty() {
            let names: Vec<String> = entry.post.mentions.iter().map(|p| self.label(p)).collect();
            let room = usize::from((TEXT_COLUMN_AT_920 - 2 * LINE_GAP) * 10 / CHAR_TENTHS_PX);
            let to = clean_title(
                &format!("→ {}", names.join(", ")),
                room.saturating_sub(used).max(8),
            );
            let to = nodes::text(to, TextSize::Xs, UiTone::Muted);
            let rest = NodeStyle {
                flex_grow: Some(1),
                padding_y: Some(1),
                ..NodeStyle::default()
            };
            children.push(line_box(rest, to));
        }
        nodes::boxed(
            NodeStyle {
                axis: Axis::Horizontal,
                height: Some(LINE_HEIGHT),
                gap: Some(LINE_GAP),
                align: Some(Align::Center),
                ..NodeStyle::default()
            },
            children,
        )
    }

    fn follow_time(&self, entry: &FeedEntry, group: &str) -> UiNode {
        let clock = UiNode::RichText {
            value: self.clock.time(entry.created_at_ms),
            size: TextSize::Xs,
            tone: UiTone::Muted,
            bold: false,
            mono: false,
            color: None,
            size_px: Some(11),
            weight: None,
        };
        nodes::boxed(
            NodeStyle {
                width: Some(TILE),
                padding_y: Some(3),
                align: Some(Align::Center),
                reveal_on_hover_group: Some(group.to_owned()),
                ..NodeStyle::default()
            },
            vec![clock],
        )
    }
}

fn line_box(style: NodeStyle, child: UiNode) -> UiNode {
    nodes::boxed(
        NodeStyle {
            height: Some(LINE_HEIGHT),
            overflow: Some(OverflowMode::Hidden),
            ..style
        },
        vec![child],
    )
}

fn tile(author: &Author) -> UiNode {
    let mut style = NodeStyle {
        width: Some(TILE),
        height: Some(TILE),
        radius: Some(TILE / 2),
        align: Some(Align::Center),
        justify: Some(Justify::Center),
        ..NodeStyle::default()
    };
    let children = match author.face {
        Face::Owner => {
            style.bg = Some(SurfaceBg::Accent);
            vec![face_icon("user", Some(ACCENT_INK))]
        }
        Face::Root => {
            style.bg = Some(SurfaceBg::Card);
            style.border = Some(BorderSide::All);
            vec![face_icon("box", None)]
        }
        Face::Hue => {
            let hue = color(&author.name);
            let label = UiNode::RichText {
                value: initials(&author.name),
                size: TextSize::Sm,
                tone: UiTone::Default,
                bold: true,
                mono: false,
                color: Some(hue.clone()),
                size_px: Some(14),
                weight: None,
            };
            vec![tint(hue), label]
        }
    };
    nodes::boxed(style, children)
}

fn tint(hue: String) -> UiNode {
    nodes::boxed(
        NodeStyle {
            width: Some(TILE),
            height: Some(TILE),
            radius: Some(TILE / 2),
            position: Some(PositionSpec::Absolute {
                top: Some(0),
                right: None,
                bottom: None,
                left: Some(0),
            }),
            opacity: Some(TINT_OPACITY),
            colors: Some(NodeColors {
                bg: Some(hue),
                ..NodeColors::default()
            }),
            ..NodeStyle::default()
        },
        Vec::new(),
    )
}

fn face_icon(name: &str, color: Option<&str>) -> UiNode {
    UiNode::Icon {
        name: name.to_owned(),
        size: Some(TILE / 2),
        tone: UiTone::Default,
        color: color.map(str::to_owned),
    }
}
