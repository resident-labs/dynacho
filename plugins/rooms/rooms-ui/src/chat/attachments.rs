use dyna_room::types::AttachmentRef;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, FontWeightSpec, ImageFit, ImageSourceSpec, Justify, NodeStyle,
    OverflowMode, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::{Value, json};

use super::nodes;

const MEDIA_VIEWER_SERVICE: &str = "service.media_viewer";
const MEDIA_VIEWER_PLUGIN: &str = "media-viewer";
const SINGLE_IMAGE_WIDTH: u16 = 420;
const SINGLE_IMAGE_HEIGHT: u16 = 300;
const GRID_IMAGE_WIDTH: u16 = 200;
const GRID_IMAGE_HEIGHT: u16 = 150;
const FILE_CARD_MAX_WIDTH: u16 = 420;
const BADGE_SIZE: u16 = 40;

pub(crate) struct AttachmentMeta<'a> {
    pub(crate) id_prefix: &'a str,
    pub(crate) sender: Option<&'a str>,
    pub(crate) timestamp: Option<&'a str>,
}

pub(crate) fn render(attachments: &[AttachmentRef], meta: &AttachmentMeta<'_>) -> Option<UiNode> {
    if attachments.is_empty() {
        return None;
    }
    let items = media_items(attachments, meta.sender, meta.timestamp);
    let mut images = Vec::new();
    let mut others = Vec::new();
    for (position, file) in attachments.iter().enumerate() {
        if is_image_mime(&file.mime_type) {
            images.push((position, file));
        } else {
            others.push((position, file));
        }
    }
    let mut rows = Vec::new();
    if !images.is_empty() {
        rows.push(image_strip(&images, &items, meta.id_prefix));
    }
    for (position, file) in others {
        rows.push(file_card(file, position, &items, meta.id_prefix));
    }
    Some(nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            padding_y: Some(4),
            ..NodeStyle::default()
        },
        rows,
    ))
}

fn image_strip(images: &[(usize, &AttachmentRef)], items: &[Value], id_prefix: &str) -> UiNode {
    let many = images.len() > 1;
    let (width, height, fit) = if many {
        (GRID_IMAGE_WIDTH, GRID_IMAGE_HEIGHT, ImageFit::Cover)
    } else {
        (SINGLE_IMAGE_WIDTH, SINGLE_IMAGE_HEIGHT, ImageFit::Contain)
    };
    let thumbs = images
        .iter()
        .map(|(position, file)| {
            image_thumb(file, *position, (width, height, fit), items, id_prefix)
        })
        .collect();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(6),
            ..NodeStyle::default()
        },
        thumbs,
    )
}

fn image_thumb(
    file: &AttachmentRef,
    position: usize,
    dims: (u16, u16, ImageFit),
    items: &[Value],
    id_prefix: &str,
) -> UiNode {
    let (width, height, fit) = dims;
    let image = UiNode::Image {
        id: format!("{id_prefix}-img-{position}"),
        source: ImageSourceSpec::Url {
            url: file_url(&file.id),
        },
        width: Some(width),
        height: Some(height),
        radius: Some(8),
        fit,
        alt: Some(file.name.clone()),
        lightbox: false,
    };
    UiNode::Clickable {
        id: format!("{id_prefix}-open-{position}"),
        style: NodeStyle {
            max_width: Some(width),
            radius: Some(8),
            bg: Some(SurfaceBg::Panel),
            overflow: Some(OverflowMode::Hidden),
            ..NodeStyle::default()
        },
        active: false,
        service: MEDIA_VIEWER_SERVICE.to_owned(),
        plugin_id: MEDIA_VIEWER_PLUGIN.to_owned(),
        action_id: "open".to_owned(),
        payload: json!({ "items": items, "initial": position }),
        children: vec![image],
        context_menu: Vec::new(),
    }
}

fn file_card(
    file: &AttachmentRef,
    position: usize,
    items: &[Value],
    id_prefix: &str,
) -> UiNode {
    let badge = file_card_badge(&file.name);
    let details = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            gap: Some(2),
            overflow: Some(OverflowMode::Hidden),
            ..NodeStyle::default()
        },
        vec![
            UiNode::RichText {
                value: file.name.clone(),
                size: TextSize::Sm,
                tone: UiTone::Accent,
                bold: false,
                mono: false,
                color: None,
                size_px: None,
                weight: Some(FontWeightSpec::Medium),
            },
            nodes::text(format_bytes(file.size_bytes), TextSize::Xs, UiTone::Muted),
        ],
    );
    UiNode::Clickable {
        id: format!("{id_prefix}-open-{position}"),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(12),
            max_width: Some(FILE_CARD_MAX_WIDTH),
            padding_x: Some(12),
            padding_y: Some(10),
            radius: Some(8),
            bg: Some(SurfaceBg::Panel),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        active: false,
        service: MEDIA_VIEWER_SERVICE.to_owned(),
        plugin_id: MEDIA_VIEWER_PLUGIN.to_owned(),
        action_id: "open".to_owned(),
        payload: json!({ "items": items, "initial": position }),
        children: vec![badge, details],
        context_menu: Vec::new(),
    }
}

fn file_card_badge(name: &str) -> UiNode {
    nodes::boxed(
        NodeStyle {
            width: Some(BADGE_SIZE),
            height: Some(BADGE_SIZE),
            radius: Some(6),
            bg: Some(SurfaceBg::Card),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            ..NodeStyle::default()
        },
        vec![UiNode::RichText {
            value: file_badge(name),
            size: TextSize::Xs,
            tone: UiTone::Muted,
            bold: true,
            mono: true,
            color: None,
            size_px: Some(10),
            weight: Some(FontWeightSpec::Semibold),
        }],
    )
}

fn media_items(
    attachments: &[AttachmentRef],
    sender: Option<&str>,
    timestamp: Option<&str>,
) -> Vec<Value> {
    attachments
        .iter()
        .map(|file| {
            let mut item = json!({
                "file": file,
                "url": file_url(&file.id),
            });
            if let Some(sender) = sender {
                item["sender"] = json!(sender);
            }
            if let Some(timestamp) = timestamp {
                item["timestamp"] = json!(timestamp);
            }
            item
        })
        .collect()
}

fn file_url(id: &str) -> String {
    format!("/files/{id}")
}

fn is_image_mime(mime: &str) -> bool {
    let essence = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence.starts_with("image/")
}

fn file_badge(name: &str) -> String {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.trim())
        .filter(|ext| !ext.is_empty() && ext.len() <= 5);
    match ext {
        Some(ext) => ext.chars().take(4).collect::<String>().to_ascii_uppercase(),
        None => "FILE".to_owned(),
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{} KB", bytes / KIB)
    } else {
        let tenths = (bytes * 10) / MIB;
        format!("{}.{} MB", tenths / 10, tenths % 10)
    }
}
