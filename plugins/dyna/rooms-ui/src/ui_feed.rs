use dyna_room::api::{FeedEntry, RoomSummary, SessionSummary};
use dyna_room::time::Clock;
use dyna_room::types::{Conversation, Principal, Surface};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, FontWeightSpec, Justify, NodeStyle, OverflowMode,
    PositionSpec, ShadowSize, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::chat::attachments::{self, AttachmentMeta};
use crate::chat::header::clean_title;
use crate::chat::nodes::{self, Action, FORWARD_ICON};
use crate::host::{Host, HostError};
use crate::manifest::SERVICE;
use crate::rooms;
use crate::ui_identity::{Face, color, tile};

const FEED_TAIL: u64 = 50;
const TILE: u16 = 40;
const NAME_CHARS: usize = 36;
const NAME_MAX_WIDTH: u16 = 320;
const LINE_HEIGHT: u16 = 18;
const LINE_GAP: u16 = 8;
const EVENT_ICON: u16 = 14;
const EVENT_GAP: u16 = 10;
pub(crate) const COLUMN_AT_920: u16 = 564;
const BAR_WIDTH: u16 = 52;
const BAR_TOP: i16 = -14;
const TEXT_COLUMN_AT_920: u16 = COLUMN_AT_920 - TILE - 16 - BAR_WIDTH;
pub(crate) const OWNER_LABEL: &str = "you";
pub(crate) const CHAR_TENTHS_PX: u16 = 66;

struct Author {
    name: String,
    face: Face,
}

struct Feed<'a> {
    sessions: &'a [SessionSummary],
    clock: Clock,
}

pub(crate) fn is_room_feed_entry(entry: &FeedEntry) -> bool {
    entry.surface != Surface::Dm && matches!(entry.post.home, Conversation::Feed)
}

pub(crate) async fn window<H: Host + ?Sized>(
    host: &H,
    room: &RoomSummary,
) -> Result<Vec<FeedEntry>, HostError> {
    let mut cursor = window_start(room.feed_head.unwrap_or_default());
    let mut after = cursor;
    let mut kept = Vec::new();
    loop {
        let page = rooms::read_feed(host, &room.id, after, Some(2 * FEED_TAIL as usize)).await?;
        let Some(last) = page.last() else {
            break;
        };
        if last.seq <= after {
            return Err(HostError::new(
                "feed_cursor",
                "Room feed cursor did not advance",
            ));
        }
        after = last.seq;
        kept.extend(page.into_iter().filter(is_room_feed_entry));
        let excess = kept.len().saturating_sub(2 * FEED_TAIL as usize);
        kept.drain(..excess);
    }
    let before_window = kept.partition_point(|entry| entry.seq <= window_start(after));
    let excess = kept.len().saturating_sub(FEED_TAIL as usize);
    kept.drain(..before_window.min(excess));
    while kept.len() < FEED_TAIL as usize && cursor > 0 {
        let next = cursor.saturating_sub(FEED_TAIL);
        let mut earlier: Vec<FeedEntry> =
            rooms::read_feed(host, &room.id, next, Some(FEED_TAIL as usize))
                .await?
                .into_iter()
                .filter(|entry| entry.seq <= cursor && is_room_feed_entry(entry))
                .collect();
        earlier.append(&mut kept);
        kept = earlier;
        cursor = next;
    }
    Ok(kept)
}

fn window_start(head: u64) -> u64 {
    head.saturating_sub(FEED_TAIL) / FEED_TAIL * FEED_TAIL
}

pub(crate) fn build(
    entries: &[FeedEntry],
    sessions: &[SessionSummary],
    clock: Clock,
) -> Vec<UiNode> {
    let feed = Feed { sessions, clock };
    let visible: Vec<&FeedEntry> = entries
        .iter()
        .filter(|entry| is_room_feed_entry(entry))
        .collect();
    visible
        .chunk_by(|a, b| {
            a.from == b.from
                && matches!(a.from, Principal::Owner | Principal::Session { .. })
                && a.post.mentions == b.post.mentions
                && clock.day(a.created_at_ms) == clock.day(b.created_at_ms)
        })
        .filter_map(|run| feed.run(run))
        .collect()
}

