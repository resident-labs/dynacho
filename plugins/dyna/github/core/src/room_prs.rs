use std::collections::{BTreeMap, BTreeSet};

use crate::client::{GitHubClient, HttpTransport, header_value};
use crate::compare::{CompareContext, compare_pr, needs_read, reopens};
use crate::error::GitHubError;
use crate::feeds::{
    FEED_ROOM_RECOVERY, MAX_FEED_PAGES, Probe, ROOM_PR_CENSUS_FEED, RestItem, next_page,
};
use crate::time::parse_rfc3339_ms;
use crate::types::{
    FeedCursor, FeedItem, GitHubAction, GitHubFeed, GitHubItem, GitHubKind, Observed, PrChangeKind,
    PrState, PrSummary, RoomPrPass, RoomPrWatch, TrackedPr,
};

pub struct RoomPrsResult {
    pub passes: Vec<RoomPrPass>,
    pub degraded: Vec<String>,
}

pub struct RoomPrsInput<'a> {
    pub repo: &'a str,
    pub watches: &'a [RoomPrWatch],
    pub feeds: &'a BTreeMap<String, GitHubFeed>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CensusMode {
    Recovery,
    InProgress,
    Complete,
}

impl CensusMode {
    fn is_census(self) -> bool {
        matches!(self, Self::InProgress | Self::Complete)
    }
}

pub async fn poll_room_prs<T: HttpTransport>(
    client: &GitHubClient<T>,
    input: RoomPrsInput<'_>,
    probe: &mut Probe,
    observed: &mut BTreeMap<i64, Observed>,
) -> Result<RoomPrsResult, GitHubError> {
    if input.watches.is_empty() {
        return Ok(RoomPrsResult {
            passes: Vec::new(),
            degraded: Vec::new(),
        });
    }
    let now_ms = client.now_ms();
    let mut listed = probe.seen.clone();
    let mut degraded = Vec::new();
    let mode = run_room_list_phase(client, &input, probe, &mut listed, &mut degraded).await;
    let actions = group_actions(&probe.items);
    let numbers = collect_room_pr_numbers(
        input.watches,
        &listed,
        &probe.seen,
        &actions,
        (mode.is_census(), now_ms),
    );
    enrich_room_prs(client, input.repo, &numbers, observed, &mut degraded).await;
    let viewer = client.viewer();
    let passes = build_room_passes(
        input.watches,
        &numbers,
        &RoomPassData {
            listed: &listed,
            probe_seen: &probe.seen,
            actions: &actions,
            observed,
        },
        RoomPassContext {
            repo: input.repo,
            mode,
            degraded: !degraded.is_empty(),
            viewer: &viewer,
            now_ms,
        },
    );
    Ok(RoomPrsResult { passes, degraded })
}

async fn run_room_list_phase<T: HttpTransport>(
    client: &GitHubClient<T>,
    input: &RoomPrsInput<'_>,
    probe: &mut Probe,
    listed: &mut BTreeMap<i64, FeedItem>,
    degraded: &mut Vec<String>,
) -> CensusMode {
    let rooms = uncensused_rooms(input.watches);
    let (from_ms, progress_next) = recovery_window(input.feeds, probe.gap_from_ms);
    let census = !rooms.is_empty() && from_ms == 0;
    let next = walk_room_pr_list(
        client,
        WalkRoomParams {
            repo: input.repo,
            census,
            from_ms,
            rooms: &rooms,
            feeds: input.feeds,
            progress_next: &progress_next,
        },
        listed,
        degraded,
    )
    .await;
    let mode = if !census {
        CensusMode::Recovery
    } else if next.is_empty() {
        CensusMode::Complete
    } else {
        CensusMode::InProgress
    };
    record_room_pr_cursor(
        CursorUpdate {
            repo: input.repo,
            census,
            from_ms,
            next,
            rooms,
        },
        input.feeds,
        &mut probe.feeds,
    );
    mode
}

fn uncensused_rooms(watches: &[RoomPrWatch]) -> Vec<String> {
    let mut rooms: Vec<String> = watches
        .iter()
        .filter(|w| w.census_at == 0)
        .map(|w| w.room.clone())
        .collect();
    rooms.sort();
    rooms
}

fn recovery_window(feeds: &BTreeMap<String, GitHubFeed>, gap_from_ms: i64) -> (i64, String) {
    let mut progress = feeds
        .get(FEED_ROOM_RECOVERY)
        .map(|f| f.cursor.clone())
        .unwrap_or_default();
    let mut from_ms = progress.at_ms;
    if gap_from_ms != 0 && (from_ms == 0 || gap_from_ms < from_ms) {
        from_ms = gap_from_ms;
        progress.next_page.clear();
    }
    (from_ms, progress.next_page)
}

struct WalkRoomParams<'a> {
    repo: &'a str,
    census: bool,
    from_ms: i64,
    rooms: &'a [String],
    feeds: &'a BTreeMap<String, GitHubFeed>,
    progress_next: &'a str,
}

