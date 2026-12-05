use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use dyna_room::handoff::HANDOFF_MARKS_PAGE;
use dyna_room::input_provenance::{INPUT_PROVENANCE_PAGE, InputProvenance};
use nacho_contracts::services;
use nacho_contracts::session::{GetEventsReq, GetEventsRes, SessionEvent};
use nacho_contracts::ui::{TextSize, UiNode, UiTone};

use super::{events, nodes};
use crate::host::{Host, call_json};
use crate::rooms;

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
    marks: BTreeMap<u64, usize>,
    provenance: BTreeMap<u64, InputProvenance>,
    prov_cursor: u64,
}

struct SessionEntry {
    cursor: u64,
    events: VecDeque<SessionEvent>,
    handoff_marks: BTreeMap<u64, usize>,
    prov_cursor: u64,
    input_provenance: BTreeMap<u64, InputProvenance>,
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
            handoff_marks: BTreeMap::new(),
            prov_cursor: 0,
            input_provenance: BTreeMap::new(),
        }
    }

    fn apply_delta(&mut self, delta: EventDelta) {
        if !delta.events.is_empty() && delta.cursor > self.cursor {
            let cursor = self.cursor;
            let fresh: Vec<SessionEvent> = delta
                .events
                .into_iter()
                .filter(|event| event.seq > cursor)
                .collect();
            if !fresh.is_empty() {
                push_retained(&mut self.events, fresh);
                self.cursor = delta.cursor;
            }
        }
        self.apply_marks(delta.marks);
        self.apply_provenance(delta.provenance, delta.prov_cursor);
    }

    fn apply_marks(&mut self, marks: BTreeMap<u64, usize>) {
        self.handoff_marks.extend(marks);
        if let Some(first) = self.events.front() {
            let min_seq = first.seq;
            self.handoff_marks.retain(|&seq, _| seq >= min_seq);
        } else {
            self.handoff_marks.clear();
        }
    }

    fn apply_provenance(&mut self, provenance: BTreeMap<u64, InputProvenance>, prov_cursor: u64) {
        self.prov_cursor = self.prov_cursor.max(prov_cursor);
        self.input_provenance.extend(provenance);
        if let Some(first) = self.events.front() {
            let min_seq = first.seq;
            self.input_provenance.retain(|&seq, _| seq >= min_seq);
        }
    }

    fn render_output(
        &mut self,
        place: &events::PostPlace<'_>,
        error: Option<&str>,
        keep_trailing_open: bool,
    ) -> HistoryView {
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
            nodes: events::build(
                slice,
                &self.handoff_marks,
                &self.input_provenance,
                place,
                keep_trailing_open,
            ),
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
        keep_trailing_open: bool,
    ) -> HistoryView {
        if let Some(slot) = self.slot {
            return commit_existing(
                &slot,
                self.delta,
                self.error.as_deref(),
                place,
                keep_trailing_open,
            );
        }
        if self.delta.events.is_empty()
            && let Some(message) = self.error.as_deref()
        {
            return fallback_or_error(cache, &self.session_id, message, place, keep_trailing_open);
        }
        let mut entry = SessionEntry::empty();
        entry.apply_delta(self.delta);
        let out = entry.render_output(place, self.error.as_deref(), keep_trailing_open);
        match cache.insert_if_absent(&self.session_id, entry) {
            InsertOutcome::Inserted => out,
            InsertOutcome::Existing(existing, entry) => commit_existing(
                &existing,
                EventDelta {
                    events: entry.events,
                    cursor: entry.cursor,
                    marks: entry.handoff_marks,
                    provenance: entry.input_provenance,
                    prov_cursor: entry.prov_cursor,
                },
                self.error.as_deref(),
                place,
                keep_trailing_open,
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn loaded_provenance_seqs(&self) -> Vec<u64> {
        self.delta.provenance.keys().copied().collect()
    }

    #[cfg(test)]
    pub(crate) fn loaded_prov_cursor(&self) -> u64 {
        self.delta.prov_cursor
    }
}

pub(crate) async fn load<H: Host + ?Sized>(
    cache: &SessionEventsCache,
    host: &H,
    session_id: &str,
) -> LoadedHistory {
    let slot = cache.get(session_id);
    let (mut cursor, initial_prov_cursor) = slot.as_ref().map_or((0, 0), |entry| {
        let guard = entry.lock().unwrap_or_else(|e| e.into_inner());
        (guard.cursor, guard.prov_cursor)
    });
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

    let missing = missing_candidate_seqs(slot.as_ref(), &events);
    let marks = fetch_handoff_markers(host, session_id, &missing).await;
    let min_seq = min_retained_seq(slot.as_ref(), &events);
    let (provenance, prov_cursor) =
        fetch_input_provenance(host, session_id, initial_prov_cursor, min_seq).await;

    LoadedHistory {
        session_id: session_id.to_owned(),
        slot,
        delta: EventDelta {
            events,
            cursor,
            marks,
            provenance,
            prov_cursor,
        },
        error,
    }
}

fn missing_candidate_seqs(slot: Option<&CachedSlot>, delta: &VecDeque<SessionEvent>) -> Vec<u64> {
    let mut missing = Vec::new();
    if let Some(slot) = slot {
        let guard = slot.lock().unwrap_or_else(|err| err.into_inner());
        let fresh_count = delta.iter().filter(|e| e.seq > guard.cursor).count();
        let evict = guard
            .events
            .len()
            .saturating_add(fresh_count)
            .saturating_sub(EVENT_PAGE_LIMIT);
        for event in guard.events.iter().skip(evict) {
            if events::is_handoff_candidate(event) && !guard.handoff_marks.contains_key(&event.seq)
            {
                missing.push(event.seq);
            }
        }
        for event in delta {
            if event.seq > guard.cursor
                && events::is_handoff_candidate(event)
                && !guard.handoff_marks.contains_key(&event.seq)
            {
                missing.push(event.seq);
            }
        }
        return missing;
    }
    for event in delta {
        if events::is_handoff_candidate(event) {
            missing.push(event.seq);
        }
    }
    missing
}

async fn fetch_handoff_markers<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    candidate_seqs: &[u64],
) -> BTreeMap<u64, usize> {
    let mut marks = BTreeMap::new();
    for chunk in candidate_seqs.chunks(HANDOFF_MARKS_PAGE) {
        let Ok(res) = rooms::get_handoff_markers(host, session_id, chunk).await else {
            continue;
        };
        for mark in res.marks {
            if chunk.contains(&mark.seq) {
                marks.insert(mark.seq, mark.prefix_bytes);
            }
        }
    }
    marks
}

fn min_retained_seq(slot: Option<&CachedSlot>, delta: &VecDeque<SessionEvent>) -> Option<u64> {
    if let Some(slot) = slot {
        let guard = slot.lock().unwrap_or_else(|err| err.into_inner());
        let fresh_count = delta.iter().filter(|e| e.seq > guard.cursor).count();
        let evict = guard
            .events
            .len()
            .saturating_add(fresh_count)
            .saturating_sub(EVENT_PAGE_LIMIT);
        if let Some(first) = guard.events.get(evict) {
            return Some(first.seq);
        }
        let skip = fresh_count.saturating_sub(EVENT_PAGE_LIMIT);
        return delta
            .iter()
            .filter(|e| e.seq > guard.cursor)
            .nth(skip)
            .map(|e| e.seq);
    }
    delta.front().map(|e| e.seq)
}

async fn fetch_input_provenance<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    after_mark_seq: u64,
    min_retained_seq: Option<u64>,
) -> (BTreeMap<u64, InputProvenance>, u64) {
    let mut marks = BTreeMap::new();
    let mut cursor = after_mark_seq;
    loop {
        let Ok(res) =
            rooms::get_input_provenance(host, session_id, cursor, Some(INPUT_PROVENANCE_PAGE))
                .await
        else {
            break;
        };
        if res.next_cursor <= cursor {
            break;
        }
        for mark in res.marks {
            if min_retained_seq.is_none_or(|min_seq| mark.seq >= min_seq) {
                marks.insert(mark.seq, mark);
            }
        }
        cursor = res.next_cursor;
    }
    (marks, cursor)
}

fn commit_existing(
    slot: &Mutex<SessionEntry>,
    delta: EventDelta,
    error: Option<&str>,
    place: &events::PostPlace<'_>,
    keep_trailing_open: bool,
) -> HistoryView {
    let mut guard = slot.lock().unwrap_or_else(|err| err.into_inner());
    guard.apply_delta(delta);
    guard.render_output(place, error, keep_trailing_open)
}

fn fallback_or_error(
    cache: &SessionEventsCache,
    session_id: &str,
    message: &str,
    place: &events::PostPlace<'_>,
    keep_trailing_open: bool,
) -> HistoryView {
    if let Some(existing) = cache.get(session_id) {
        let mut guard = existing.lock().unwrap_or_else(|err| err.into_inner());
        return guard.render_output(place, Some(message), keep_trailing_open);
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
