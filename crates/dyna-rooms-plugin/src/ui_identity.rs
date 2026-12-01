use nacho_contracts::ui::{
    Align, BorderSide, Justify, NodeColors, NodeStyle, PositionSpec, SurfaceBg, TextSize, UiNode,
    UiTone,
};

use crate::chat::nodes;

const LIGHTNESS: f64 = 0.70;
const CHROMA: f64 = 0.12;
pub(crate) const TINT_OPACITY: u8 = 10;
pub(crate) const ACCENT_INK: &str = "#ffffff";

pub(crate) fn hue(name: &str) -> u16 {
    let mut hash: u32 = 0x811c_9dc5;
    for unit in name.encode_utf16() {
        hash = (hash ^ u32::from(unit)).wrapping_mul(0x0100_0193);
    }
    (hash % 24) as u16 * 15
}

pub(crate) fn initials(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| c.is_whitespace() || matches!(c, '_' | '.' | '-'))
        .filter(|word| !word.is_empty())
        .collect();
    let picked: String = match words.as_slice() {
        [first, second, ..] => first
            .chars()
            .take(1)
            .chain(second.chars().take(1))
            .collect(),
        _ => name.chars().take(2).collect(),
    };
    picked.to_uppercase()
}

pub(crate) fn color(name: &str) -> String {
    let angle = f64::from(hue(name)).to_radians();
    let (a, b) = (CHROMA * angle.cos(), CHROMA * angle.sin());
    let l = (LIGHTNESS + 0.396_337_777_4 * a + 0.215_803_757_3 * b).powi(3);
    let m = (LIGHTNESS - 0.105_561_345_8 * a - 0.063_854_172_8 * b).powi(3);
    let s = (LIGHTNESS - 0.089_484_177_5 * a - 1.291_485_548 * b).powi(3);
    let [red, green, blue] = [
        4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s,
        -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s,
        -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701 * s,
    ]
    .map(srgb_byte);
    format!("#{red:02x}{green:02x}{blue:02x}")
}

fn srgb_byte(linear: f64) -> u8 {
    let c = linear.clamp(0.0, 1.0);
    let encoded = if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round() as u8
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Face {
    Owner,
    Root,
    Hue,
}

pub(crate) fn tile(name: &str, face: Face, size: u16) -> UiNode {
    let mut style = NodeStyle {
        width: Some(size),
        height: Some(size),
        radius: Some(size / 2),
        align: Some(Align::Center),
        justify: Some(Justify::Center),
        ..NodeStyle::default()
    };
    let children = match face {
        Face::Owner => {
            style.bg = Some(SurfaceBg::Accent);
            vec![face_icon("user", Some(ACCENT_INK), size)]
        }
        Face::Root => {
            style.bg = Some(SurfaceBg::Card);
            style.border = Some(BorderSide::All);
            vec![face_icon("box", None, size)]
        }
        Face::Hue => {
            let hue = color(name);
            let label = UiNode::RichText {
                value: initials(name),
                size: TextSize::Sm,
                tone: UiTone::Default,
                bold: true,
                mono: false,
                color: Some(hue.clone()),
                size_px: Some(size * 7 / 20),
                weight: None,
            };
            vec![tint(hue, size), label]
        }
    };
    nodes::boxed(style, children)
}

fn tint(hue: String, size: u16) -> UiNode {
    nodes::boxed(
        NodeStyle {
            width: Some(size),
            height: Some(size),
            radius: Some(size / 2),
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

fn face_icon(name: &str, color: Option<&str>, size: u16) -> UiNode {
    UiNode::Icon {
        name: name.to_owned(),
        size: Some(size / 2),
        tone: UiTone::Default,
        color: color.map(str::to_owned),
    }
}