async fn walk_room_pr_list<T: HttpTransport>(
    client: &GitHubClient<T>,
    params: WalkRoomParams<'_>,
    listed: &mut BTreeMap<i64, FeedItem>,
    degraded: &mut Vec<String>,
) -> String {
    if !params.census && params.from_ms == 0 {
        return String::new();
    }
    let mut next = initial_room_list_url(&params);
    for page in 0..=MAX_FEED_PAGES {
        if next.is_empty() {
            break;
        }
        if page == MAX_FEED_PAGES {
            degraded.push(format!(
                "PR list: continuing next pass after {MAX_FEED_PAGES} pages"
            ));
            break;
        }
        let (headers, items) = match fetch_pr_list_page(client, &next).await {
            Ok(pair) => pair,
            Err(err) => {
                degraded.push(format!("PR list: {err}"));
                break;
            }
        };
        next = next_page(header_value(&headers, "Link").unwrap_or(""));
        if ingest_pr_list_page(items, params.census, params.from_ms, listed) {
            next.clear();
        }
    }
    next
}

fn initial_room_list_url(params: &WalkRoomParams<'_>) -> String {
    let state = if params.census { "open" } else { "all" };
    let mut next = params.progress_next.to_string();
    if params.census {
        let saved = params.feeds.get(ROOM_PR_CENSUS_FEED).map(|f| &f.cursor);
        if saved.is_some_and(|s| s.census_rooms == params.rooms) {
            next = saved.map_or_else(String::new, |s| s.next_page.clone());
        } else {
            next.clear();
        }
    }
    if next.is_empty() {
        format!(
            "/repos/{}/pulls?state={state}&sort=updated&direction=desc&per_page=30",
            params.repo
        )
    } else {
        next
    }
}

fn ingest_pr_list_page(
    items: Vec<RestItem>,
    census: bool,
    from_ms: i64,
    listed: &mut BTreeMap<i64, FeedItem>,
) -> bool {
    for item in items {
        let updated_ms = parse_rfc3339_ms(&item.updated_at).unwrap_or(0);
        if !census && updated_ms < from_ms {
            return true;
        }
        if !listed.contains_key(&item.number) {
            let mut f = item.feed_item();
            f.kind = GitHubKind::Pr;
            listed.insert(f.number, f);
        }
    }
    false
}

async fn fetch_pr_list_page<T: HttpTransport>(
    client: &GitHubClient<T>,
    path: &str,
) -> Result<(BTreeMap<String, String>, Vec<RestItem>), GitHubError> {
    let (headers, data) = client.get(path, "").await?;
    let data = data.unwrap_or_default();
    let items: Vec<RestItem> =
        serde_json::from_slice(&data).map_err(|e| GitHubError::Decode(e.to_string()))?;
    Ok((headers, items))
}

struct CursorUpdate<'a> {
    repo: &'a str,
    census: bool,
    from_ms: i64,
    next: String,
    rooms: Vec<String>,
}

fn record_room_pr_cursor(
    mut update: CursorUpdate<'_>,
    feeds: &BTreeMap<String, GitHubFeed>,
    out: &mut Vec<GitHubFeed>,
) {
    if update.census {
        let saved = feeds.get(ROOM_PR_CENSUS_FEED).map(|f| &f.cursor);
        if update.next.is_empty() {
            update.rooms.clear();
        }
        let same = saved
            .is_some_and(|s| s.next_page == update.next && s.census_rooms == update.rooms);
        if !same {
            out.push(GitHubFeed {
                repo: update.repo.to_string(),
                feed: ROOM_PR_CENSUS_FEED.to_string(),
                etag: String::new(),
                cursor: FeedCursor {
                    next_page: update.next,
                    census_rooms: update.rooms,
                    ..FeedCursor::default()
                },
            });
        }
        return;
    }
    if update.next.is_empty() {
        update.from_ms = 0;
    }
    let saved = feeds.get(FEED_ROOM_RECOVERY).map(|f| &f.cursor);
    let same = saved.is_some_and(|s| s.next_page == update.next && s.at_ms == update.from_ms);
    if !same {
        out.push(GitHubFeed {
            repo: update.repo.to_string(),
            feed: FEED_ROOM_RECOVERY.to_string(),
            etag: String::new(),
            cursor: FeedCursor {
                at_ms: update.from_ms,
                next_page: update.next,
                ..FeedCursor::default()
            },
        });
    }
}

fn group_actions(items: &[GitHubItem]) -> BTreeMap<i64, Vec<GitHubItem>> {
    let mut actions: BTreeMap<i64, Vec<GitHubItem>> = BTreeMap::new();
    for item in items {
        actions.entry(item.number).or_default().push(item.clone());
    }
    actions
}

