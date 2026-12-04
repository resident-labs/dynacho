use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use nacho_contracts::services;
use nacho_contracts::session::{GetEventsReq, GetEventsRes, SessionEvent};
use nacho_contracts::ui::{TextSize, UiNode, UiTone};

use super::{events, nodes};
use crate::host::{Host, call_json};

const EVENT_PAGE_LIMIT: usize = 1000;
const MAX_CACHED_SESSIONS: usize = 4;

type CachedSlot = Arc<Mutex<SessionEntry>>;

#[derive(Default)]
pub(crate) struct SessionEventsCache {
    entries: Mutex<VecDeque<(String, CachedSlot)>>,
}

impl SessionEventsCache {
    pub(crate) fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear();
    }

    fn get(&self, session_id: &str) -> Option<CachedSlot> {
        let mut entries = self.entries.lock().unwrap_or_else(|err| err.into_inner());
        let index = entries.iter().position(|(id, _)| id == session_id)?;
        let item = entries.remove(index)?;
        let entry = Arc::clone(&item.1);
        entries.push_back(item);
        Some(entry)
    }

    fn insert_if_absent(&self, session_id: &str, entry: SessionEntry) -> InsertOutcome {
        let mut entries = self.entries.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(index) = entries.iter().position(|(id, _)| id == session_id)
            && let Some(item) = entries.remove(index)
        {
            let existing = Arc::clone(&item.1);
            entries.push_back(item);
            return InsertOutcome::Existing(existing, entry);
        }
        while entries.len() >= MAX_CACHED_SESSIONS {
            entries.pop_front();
        }
        entries.push_back((session_id.to_owned(), Arc::new(Mutex::new(entry))));
        InsertOutcome::Inserted
    }
}

enum InsertOutcome {
    Inserted,
    Existing(CachedSlot, SessionEntry),
}

struct EventDelta {
    events: VecDeque<SessionEvent>,
    cursor: u64,
}

struct SessionEntry {
    cursor: u64,
    events: VecDeque<SessionEvent>,
}

pub(crate) struct HistoryView {
    pub(crate) nodes: Vec<UiNode>,
    pub(crate) last_error: Option<String>,
    pub(crate) empty_log: bool,
    pub(crate) refresh_notice: Option<UiNode>,
}

impl SessionEntry {
    fn empty() -> Self {
        Self {
            cursor: 0,
            events: VecDeque::new(),
        }
    }

    fn apply_delta(&mut self, delta: EventDelta) {
        if delta.events.is_empty() || delta.cursor <= self.cursor {
            return;
        }
        let cursor = self.cursor;
        let fresh: Vec<SessionEvent> = delta
            .events
            .into_iter()
            .filter(|event| event.seq > cursor)
            .collect();
        if fresh.is_empty() {
            return;
        }
        push_retained(&mut self.events, fresh);
        self.cursor = delta.cursor;
    }

    fn render_output(&mut self, place: &events::PostPlace<'_>, error: Option<&str>) -> HistoryView {
        if self.cursor == 0 {
            if let Some(message) = error {
                return HistoryView {
                    nodes: vec![read_error_card(message)],
                    last_error: None,
                    empty_log: false,
                    refresh_notice: None,
                };
            }
            return HistoryView {
                nodes: Vec::new(),
                last_error: None,
                empty_log: true,
                refresh_notice: None,
            };
        }
        let slice = self.events.make_contiguous();
        HistoryView {
            nodes: events::build(slice, place),
            last_error: events::last_error_message(slice),
            empty_log: false,
            refresh_notice: error.map(|_| refresh_error_notice()),
        }
    }
}

pub(crate) struct LoadedHistory {
    session_id: String,
    slot: Option<CachedSlot>,
    delta: EventDelta,
    error: Option<String>,
}

