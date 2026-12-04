use dyna_room::render::frame_field;
use dyna_room::types::Surface;
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use serde_json::json;

use crate::host::{Host, call_void};

pub(crate) struct ClaimedPost {
    pub sender: String,
    pub surface: Surface,
    pub wake: bool,
}

pub(crate) fn wake_text(posts: &[ClaimedPost], direct: usize) -> String {
    let (source, count) = if direct > 0 {
        ("a queued steer".to_owned(), posts.len() + direct)
    } else if let Some(post) = posts.iter().find(|post| post.wake) {
        (
            format!(
                "{} from {}",
                surface_name(post.surface),
                frame_field(&post.sender)
            ),
            posts.len(),
        )
    } else {
        return "Woke for pending room input".to_owned();
    };
    match count.saturating_sub(1) {
        0 => format!("Woke for {source}"),
        1 => format!("Woke for {source} (+1 other input)"),
        n => format!("Woke for {source} (+{n} other inputs)"),
    }
}

fn surface_name(surface: Surface) -> &'static str {
    match surface {
        Surface::Dm => "a DM",
        Surface::Engine => "a system notice",
        Surface::Session => "a session brief or result",
        Surface::Card => "a card",
        Surface::Feed | Surface::Service => "a post",
    }
}

pub(crate) async fn steered<H: Host + ?Sized>(host: &H, session_id: &str, posts: Vec<ClaimedPost>) {
    for post in posts {
        append(
            host,
            session_id,
            format!(
                "Added to the running turn: post from {}",
                frame_field(&post.sender)
            ),
        )
        .await;
    }
}

pub(crate) async fn append<H: Host + ?Sized>(host: &H, session_id: &str, text: String) {
    let req = AppendEventReq {
        session_id: session_id.to_owned(),
        kind: "activity".to_owned(),
        payload: json!({ "text": text }),
    };
    let _ = call_void(host, services::SESSION, "append_event", &req).await;
}