fn collect_room_pr_numbers(
    watches: &[RoomPrWatch],
    listed: &BTreeMap<i64, FeedItem>,
    probe_seen: &BTreeMap<i64, FeedItem>,
    actions: &BTreeMap<i64, Vec<GitHubItem>>,
    opts: (bool, i64),
) -> BTreeSet<i64> {
    let (census, now_ms) = opts;
    let mut numbers = BTreeSet::new();
    for watch in watches {
        for (&n, row) in &watch.rows {
            let item_actions = actions.get(&n).map_or(&[][..], Vec::as_slice);
            let active = row.pr.state == PrState::Open || reopens(item_actions);
            let touched =
                listed.contains_key(&n) || !item_actions.is_empty() || needs_read(row, now_ms);
            if active && touched {
                numbers.insert(n);
            }
        }
        for (&n, f) in listed {
            if f.kind == GitHubKind::Pr
                && (watch.census_at == 0 || !census || probe_seen.contains_key(&n))
                && !watch.rows.contains_key(&n)
                && f.state == "open"
            {
                numbers.insert(n);
            }
        }
    }
    numbers
}

async fn enrich_room_prs<T: HttpTransport>(
    client: &GitHubClient<T>,
    repo: &str,
    numbers: &BTreeSet<i64>,
    observed: &mut BTreeMap<i64, Observed>,
    degraded: &mut Vec<String>,
) {
    let ns: Vec<i64> = numbers
        .iter()
        .copied()
        .filter(|n| !observed.contains_key(n))
        .collect();
    for batch in ns.chunks(10) {
        match client.read(repo, batch).await {
            Ok(extra) => observed.extend(extra),
            Err(err) => {
                degraded.push(format!("PR details: {err}"));
                break;
            }
        }
    }
}

struct RoomPassData<'a> {
    listed: &'a BTreeMap<i64, FeedItem>,
    probe_seen: &'a BTreeMap<i64, FeedItem>,
    actions: &'a BTreeMap<i64, Vec<GitHubItem>>,
    observed: &'a BTreeMap<i64, Observed>,
}

struct RoomPassContext<'a> {
    repo: &'a str,
    mode: CensusMode,
    degraded: bool,
    viewer: &'a str,
    now_ms: i64,
}

fn build_room_passes(
    watches: &[RoomPrWatch],
    numbers: &BTreeSet<i64>,
    data: &RoomPassData<'_>,
    ctx: RoomPassContext<'_>,
) -> Vec<RoomPrPass> {
    let mut passes = Vec::with_capacity(watches.len());
    for watch in watches {
        passes.push(build_one_room_pass(watch, numbers, data, &ctx));
    }
    passes
}

fn build_one_room_pass(
    watch: &RoomPrWatch,
    numbers: &BTreeSet<i64>,
    data: &RoomPassData<'_>,
    ctx: &RoomPassContext<'_>,
) -> RoomPrPass {
    let initialized = watch.census_at != 0;
    let mut pass = RoomPrPass {
        room: watch.room.clone(),
        repo: ctx.repo.to_string(),
        census_complete: !initialized && ctx.mode == CensusMode::Complete,
        rows: Vec::new(),
        changes: Vec::new(),
    };
    for &n in numbers {
        let item_actions = data.actions.get(&n).map_or(&[][..], Vec::as_slice);
        let Some((row, exists)) = resolve_watch_row(watch, n, item_actions, data, ctx) else {
            continue;
        };
        let (mut update, mut changed) = compare_pr(
            &row,
            item_actions,
            data.listed.get(&n),
            data.observed.get(&n),
            CompareContext {
                viewer: ctx.viewer,
                now_ms: ctx.now_ms,
            },
        );
        if !data.observed.contains_key(&n)
            && ctx.degraded
            && update.pr.state == PrState::Open
            && !update.meta.recheck
        {
            update.meta.recheck = true;
            changed = true;
        }
        if !changed {
            continue;
        }
        pass.rows.push(TrackedPr {
            pr: update.pr,
            head_repo: update.head_repo,
            head_branch: update.head_branch,
            ci_told: update.ci_told,
            seen_reviews: update.seen_reviews,
            own_wake_at: update.own_wake_at,
            meta_wake_at: update.meta_wake_at,
            meta: update.meta,
            ..TrackedPr::default()
        });
        if let Some(mut change) = update.change {
            if !exists {
                change.kinds.push(PrChangeKind::Opened);
            }
            pass.changes.push(change);
        }
    }
    pass
}

fn resolve_watch_row(
    watch: &RoomPrWatch,
    number: i64,
    item_actions: &[GitHubItem],
    data: &RoomPassData<'_>,
    ctx: &RoomPassContext<'_>,
) -> Option<(TrackedPr, bool)> {
    if let Some(existing) = watch.rows.get(&number) {
        return Some((existing.clone(), true));
    }
    let f = data.listed.get(&number)?;
    let initialized = watch.census_at != 0;
    if f.kind != GitHubKind::Pr
        || f.state != "open"
        || (initialized && ctx.mode.is_census() && !data.probe_seen.contains_key(&number))
    {
        return None;
    }
    let opened = item_actions
        .iter()
        .any(|item| item.action == GitHubAction::Opened);
    let fresh = TrackedPr {
        pr: PrSummary {
            repo: ctx.repo.to_string(),
            number,
            state: PrState::Open,
            ..PrSummary::default()
        },
        baseline: !initialized && !opened,
        ..TrackedPr::default()
    };
    Some((fresh, false))
}
