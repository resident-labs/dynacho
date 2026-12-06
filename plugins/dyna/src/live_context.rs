use dyna_room::time::civil_from_days;
use dyna_room::types::SessionState;

use crate::host::{Host, HostError};
use crate::models::RoomTree;
use crate::resp;
use crate::wake::compute_waits;

pub(crate) async fn render_live_context<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    session_id: &str,
    turn_started: Option<String>,
) -> Result<String, HostError> {
    if room_tree
        .sessions
        .get(session_id)
        .is_some_and(|s| s.behavior.isolated_context)
    {
        return Ok(String::new());
    }
    let mut sections = Vec::new();
    if let Some(contacts) = format_contacts(room_tree, session_id) {
        sections.push(contacts);
    }
    let holds = resp::list_holds(host, session_id).await?;
    if !holds.is_empty() {
        let labels: Vec<String> = holds
            .iter()
            .map(|h| {
                if h.label.is_empty() {
                    h.id.clone()
                } else {
                    format!("{} ({})", h.id, h.label)
                }
            })
            .collect();
        sections.push(format!("Holds: {}", labels.join(", ")));
    }
    if turn_started.is_none() {
        let waits = compute_waits(host, room_tree).await?;
        if let Some(wait) = waits.get(session_id) {
            sections.push(format!("Waiting: {}", wait.label()));
        }
    }
    sections.extend(turn_started);
    Ok(sections.join("\n"))
}

pub(crate) fn turn_started(started_at_ms: i64, offset_minutes: i32) -> String {
    let secs = started_at_ms.div_euclid(1000);
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let utc = secs.rem_euclid(86_400) / 60;
    let owner = (secs + i64::from(offset_minutes) * 60).rem_euclid(86_400) / 60;
    format!(
        "Turn started: {year:04}-{month:02}-{day:02} {:02}:{:02} UTC ({:02}:{:02} owner time).",
        utc / 60,
        utc % 60,
        owner / 60,
        owner % 60
    )
}

fn format_contacts(room_tree: &RoomTree, session_id: &str) -> Option<String> {
    let me = room_tree.sessions.get(session_id)?;
    let parent_name = me
        .parent
        .as_deref()
        .and_then(|pid| room_tree.sessions.get(pid))
        .map(|p| p.name.as_str())
        .unwrap_or("owner");
    let children: Vec<&str> = room_tree
        .sessions
        .values()
        .filter(|s| s.state != SessionState::Closed && s.parent.as_deref() == Some(session_id))
        .map(|s| s.name.as_str())
        .collect();
    if children.is_empty() {
        Some(format!("Contacts: you={}, parent={parent_name}", me.name))
    } else {
        Some(format!(
            "Contacts: you={}, parent={parent_name}, children={}",
            me.name,
            children.join(", ")
        ))
    }
}