impl LoadedHistory {
    pub(crate) fn into_view(
        self,
        cache: &SessionEventsCache,
        place: &events::PostPlace<'_>,
    ) -> HistoryView {
        if let Some(slot) = self.slot {
            return commit_existing(&slot, self.delta, self.error.as_deref(), place);
        }
        if self.delta.events.is_empty()
            && let Some(message) = self.error.as_deref()
        {
            return fallback_or_error(cache, &self.session_id, message, place);
        }
        let mut entry = SessionEntry::empty();
        if !self.delta.events.is_empty() {
            entry.events = self.delta.events;
            entry.cursor = self.delta.cursor;
        }
        let out = entry.render_output(place, self.error.as_deref());
        match cache.insert_if_absent(&self.session_id, entry) {
            InsertOutcome::Inserted => out,
            InsertOutcome::Existing(existing, entry) => commit_existing(
                &existing,
                EventDelta {
                    events: entry.events,
                    cursor: entry.cursor,
                },
                self.error.as_deref(),
                place,
            ),
        }
    }
}

pub(crate) async fn load<H: Host + ?Sized>(
    cache: &SessionEventsCache,
    host: &H,
    session_id: &str,
) -> LoadedHistory {
    let slot = cache.get(session_id);
    let mut cursor = slot
        .as_ref()
        .map_or(0, |entry| entry.lock().unwrap_or_else(|e| e.into_inner()).cursor);
    let mut events = VecDeque::new();
    let mut error = None;

    loop {
        match fetch_events_page(host, session_id, cursor).await {
            Ok(page) if page.is_empty() => break,
            Ok(page) => match page_next_cursor(&page, session_id, cursor) {
                Some(next) => {
                    push_retained(&mut events, page);
                    cursor = next;
                }
                None => {
                    error = Some("Session event cursor did not advance.".to_owned());
                    break;
                }
            },
            Err(message) => {
                error = Some(message);
                break;
            }
        }
    }

    LoadedHistory {
        session_id: session_id.to_owned(),
        slot,
        delta: EventDelta { events, cursor },
        error,
    }
}

fn commit_existing(
    slot: &Mutex<SessionEntry>,
    delta: EventDelta,
    error: Option<&str>,
    place: &events::PostPlace<'_>,
) -> HistoryView {
    let mut guard = slot.lock().unwrap_or_else(|err| err.into_inner());
    guard.apply_delta(delta);
    guard.render_output(place, error)
}

fn fallback_or_error(
    cache: &SessionEventsCache,
    session_id: &str,
    message: &str,
    place: &events::PostPlace<'_>,
) -> HistoryView {
    if let Some(existing) = cache.get(session_id) {
        let mut guard = existing.lock().unwrap_or_else(|err| err.into_inner());
        return guard.render_output(place, Some(message));
    }
    HistoryView {
        nodes: vec![read_error_card(message)],
        last_error: None,
        empty_log: false,
        refresh_notice: None,
    }
}

async fn fetch_events_page<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    after_seq: u64,
) -> Result<Vec<SessionEvent>, String> {
    let request = GetEventsReq {
        session_id: session_id.to_owned(),
        after_seq,
        limit: Some(EVENT_PAGE_LIMIT),
    };
    call_json::<_, _, GetEventsRes>(host, services::SESSION, "get_events", &request)
        .await
        .map(|res| res.events)
        .map_err(|err| {
            if err.message.trim().is_empty() {
                "Failed to read session events.".to_owned()
            } else {
                err.message
            }
        })
}

fn page_next_cursor(page: &[SessionEvent], session_id: &str, cursor: u64) -> Option<u64> {
    let mut next = cursor;
    for event in page {
        if event.seq <= next {
            return None;
        }
        if !event.session_id.is_empty() && event.session_id != session_id {
            return None;
        }
        next = event.seq;
    }
    Some(next)
}

fn push_retained(retained: &mut VecDeque<SessionEvent>, page: Vec<SessionEvent>) {
    let evict = retained
        .len()
        .saturating_add(page.len())
        .saturating_sub(EVENT_PAGE_LIMIT);
    retained.drain(..evict.min(retained.len()));
    let skip = page.len().saturating_sub(EVENT_PAGE_LIMIT);
    retained.extend(page.into_iter().skip(skip));
}

fn read_error_card(message: &str) -> UiNode {
    UiNode::Card {
        title: Some("Couldn't load messages".to_owned()),
        tone: UiTone::Danger,
        children: vec![nodes::text(message, TextSize::Sm, UiTone::Danger)],
    }
}

fn refresh_error_notice() -> UiNode {
    nodes::text("Couldn't refresh messages", TextSize::Xs, UiTone::Danger)
}