impl Feed<'_> {
    fn run(&self, run: &[&FeedEntry]) -> Option<UiNode> {
        let (&first, _) = run.split_first()?;
        let text = &first.post.text;
        let author = match &first.from {
            Principal::Engine => {
                let mentions = &first.post.mentions;
                let named = !mentions.is_empty() && mentions[..] != [Principal::Owner];
                let to = named.then(|| format!("→ {}", self.recipients(mentions)));
                return Some(event_row("info", to, text));
            }
            Principal::Service { name } => {
                let icon = if name == "github" { "github" } else { "info" };
                return Some(event_row(icon, Some(name.clone()), text));
            }
            Principal::Owner => Author {
                name: OWNER_LABEL.to_owned(),
                face: Face::Owner,
            },
            Principal::Session { session } => self.author(session),
        };
        let rows = run
            .iter()
            .copied()
            .map(|entry| self.post(entry, &author, first))
            .collect();
        Some(nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                gap: Some(2),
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
            Principal::Owner => OWNER_LABEL.to_owned(),
            Principal::Engine => "engine".to_owned(),
            Principal::Service { name } => name.clone(),
            Principal::Session { session } => self.author(session).name,
        }
    }

    fn recipients(&self, mentions: &[Principal]) -> String {
        let names: Vec<String> = mentions.iter().map(|p| self.label(p)).collect();
        names.join(", ")
    }

    fn post(&self, entry: &FeedEntry, author: &Author, head: &FeedEntry) -> UiNode {
        let first = entry.seq == head.seq;
        let column = self.post_column(entry, author, first);
        let group = format!("post-{}", entry.seq);
        let gutter = if first {
            tile(&author.name, author.face, TILE)
        } else {
            self.follow_time(entry, head, &group)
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
        let copy = copy_bar(entry, &group);
        let reserved = nodes::boxed(
            NodeStyle {
                width: Some(BAR_WIDTH - 16),
                ..NodeStyle::default()
            },
            Vec::new(),
        );
        nodes::boxed(
            NodeStyle {
                axis: Axis::Horizontal,
                gap: Some(16),
                position: Some(PositionSpec::Relative),
                hover_group: Some(group),
                animation: Some(nodes::slide_up()),
                ..NodeStyle::default()
            },
            vec![gutter, body, reserved, copy],
        )
    }

    fn post_column(&self, entry: &FeedEntry, author: &Author, first: bool) -> Vec<UiNode> {
        let mut column = Vec::new();
        if first {
            column.push(self.name_line(entry, author));
        }
        let post_attachments = if !entry.attachments.is_empty() {
            &entry.attachments
        } else {
            &entry.post.attachments
        };
        if !entry.post.text.trim().is_empty() || post_attachments.is_empty() {
            column.push(nodes::post_body(
                format!("post-body-{}", entry.seq),
                &entry.post.text,
            ));
        }
        let stamp = self.clock.stamp(entry.created_at_ms);
        let id_prefix = format!("post-att-{}", entry.seq);
        let att_meta = AttachmentMeta {
            id_prefix: &id_prefix,
            sender: Some(&author.name),
            timestamp: Some(&stamp),
        };
        if let Some(att_node) = attachments::render(post_attachments, &att_meta) {
            column.push(att_node);
        }
        column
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
            weight: Some(FontWeightSpec::Bold),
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
            let names = self.recipients(&entry.post.mentions);
            let room = usize::from((TEXT_COLUMN_AT_920 - 2 * LINE_GAP) * 10 / CHAR_TENTHS_PX);
            let to = target_line(&names, room.saturating_sub(used).max(8));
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

    fn follow_time(&self, entry: &FeedEntry, head: &FeedEntry, group: &str) -> UiNode {
        let mut clock = Vec::new();
        if entry.created_at_ms.div_euclid(60_000) != head.created_at_ms.div_euclid(60_000) {
            let time = self.clock.time(entry.created_at_ms);
            clock.push(UiNode::RichText {
                value: time.split(' ').next().unwrap_or_default().to_owned(),
                size: TextSize::Xs,
                tone: UiTone::Muted,
                bold: false,
                mono: false,
                color: None,
                size_px: Some(11),
                weight: None,
            });
        }
        nodes::boxed(
            NodeStyle {
                width: Some(TILE),
                padding_y: Some(3),
                align: Some(Align::Center),
                reveal_on_hover_group: Some(group.to_owned()),
                ..NodeStyle::default()
            },
            clock,
        )
    }
}

fn event_row(icon: &str, name: Option<String>, text: &str) -> UiNode {
    let mut line = Vec::new();
    let mut said = text.to_owned();
    if let Some(name) = name {
        line.push(UiNode::RichText {
            value: clean_title(&name, NAME_CHARS),
            size: TextSize::Sm,
            tone: UiTone::Default,
            bold: false,
            mono: false,
            color: None,
            size_px: None,
            weight: Some(FontWeightSpec::Medium),
        });
        said = format!("· {text}");
    }
    line.push(nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![nodes::text(said, TextSize::Sm, UiTone::Muted)],
    ));
    let gutter = event_gutter(icon);
    let words = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            flex_grow: Some(1),
            gap: Some(4),
            ..NodeStyle::default()
        },
        line,
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(EVENT_GAP),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        vec![gutter, words],
    )
}

fn event_gutter(icon: &str) -> UiNode {
    let icon = UiNode::Icon {
        name: icon.to_owned(),
        size: Some(EVENT_ICON),
        tone: UiTone::Muted,
        color: None,
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            width: Some(TILE + 16 - EVENT_GAP),
            height: Some(LINE_HEIGHT),
            align: Some(Align::Center),
            justify: Some(Justify::End),
            ..NodeStyle::default()
        },
        vec![icon],
    )
}

pub(crate) fn target_line(to: &str, max_chars: usize) -> UiNode {
    let line = clean_title(&format!("→ {to}"), max_chars);
    nodes::text(line, TextSize::Xs, UiTone::Muted)
}

fn copy_bar(entry: &FeedEntry, group: &str) -> UiNode {
    let mut buttons = Vec::new();
    if !entry.post.text.trim().is_empty() {
        let forward = Action::new(
            &format!("msg-forward-{}", entry.seq),
            SERVICE,
            "rooms.forward_post",
        )
        .icon(FORWARD_ICON)
        .tooltip("Forward")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({ "seq": entry.seq, "event_id": entry.id }))
        .build();
        buttons.push(forward);
    }
    let copy = Action::new(
        &format!("msg-copy-{}", entry.seq),
        "client.clipboard",
        "copy",
    )
    .icon("copy")
    .tooltip("Copy")
    .variant(ButtonVariant::CompactIcon)
    .payload(json!({ "text": entry.post.text }))
    .build();
    buttons.push(copy);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(2),
            position: Some(PositionSpec::Absolute {
                top: Some(BAR_TOP),
                right: Some(0),
                bottom: None,
                left: None,
            }),
            padding_x: Some(2),
            padding_y: Some(2),
            radius: Some(8),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            shadow: Some(ShadowSize::Sm),
            reveal_on_hover_group: Some(group.to_owned()),
            ..NodeStyle::default()
        },
        buttons,
    )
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
