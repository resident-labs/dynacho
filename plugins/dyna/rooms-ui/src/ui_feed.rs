use dyna_room::api::{FeedEntry, SessionSummary};
use dyna_room::time::Clock;
use dyna_room::types::Principal;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, FontWeightSpec, NodeStyle, OverflowMode, PositionSpec,
    ShadowSize, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::chat::attachments::{self, AttachmentMeta};
use crate::chat::event_run;
use crate::chat::header::clean_title;
use crate::chat::nodes::{self, Action, FORWARD_ICON};
use crate::chat::notice;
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

pub(crate) async fn window<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Vec<FeedEntry>, HostError> {
    let mut tail = rooms::read_feed_tail(host, room_id, 2 * FEED_TAIL as usize, false).await?;
    tail.entries.retain(FeedEntry::is_room_feed);
    let before_window = tail
        .entries
        .partition_point(|entry| entry.seq <= window_start(tail.head_seq));
    let excess = tail.entries.len().saturating_sub(FEED_TAIL as usize);
    tail.entries.drain(..before_window.min(excess));
    if tail.entries.len() < FEED_TAIL as usize && tail.head_seq > 2 * FEED_TAIL {
        return Ok(
            rooms::read_feed_tail(host, room_id, FEED_TAIL as usize, true)
                .await?
                .entries,
        );
    }
    Ok(tail.entries)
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
        .filter(|entry| entry.is_room_feed())
        .collect();
    visible
        .chunk_by(|a, b| {
            if is_event(&a.from) && is_event(&b.from) {
                return true;
            }
            a.from == b.from
                && !is_event(&a.from)
                && a.post.mentions == b.post.mentions
                && clock.day(a.created_at_ms) == clock.day(b.created_at_ms)
        })
        .filter_map(|run| feed.run(run))
        .collect()
}

impl Feed<'_> {
    fn run(&self, run: &[&FeedEntry]) -> Option<UiNode> {
        let (&first, _) = run.split_first()?;
        if is_event(&first.from) {
            return self.event_run(run);
        }
        let author = match &first.from {
            Principal::Owner => Author {
                name: OWNER_LABEL.to_owned(),
                face: Face::Owner,
            },
            Principal::Session { session } => self.author(session),
            Principal::Engine | Principal::Service { .. } => return None,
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

    fn event_run(&self, run: &[&FeedEntry]) -> Option<UiNode> {
        let first = *run.first()?;
        let mut rows = Vec::with_capacity(run.len());
        let mut latest_title = String::new();
        for &entry in run {
            let (row, title) = self.event_item(entry)?;
            rows.push(row);
            latest_title = title;
        }
        event_run::render(format!("feed-events-{}", first.id), &latest_title, rows)
    }

    fn event_item(&self, entry: &FeedEntry) -> Option<(UiNode, String)> {
        let text = &entry.post.text;
        match &entry.from {
            Principal::Engine => {
                let mentions = &entry.post.mentions;
                let named = !mentions.is_empty() && mentions[..] != [Principal::Owner];
                let to = named.then(|| format!("→ {}", self.recipients(mentions)));
                let id = format!("feed-notice-{}", entry.id);
                Some((
                    notice::quiet_engine_notice(id, to, text),
                    notice::title(text),
                ))
            }
            Principal::Service { name } => {
                Some((service_row(name, text), service_title(name, text)))
            }
            Principal::Owner | Principal::Session { .. } => None,
        }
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

fn is_event(principal: &Principal) -> bool {
    matches!(principal, Principal::Engine | Principal::Service { .. })
}

fn service_row(name: &str, text: &str) -> UiNode {
    let icon = if name == "github" { "github" } else { "info" };
    let name_node = UiNode::RichText {
        value: clean_title(name, NAME_CHARS),
        size: TextSize::Xs,
        tone: UiTone::Muted,
        bold: false,
        mono: false,
        color: None,
        size_px: None,
        weight: Some(FontWeightSpec::Medium),
    };
    let said = nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![nodes::text(
            format!("· {text}"),
            TextSize::Xs,
            UiTone::Muted,
        )],
    );
    let label = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(4),
            ..NodeStyle::default()
        },
        vec![name_node, said],
    );
    nodes::plain_activity_row(icon, label, None, None)
}

fn service_title(name: &str, text: &str) -> String {
    match text.lines().map(str::trim).find(|line| !line.is_empty()) {
        Some(line) => format!("{name} · {line}"),
        None => name.to_owned(),
    }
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
