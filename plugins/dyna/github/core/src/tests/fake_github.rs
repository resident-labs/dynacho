use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::client::{BoxFuture, GitHubClient, HttpRequest, HttpResponse, HttpTransport, header_value};
use crate::error::GitHubError;
use crate::time::{SECOND_MS, format_rfc3339_ms, ymd_ms};

pub const FAKE_TOKEN: &str = "fake-github-token";
const PAGE_SIZE: usize = 100;

#[derive(Clone, Default)]
pub struct FakeComment {
    pub id: i64,
    pub author: String,
    pub body: String,
    pub state: String,
    pub at_ms: i64,
    pub edited_ms: i64,
    pub inline: Vec<FakeComment>,
}

#[derive(Clone, Default)]
pub struct FakeMeta {
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub milestone: String,
    pub body: String,
    pub reopens: usize,
}

#[derive(Clone, Default)]
pub struct FakeCheck {
    pub name: String,
    pub conclusion: String,
    pub status: String,
    pub status_context: bool,
    pub url: String,
    pub event: String,
}

#[derive(Clone, Default)]
pub struct FakeSuite {
    pub status: String,
    pub conclusion: String,
    pub app: String,
    pub created_at_ms: i64,
    pub runs: usize,
    pub workflow: String,
    pub event: String,
}

#[derive(Clone, Default)]
pub struct FakeCommit {
    pub suites: Vec<FakeSuite>,
    pub suite_total: usize,
    pub rollup: String,
    pub checks: Vec<FakeCheck>,
    pub total: usize,
}

#[derive(Clone, Default)]
pub struct FakePull {
    pub repo: String,
    pub number: i64,
    pub title: String,
    pub author: String,
    pub draft: bool,
    pub state: String,
    pub head: String,
    pub head_repo: String,
    pub head_branch: String,
    pub mergeable: String,
    pub merge_state: String,
    pub review_decision: String,
    pub latest_reviews: Vec<String>,
    pub suites: Vec<FakeSuite>,
    pub suite_total: usize,
    pub rollup: String,
    pub failed_checks: Vec<String>,
    pub no_checks: bool,
    pub checks: Option<Vec<FakeCheck>>,
    pub total: usize,
    pub rollup_head: String,
    pub reviews: Vec<FakeComment>,
    pub comments: Vec<FakeComment>,
    pub meta: FakeMeta,
    pub reviewers: Vec<String>,
}

#[derive(Clone, Default)]
pub struct FakeIssue {
    pub repo: String,
    pub number: i64,
    pub title: String,
    pub author: String,
    pub state: String,
    pub comments: Vec<FakeComment>,
    pub meta: FakeMeta,
}

#[derive(Clone)]
struct Listed {
    number: i64,
    created_ms: i64,
    updated_ms: i64,
}

#[derive(Clone)]
struct StoredEvent {
    id: i64,
    name: String,
    actor: String,
    number: i64,
    at_ms: i64,
    extra: Map<String, Value>,
    held: bool,
}

#[derive(Clone)]
struct StoredComment {
    id: i64,
    number: i64,
    user: String,
    body: String,
    created_ms: i64,
    updated_ms: i64,
    held: bool,
}

struct ServerState {
    viewer: String,
    limit: i64,
    remaining: i64,
    reset_ms: i64,
    retry_after: i64,
    poll_interval: i64,
    clock_ms: i64,
    client_now_ms: i64,
    next_id: i64,
    holding: bool,
    mains: BTreeMap<String, String>,
    commits: BTreeMap<String, FakeCommit>,
    pulls: BTreeMap<String, FakePull>,
    issues: BTreeMap<String, FakeIssue>,
    items: BTreeMap<String, Vec<Listed>>,
    events: BTreeMap<String, Vec<StoredEvent>>,
    comments: BTreeMap<String, Vec<StoredComment>>,
    review_comments: BTreeMap<String, Vec<StoredComment>>,
    hidden: BTreeSet<String>,
    graphql: usize,
    rest: usize,
    not_modified: usize,
    sent_etags: Vec<String>,
    sizes: Vec<usize>,
    head_sizes: Vec<usize>,
}

impl ServerState {
    fn new() -> Self {
        Self {
            viewer: "owner-account".to_string(),
            limit: 5000,
            remaining: 5000,
            reset_ms: (1i64 << 31) * SECOND_MS,
            retry_after: 0,
            poll_interval: 0,
            clock_ms: ymd_ms(2026, 10, 1, 0, 0),
            client_now_ms: ymd_ms(2026, 11, 1, 12, 0),
            next_id: 1000,
            holding: false,
            mains: BTreeMap::new(),
            commits: BTreeMap::new(),
            pulls: BTreeMap::new(),
            issues: BTreeMap::new(),
            items: BTreeMap::new(),
            events: BTreeMap::new(),
            comments: BTreeMap::new(),
            review_comments: BTreeMap::new(),
            hidden: BTreeSet::new(),
            graphql: 0,
            rest: 0,
            not_modified: 0,
            sent_etags: Vec::new(),
            sizes: Vec::new(),
            head_sizes: Vec::new(),
        }
    }

    fn tick(&mut self) -> i64 {
        self.clock_ms += SECOND_MS;
        self.clock_ms
    }

    fn next_id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }

    fn open(&mut self, repo: &str, number: i64) {
        let at = self.tick();
        self.items
            .entry(repo.to_string())
            .or_default()
            .push(Listed {
                number,
                created_ms: at,
                updated_ms: at,
            });
    }

    fn touch(&mut self, repo: &str, number: i64) {
        let at = self.tick();
        if let Some(list) = self.items.get_mut(repo) {
            for item in list {
                if item.number == number {
                    item.updated_ms = at;
                }
            }
        }
    }

    fn emit(&mut self, item: (&str, i64), name: &str, actor: &str, extra: Map<String, Value>) {
        let (repo, number) = item;
        let id = self.next_id();
        let at = self.tick();
        let held = self.holding;
        self.events
            .entry(repo.to_string())
            .or_default()
            .push(StoredEvent {
                id,
                name: name.to_string(),
                actor: actor.to_string(),
                number,
                at_ms: at,
                extra,
                held,
            });
    }

    fn comment_feed(
        &mut self,
        repo: &str,
        number: i64,
        before_len: usize,
        after: &[FakeComment],
    ) -> bool {
        for item in &after[before_len..] {
            let at = self.tick();
            let held = self.holding;
            self.comments
                .entry(repo.to_string())
                .or_default()
                .push(StoredComment {
                    id: item.id,
                    number,
                    user: item.author.clone(),
                    body: item.body.clone(),
                    created_ms: at,
                    updated_ms: at,
                    held,
                });
        }
        after.len() > before_len
    }

    fn meta_events(
        &mut self,
        target: (&str, i64, &str),
        before: (&FakeMeta, &str),
        after: (&FakeMeta, &str),
    ) -> bool {
        let (before_meta, old_title) = before;
        let (after_meta, title) = after;
        let mut moved = self.label_and_assignee_events(target, before_meta, after_meta);
        moved = self.milestone_and_title_events(target, (before_meta, old_title), (after_meta, title))
            || moved;
        moved || before_meta.body != after_meta.body
    }

    fn label_and_assignee_events(
        &mut self,
        target: (&str, i64, &str),
        before: &FakeMeta,
        after: &FakeMeta,
    ) -> bool {
        let (repo, number, actor) = target;
        let mut moved = false;
        for label in &after.labels {
            if !before.labels.contains(label) {
                moved = true;
                let mut extra = Map::new();
                extra.insert("label".to_string(), json!({ "name": label }));
                self.emit((repo, number), "labeled", actor, extra);
            }
        }
        for label in &before.labels {
            if !after.labels.contains(label) {
                moved = true;
                let mut extra = Map::new();
                extra.insert("label".to_string(), json!({ "name": label }));
                self.emit((repo, number), "unlabeled", actor, extra);
            }
        }
        for login in &after.assignees {
            if !before.assignees.contains(login) {
                moved = true;
                let mut extra = Map::new();
                extra.insert("assignee".to_string(), user_val(login));
                extra.insert("assigner".to_string(), user_val(actor));
                self.emit((repo, number), "assigned", login, extra);
            }
        }
        for login in &before.assignees {
            if !after.assignees.contains(login) {
                moved = true;
                let mut extra = Map::new();
                extra.insert("assignee".to_string(), user_val(login));
                extra.insert("assigner".to_string(), user_val(actor));
                self.emit((repo, number), "unassigned", login, extra);
            }
        }
        moved
    }

    fn milestone_and_title_events(
        &mut self,
        target: (&str, i64, &str),
        before: (&FakeMeta, &str),
        after: (&FakeMeta, &str),
    ) -> bool {
        let (repo, number, actor) = target;
        let (before_meta, old_title) = before;
        let (after_meta, title) = after;
        let mut moved = false;
        if before_meta.milestone != after_meta.milestone {
            if !before_meta.milestone.is_empty() {
                moved = true;
                let mut extra = Map::new();
                extra.insert(
                    "milestone".to_string(),
                    json!({ "title": before_meta.milestone }),
                );
                self.emit((repo, number), "demilestoned", actor, extra);
            }
            if !after_meta.milestone.is_empty() {
                moved = true;
                let mut extra = Map::new();
                extra.insert(
                    "milestone".to_string(),
                    json!({ "title": after_meta.milestone }),
                );
                self.emit((repo, number), "milestoned", actor, extra);
            }
        }
        if old_title != title {
            moved = true;
            let mut extra = Map::new();
            extra.insert(
                "rename".to_string(),
                json!({ "from": old_title, "to": title }),
            );
            self.emit((repo, number), "renamed", actor, extra);
        }
        for _ in 0..after_meta.reopens.saturating_sub(before_meta.reopens) {
            moved = true;
            self.emit((repo, number), "closed", actor, Map::new());
            self.emit((repo, number), "reopened", actor, Map::new());
        }
        moved
    }
}

pub struct FakeGitHub {
    state: Mutex<ServerState>,
}

impl FakeGitHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ServerState::new()),
        })
    }

    pub fn client(self: &Arc<Self>) -> GitHubClient<Arc<Self>> {
        GitHubClient::new(FAKE_TOKEN, Arc::clone(self))
    }

    pub fn now_ms(&self) -> i64 {
        self.state.lock().unwrap().client_now_ms
    }

    pub fn advance_clock(&self, delta_ms: i64) {
        self.state.lock().unwrap().client_now_ms += delta_ms;
    }

    pub fn sleep(&self, delta_ms: i64) {
        self.state.lock().unwrap().clock_ms += delta_ms;
    }

    pub fn add(&self, mut pull: FakePull) {
        let mut s = self.state.lock().unwrap();
        if pull.state.is_empty() {
            pull.state = "OPEN".to_string();
        }
        if pull.author.is_empty() {
            pull.author = s.viewer.clone();
        }
        if pull.head.is_empty() {
            pull.head = "head1".to_string();
        }
        if pull.head_repo.is_empty() {
            pull.head_repo = pull.repo.clone();
        }
        if pull.mergeable.is_empty() {
            pull.mergeable = "MERGEABLE".to_string();
            pull.merge_state = "CLEAN".to_string();
        }
        if pull.title.is_empty() {
            pull.title = format!("PR {}", pull.number);
        }
        let repo = pull.repo.clone();
        let number = pull.number;
        let comments = pull.comments.clone();
        s.pulls.insert(pr_key(&repo, number), pull);
        s.open(&repo, number);
        s.comment_feed(&repo, number, 0, &comments);
    }

    pub fn edit(&self, repo: &str, number: i64, change: impl FnOnce(&mut FakePull)) {
        self.edit_as("", repo, number, change);
    }

    pub fn edit_as(&self, actor: &str, repo: &str, number: i64, change: impl FnOnce(&mut FakePull)) {
        let mut s = self.state.lock().unwrap();
        let actor = if actor.is_empty() {
            s.viewer.clone()
        } else {
            actor.to_string()
        };
        let key = pr_key(repo, number);
        let before = s.pulls.get(&key).unwrap().clone();
        let pull = s.pulls.get_mut(&key).unwrap();
        change(pull);
        let after = pull.clone();
        let mut moved = s.meta_events(
            (repo, number, &actor),
            (&before.meta, &before.title),
            (&after.meta, &after.title),
        );
        moved = apply_pull_edit_events(&mut s, (repo, number, &actor), &before, &after) || moved;
        if moved
            || before.head != after.head
            || before.review_decision != after.review_decision
            || before.latest_reviews != after.latest_reviews
        {
            s.touch(repo, number);
        }
    }

    pub fn add_issue(&self, mut issue: FakeIssue) {
        let mut s = self.state.lock().unwrap();
        if issue.state.is_empty() {
            issue.state = "OPEN".to_string();
        }
        if issue.author.is_empty() {
            issue.author = s.viewer.clone();
        }
        if issue.title.is_empty() {
            issue.title = format!("Issue {}", issue.number);
        }
        let repo = issue.repo.clone();
        let number = issue.number;
        let comments = issue.comments.clone();
        s.issues.insert(pr_key(&repo, number), issue);
        s.open(&repo, number);
        s.comment_feed(&repo, number, 0, &comments);
    }

    pub fn edit_issue_as(
        &self,
        actor: &str,
        repo: &str,
        number: i64,
        change: impl FnOnce(&mut FakeIssue),
    ) {
        let mut s = self.state.lock().unwrap();
        let actor = if actor.is_empty() {
            s.viewer.clone()
        } else {
            actor.to_string()
        };
        let key = pr_key(repo, number);
        let before = s.issues.get(&key).unwrap().clone();
        let issue = s.issues.get_mut(&key).unwrap();
        change(issue);
        let after = issue.clone();
        let mut moved = s.meta_events(
            (repo, number, &actor),
            (&before.meta, &before.title),
            (&after.meta, &after.title),
        );
        if before.state != after.state {
            moved = true;
            let ev = if after.state == "CLOSED" {
                "closed"
            } else {
                "reopened"
            };
            s.emit((repo, number), ev, &actor, Map::new());
        }
        if s.comment_feed(repo, number, before.comments.len(), &after.comments) || moved {
            s.touch(repo, number);
        }
    }

    pub fn edit_comment(&self, repo: &str, id: i64, body: &str) {
        let mut s = self.state.lock().unwrap();
        let at = s.tick();
        if let Some(list) = s.comments.get_mut(repo) {
            for item in list {
                if item.id == id {
                    item.body = body.to_string();
                    item.updated_ms = at;
                }
            }
        }
    }

    pub fn mention(&self, repo: &str, number: i64, login: &str) {
        self.state
            .lock()
            .unwrap()
            .emit((repo, number), "mentioned", login, Map::new());
    }

    pub fn hold(&self) {
        self.state.lock().unwrap().holding = true;
    }

    pub fn release(&self) {
        let mut s = self.state.lock().unwrap();
        s.holding = false;
        for list in s.events.values_mut() {
            for item in list {
                item.held = false;
            }
        }
        for list in s.comments.values_mut() {
            for item in list {
                item.held = false;
            }
        }
        for list in s.review_comments.values_mut() {
            for item in list {
                item.held = false;
            }
        }
    }

    pub fn hide_repo(&self, repo: &str) {
        self.state.lock().unwrap().hidden.insert(repo.to_string());
    }

    pub fn set_main(&self, repo: &str, head: &str) {
        self.state
            .lock()
            .unwrap()
            .mains
            .insert(repo.to_string(), head.to_string());
    }

    pub fn set_commit(&self, repo: &str, sha: &str, commit: FakeCommit) {
        self.state
            .lock()
            .unwrap()
            .commits
            .insert(format!("{repo}@{sha}"), commit);
    }

    pub fn set_quota(&self, limit: i64, remaining: i64, reset_ms: i64) {
        let mut s = self.state.lock().unwrap();
        s.limit = limit;
        s.remaining = remaining;
        s.reset_ms = reset_ms;
    }

    pub fn refuse_for(&self, seconds: i64) {
        self.state.lock().unwrap().retry_after = seconds;
    }

    pub fn set_poll_interval(&self, seconds: i64) {
        self.state.lock().unwrap().poll_interval = seconds;
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let s = self.state.lock().unwrap();
        (s.graphql, s.rest, s.not_modified)
    }

    pub fn sent_etags(&self) -> Vec<String> {
        self.state.lock().unwrap().sent_etags.clone()
    }

    pub fn query_sizes(&self) -> Vec<usize> {
        self.state.lock().unwrap().sizes.clone()
    }

    pub fn handle_request(&self, req: &HttpRequest) -> HttpResponse {
        let mut s = self.state.lock().unwrap();
        let expected_auth = format!("Bearer {FAKE_TOKEN}");
        if header_value(&req.headers, "Authorization") != Some(expected_auth.as_str()) {
            return plain_response(401, r#"{"message":"Bad credentials"}"#);
        }
        if s.retry_after > 0 {
            let mut resp = plain_response(429, r#"{"message":"slow down"}"#);
            resp.headers
                .insert("Retry-After".to_string(), s.retry_after.to_string());
            return resp;
        }
        let mut resp = if req.method == "POST" && req.path == "/graphql" {
            serve_graphql(&mut s, req)
        } else {
            serve_rest(&mut s, req)
        };
        resp.headers
            .insert("X-RateLimit-Limit".to_string(), s.limit.to_string());
        resp.headers
            .insert("X-RateLimit-Remaining".to_string(), s.remaining.to_string());
        resp.headers.insert(
            "X-RateLimit-Reset".to_string(),
            s.reset_ms.div_euclid(SECOND_MS).to_string(),
        );
        resp
    }
}

impl HttpTransport for Arc<FakeGitHub> {
    fn send<'a>(&'a self, request: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, GitHubError>> {
        let resp = self.handle_request(&request);
        Box::pin(async move { Ok(resp) })
    }

    fn now_ms(&self) -> i64 {
        FakeGitHub::now_ms(self)
    }
}

pub type InterceptFn =
    dyn Fn(&HttpRequest, &FakeGitHub) -> Option<Result<HttpResponse, GitHubError>> + Send + Sync;

pub struct InterceptTransport {
    pub inner: Arc<FakeGitHub>,
    pub hook: Arc<InterceptFn>,
}

impl HttpTransport for InterceptTransport {
    fn send<'a>(&'a self, request: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, GitHubError>> {
        if let Some(res) = (self.hook)(&request, &self.inner) {
            return Box::pin(async move { res });
        }
        let resp = self.inner.handle_request(&request);
        Box::pin(async move { Ok(resp) })
    }

    fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }
}

fn apply_pull_edit_events(
    s: &mut ServerState,
    target: (&str, i64, &str),
    before: &FakePull,
    after: &FakePull,
) -> bool {
    let (repo, number, actor) = target;
    let mut moved = false;
    if before.state != after.state {
        moved = true;
        match after.state.as_str() {
            "MERGED" => {
                s.emit((repo, number), "merged", actor, Map::new());
                s.emit((repo, number), "closed", actor, Map::new());
            }
            "CLOSED" => s.emit((repo, number), "closed", actor, Map::new()),
            _ => s.emit((repo, number), "reopened", actor, Map::new()),
        }
    }
    if before.draft != after.draft {
        moved = true;
        let ev = if after.draft {
            "convert_to_draft"
        } else {
            "ready_for_review"
        };
        s.emit((repo, number), ev, actor, Map::new());
    }
    moved = apply_reviewer_events(s, target, &before.reviewers, &after.reviewers) || moved;
    if s.comment_feed(repo, number, before.comments.len(), &after.comments) {
        moved = true;
    }
    for review in &after.reviews[before.reviews.len()..] {
        moved = true;
        for inline in &review.inline {
            let at = s.tick();
            let held = s.holding;
            s.review_comments
                .entry(repo.to_string())
                .or_default()
                .push(StoredComment {
                    id: inline.id,
                    number,
                    user: inline.author.clone(),
                    body: inline.body.clone(),
                    created_ms: at,
                    updated_ms: at,
                    held,
                });
        }
    }
    moved
}

fn apply_reviewer_events(
    s: &mut ServerState,
    target: (&str, i64, &str),
    before: &[String],
    after: &[String],
) -> bool {
    let (repo, number, actor) = target;
    let mut moved = false;
    for login in after {
        if !before.contains(login) {
            moved = true;
            let mut extra = Map::new();
            extra.insert("review_requester".to_string(), user_val(actor));
            extra.insert("requested_reviewer".to_string(), user_val(login));
            s.emit((repo, number), "review_requested", "github-actions[bot]", extra);
        }
    }
    for login in before {
        if !after.contains(login) {
            moved = true;
            let mut extra = Map::new();
            extra.insert("review_requester".to_string(), user_val(actor));
            extra.insert("requested_reviewer".to_string(), user_val(login));
            s.emit(
                (repo, number),
                "review_request_removed",
                "github-actions[bot]",
                extra,
            );
        }
    }
    moved
}

fn pr_key(repo: &str, number: i64) -> String {
    format!("{repo}#{number}")
}

fn user_val(login: &str) -> Value {
    json!({ "login": login })
}

fn plain_response(status: u16, body: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: BTreeMap::new(),
        body: body.as_bytes().to_vec(),
    }
}

fn answer(s: &mut ServerState, req: &HttpRequest, body: &Value) -> HttpResponse {
    let data = serde_json::to_vec(body).unwrap();
    let digest = Sha256::digest(&data);
    let etag = format!("W/\"{}\"", hex_bytes(&digest[..16]));
    if let Some(sent) = header_value(&req.headers, "If-None-Match")
        && !sent.is_empty()
    {
        s.sent_etags.push(sent.to_string());
        if sent == etag {
            s.not_modified += 1;
            return HttpResponse {
                status: 304,
                headers: BTreeMap::new(),
                body: Vec::new(),
            };
        }
    }
    let mut headers = BTreeMap::new();
    headers.insert("ETag".to_string(), etag);
    HttpResponse {
        status: 200,
        headers,
        body: data,
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

fn split_query(path: &str) -> (&str, BTreeMap<String, String>) {
    let (resource, raw_query) = path.split_once('?').unwrap_or((path, ""));
    let mut query = BTreeMap::new();
    for pair in raw_query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            query.insert(k.to_string(), v.to_string());
        }
    }
    (resource, query)
}

fn page_response(
    s: &mut ServerState,
    req: &HttpRequest,
    all: &[Value],
    cursor: bool,
) -> HttpResponse {
    let (resource, mut query) = split_query(&req.path);
    let size = query
        .get("per_page")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(30);
    let mut page = 1usize;
    if let Some(text) = query.get("page") {
        page = text.parse::<usize>().unwrap_or(1);
        if cursor && query.get("after").map(String::as_str) != Some("opaque") {
            return plain_response(400, r#"{"message":"page needs after"}"#);
        }
    }
    let from = ((page - 1) * size).min(all.len());
    let to = (page * size).min(all.len());
    let mut resp = answer(s, req, &Value::Array(all[from..to].to_vec()));
    if to < all.len() {
        query.insert("page".to_string(), (page + 1).to_string());
        if cursor {
            query.insert("after".to_string(), "opaque".to_string());
        }
        let encoded: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
        resp.headers.insert(
            "Link".to_string(),
            format!("<http://fake{resource}?{}>; rel=\"next\"", encoded.join("&")),
        );
    }
    resp
}

fn serve_rest(s: &mut ServerState, req: &HttpRequest) -> HttpResponse {
    s.rest += 1;
    let (resource, query) = split_query(&req.path);
    let parts: Vec<&str> = resource.trim_matches('/').split('/').collect();
    if parts.len() < 3 || parts[0] != "repos" {
        return plain_response(404, r#"{"message":"Not Found"}"#);
    }
    let repo = format!("{}/{}", parts[1], parts[2]);
    if s.hidden.contains(&repo) {
        return plain_response(404, r#"{"message":"Not Found"}"#);
    }
    let rest = parts[3..].join("/");
    if rest.is_empty() {
        return answer(s, req, &json!({ "default_branch": "main" }));
    }
    if rest.starts_with("git/ref/heads/") {
        let head = s
            .mains
            .get(&repo)
            .cloned()
            .unwrap_or_else(|| "base".to_string());
        let mut resp = answer(s, req, &json!({ "object": { "sha": head } }));
        if s.poll_interval > 0 {
            resp.headers
                .insert("X-Poll-Interval".to_string(), s.poll_interval.to_string());
        }
        return resp;
    }
    if rest == "pulls" {
        let state_all = query.get("state").map(String::as_str) == Some("all");
        let list = build_pulls_list(s, &repo, state_all);
        return page_response(s, req, &list, false);
    }
    if matches!(
        rest.as_str(),
        "issues" | "issues/events" | "issues/comments" | "pulls/comments"
    ) {
        let all = build_feed_list(s, &repo, &rest);
        return page_response(s, req, &all, rest == "issues");
    }
    serve_rest_single(s, req, &repo, &parts)
}

fn serve_rest_single(
    s: &mut ServerState,
    req: &HttpRequest,
    repo: &str,
    parts: &[&str],
) -> HttpResponse {
    if parts.len() == 5 && parts[3] == "pulls" {
        let Ok(number) = parts[4].parse::<i64>() else {
            return plain_response(404, r#"{"message":"Not Found"}"#);
        };
        let Some(pull) = s.pulls.get(&pr_key(repo, number)).cloned() else {
            return plain_response(404, r#"{"message":"Not Found"}"#);
        };
        let state = if pull.state == "OPEN" {
            "open"
        } else {
            "closed"
        };
        let mut node = json!({
            "number": pull.number,
            "html_url": format!("https://github.com/{}/pull/{}", pull.repo, pull.number),
            "title": pull.title,
            "draft": pull.draft,
            "state": state,
            "merged": pull.state == "MERGED",
            "user": user_val(&pull.author),
            "head": {
                "sha": pull.head,
                "ref": pull.head_branch,
                "repo": { "full_name": pull.head_repo }
            },
            "base": { "repo": { "full_name": pull.repo } }
        });
        attach_meta(&mut node, &pull.meta);
        return answer(s, req, &node);
    }
    if parts.len() == 5 && parts[3] == "issues" {
        let Ok(number) = parts[4].parse::<i64>() else {
            return plain_response(404, r#"{"message":"Not Found"}"#);
        };
        let found = s
            .items
            .get(repo)
            .and_then(|list| list.iter().find(|row| row.number == number).cloned());
        if let Some(row) = found {
            let node = item_node(s, repo, &row);
            return answer(s, req, &node);
        }
    }
    plain_response(404, r#"{"message":"Not Found"}"#)
}

fn build_pulls_list(s: &ServerState, repo: &str, state_all: bool) -> Vec<Value> {
    let mut rows = s.items.get(repo).cloned().unwrap_or_default();
    rows.sort_by(|a, b| {
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| b.number.cmp(&a.number))
    });
    let mut out = Vec::new();
    for row in &rows {
        if let Some(pull) = s.pulls.get(&pr_key(repo, row.number))
            && (pull.state == "OPEN" || state_all)
        {
            out.push(item_node(s, repo, row));
        }
    }
    out
}

fn build_feed_list(s: &ServerState, repo: &str, feed: &str) -> Vec<Value> {
    match feed {
        "issues" => {
            let mut rows = s.items.get(repo).cloned().unwrap_or_default();
            rows.sort_by(|a, b| {
                b.updated_ms
                    .cmp(&a.updated_ms)
                    .then_with(|| b.number.cmp(&a.number))
            });
            rows.iter().map(|row| item_node(s, repo, row)).collect()
        }
        "issues/events" => build_events_list(s, repo),
        _ => build_comments_list(s, repo, feed == "pulls/comments"),
    }
}

fn build_events_list(s: &ServerState, repo: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(events) = s.events.get(repo) else {
        return out;
    };
    for item in events.iter().rev() {
        if item.held {
            continue;
        }
        let mut obj = Map::new();
        obj.insert("id".to_string(), json!(item.id));
        obj.insert("event".to_string(), json!(item.name));
        obj.insert("actor".to_string(), user_val(&item.actor));
        obj.insert("created_at".to_string(), json!(format_rfc3339_ms(item.at_ms)));
        for (k, v) in &item.extra {
            obj.insert(k.clone(), v.clone());
        }
        if let Some(rows) = s.items.get(repo) {
            for row in rows {
                if row.number == item.number {
                    obj.insert("issue".to_string(), item_node(s, repo, row));
                }
            }
        }
        out.push(Value::Object(obj));
    }
    out
}

fn build_comments_list(s: &ServerState, repo: &str, review: bool) -> Vec<Value> {
    let list = if review {
        s.review_comments.get(repo)
    } else {
        s.comments.get(repo)
    };
    let mut rows = list.cloned().unwrap_or_default();
    rows.sort_by(|a, b| {
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    let base = if review { "pulls" } else { "issues" };
    let mut out = Vec::new();
    for item in rows {
        if item.held {
            continue;
        }
        let path_part = if s.pulls.contains_key(&pr_key(repo, item.number)) {
            "pull"
        } else {
            "issues"
        };
        let mut obj = Map::new();
        obj.insert("id".to_string(), json!(item.id));
        obj.insert("body".to_string(), json!(item.body));
        obj.insert("user".to_string(), user_val(&item.user));
        obj.insert(
            "created_at".to_string(),
            json!(format_rfc3339_ms(item.created_ms)),
        );
        obj.insert(
            "updated_at".to_string(),
            json!(format_rfc3339_ms(item.updated_ms)),
        );
        obj.insert(
            "html_url".to_string(),
            json!(format!(
                "https://github.com/{repo}/{path_part}/{}#c{}",
                item.number, item.id
            )),
        );
        let link = format!("https://api.github.com/repos/{repo}/{base}/{}", item.number);
        if review {
            obj.insert("pull_request_url".to_string(), json!(link));
        } else {
            obj.insert("issue_url".to_string(), json!(link));
        }
        out.push(Value::Object(obj));
    }
    out
}

fn item_node(s: &ServerState, repo: &str, row: &Listed) -> Value {
    let mut node = if let Some(pull) = s.pulls.get(&pr_key(repo, row.number)) {
        let state = if pull.state == "OPEN" {
            "open"
        } else {
            "closed"
        };
        let merged = if pull.state == "MERGED" {
            json!(format_rfc3339_ms(row.updated_ms))
        } else {
            Value::Null
        };
        let mut v = json!({
            "number": pull.number,
            "html_url": format!("https://github.com/{}/pull/{}", pull.repo, pull.number),
            "title": pull.title,
            "draft": pull.draft,
            "state": state,
            "user": user_val(&pull.author),
            "pull_request": { "merged_at": merged }
        });
        attach_meta(&mut v, &pull.meta);
        v
    } else {
        let issue = s.issues.get(&pr_key(repo, row.number)).unwrap();
        let mut v = json!({
            "number": issue.number,
            "html_url": format!("https://github.com/{repo}/issues/{}", issue.number),
            "title": issue.title,
            "state": issue.state.to_lowercase(),
            "user": user_val(&issue.author)
        });
        attach_meta(&mut v, &issue.meta);
        v
    };
    if let Value::Object(map) = &mut node {
        map.insert(
            "repository_url".to_string(),
            json!(format!("https://api.github.com/repos/{repo}")),
        );
        map.insert(
            "created_at".to_string(),
            json!(format_rfc3339_ms(row.created_ms)),
        );
        map.insert(
            "updated_at".to_string(),
            json!(format_rfc3339_ms(row.updated_ms)),
        );
    }
    node
}

fn attach_meta(node: &mut Value, meta: &FakeMeta) {
    let Value::Object(map) = node else {
        return;
    };
    let labels: Vec<Value> = meta.labels.iter().map(|n| json!({ "name": n })).collect();
    let assignees: Vec<Value> = meta.assignees.iter().map(|a| user_val(a)).collect();
    map.insert("labels".to_string(), Value::Array(labels));
    map.insert("assignees".to_string(), Value::Array(assignees));
    map.insert(
        "milestone".to_string(),
        if meta.milestone.is_empty() {
            Value::Null
        } else {
            json!({ "title": meta.milestone })
        },
    );
    map.insert("body".to_string(), json!(meta.body));
}

fn serve_graphql(s: &mut ServerState, req: &HttpRequest) -> HttpResponse {
    s.graphql += 1;
    let body = req.body.as_deref().unwrap_or(&[]);
    let parsed: Value = serde_json::from_slice(body).unwrap();
    let query = parsed["query"].as_str().unwrap_or("");
    let Some(vars) = parsed["variables"].as_object() else {
        return json_ok(&json!({ "data": { "viewer": user_val(&s.viewer) } }));
    };
    let owner = vars.get("owner").and_then(Value::as_str).unwrap_or("");
    let name = vars.get("name").and_then(Value::as_str).unwrap_or("");
    let repo = format!("{owner}/{name}");
    let heads = extract_head_aliases(query);
    if !heads.is_empty() {
        s.head_sizes.push(heads.len());
        let mut repository = Map::new();
        for idx in heads {
            let key = format!("h{idx}");
            let sha = vars.get(&key).and_then(Value::as_str).unwrap_or("");
            repository.insert(key, commit_node(s, &repo, sha));
        }
        return json_ok(
            &json!({ "data": { "viewer": user_val(&s.viewer), "repository": repository } }),
        );
    }
    serve_graphql_pulls(s, query, &repo)
}

fn serve_graphql_pulls(s: &mut ServerState, query: &str, repo: &str) -> HttpResponse {
    let asked = extract_pr_aliases(query);
    s.sizes.push(asked.len());
    if asked.is_empty() && query.contains("fragment pull") {
        return json_ok(&json!({
            "errors": [{ "type": "undefinedFragment", "message": "Fragment was defined, but not used" }]
        }));
    }
    let mut repository = Map::new();
    let mut failures = Vec::new();
    for (alias_num, pr_num) in asked {
        if let Some(pull) = s.pulls.get(&pr_key(repo, pr_num)) {
            repository.insert(format!("pr{alias_num}"), pull_node(pull));
        } else {
            repository.insert(format!("pr{alias_num}"), Value::Null);
            failures.push(json!({ "type": "NOT_FOUND", "message": "Could not resolve to a PullRequest" }));
        }
    }
    let repo_val = if s.hidden.contains(repo) {
        failures = vec![json!({ "type": "NOT_FOUND", "message": "Could not resolve to a Repository" })];
        Value::Null
    } else {
        Value::Object(repository)
    };
    let mut payload = json!({ "data": { "viewer": user_val(&s.viewer), "repository": repo_val } });
    if !failures.is_empty() {
        payload["errors"] = Value::Array(failures);
    }
    json_ok(&payload)
}

fn json_ok(val: &Value) -> HttpResponse {
    HttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: serde_json::to_vec(val).unwrap(),
    }
}

fn extract_head_aliases(query: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut rest = query;
    while let Some(pos) = rest.find(":object(oid:$h") {
        let prefix = &rest[..pos];
        if let Some(h_pos) = prefix.rfind('h')
            && let Ok(num) = prefix[h_pos + 1..].parse::<usize>()
        {
            out.push(num);
        }
        rest = &rest[pos + 14..];
    }
    out
}

fn extract_pr_aliases(query: &str) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let mut rest = query;
    while let Some(pos) = rest.find(":pullRequest(number:") {
        let prefix = &rest[..pos];
        let after = &rest[pos + 20..];
        let end = after.find(')').unwrap_or(0);
        if let Some(pr_pos) = prefix.rfind("pr")
            && let Ok(alias_n) = prefix[pr_pos + 2..].parse::<i64>()
            && let Ok(pr_n) = after[..end].parse::<i64>()
        {
            out.push((alias_n, pr_n));
        }
        rest = &after[end..];
    }
    out
}

fn pull_rollup_node(p: &FakePull) -> Value {
    if p.rollup.is_empty() {
        return Value::Null;
    }
    let mut checks = match &p.checks {
        Some(list) => list.clone(),
        None if !p.no_checks => vec![FakeCheck {
            name: "build".to_string(),
            conclusion: "SUCCESS".to_string(),
            ..FakeCheck::default()
        }],
        None => Vec::new(),
    };
    let mut failing: Vec<FakeCheck> = p
        .failed_checks
        .iter()
        .map(|name| FakeCheck {
            name: name.clone(),
            conclusion: "FAILURE".to_string(),
            ..FakeCheck::default()
        })
        .collect();
    failing.append(&mut checks);
    let total = p.total.max(failing.len());
    let nodes: Vec<Value> = failing.iter().map(check_node).collect();
    json!({ "state": p.rollup, "contexts": { "totalCount": total, "nodes": nodes } })
}

fn pull_review_nodes(p: &FakePull, link: &str) -> (Vec<Value>, Vec<Value>) {
    let reviews = p
        .reviews
        .iter()
        .map(|c| {
            json!({
                "fullDatabaseId": c.id.to_string(),
                "state": c.state,
                "body": c.body,
                "url": format!("{link}#{}", c.id),
                "author": user_val(&c.author),
                "submittedAt": format_rfc3339_ms(c.at_ms),
                "lastEditedAt": edited_val(c.edited_ms),
            })
        })
        .collect();
    let comments = p
        .comments
        .iter()
        .map(|c| {
            json!({
                "body": c.body,
                "author": user_val(&c.author),
                "createdAt": format_rfc3339_ms(c.at_ms),
                "lastEditedAt": edited_val(c.edited_ms),
            })
        })
        .collect();
    (reviews, comments)
}

fn pull_node(p: &FakePull) -> Value {
    let link = format!("https://github.com/{}/pull/{}", p.repo, p.number);
    let decision = if p.review_decision.is_empty() {
        Value::Null
    } else {
        json!(p.review_decision)
    };
    let commit = if p.rollup_head.is_empty() {
        p.head.as_str()
    } else {
        p.rollup_head.as_str()
    };
    let latest: Vec<Value> = p
        .latest_reviews
        .iter()
        .map(|st| json!({ "state": st }))
        .collect();
    let (reviews, comments) = pull_review_nodes(p, &link);
    json!({
        "number": p.number,
        "state": p.state,
        "merged": p.state == "MERGED",
        "headRefOid": p.head,
        "headRefName": p.head_branch,
        "headRepository": { "nameWithOwner": p.head_repo },
        "mergeable": p.mergeable,
        "mergeStateStatus": p.merge_state,
        "reviewDecision": decision,
        "latestOpinionatedReviews": { "nodes": latest },
        "commits": { "nodes": [{ "commit": {
            "oid": commit,
            "checkSuites": suite_nodes(&p.suites, p.suite_total),
            "statusCheckRollup": pull_rollup_node(p)
        }}]},
        "reviews": { "nodes": reviews },
        "comments": { "nodes": comments },
    })
}

fn edited_val(at_ms: i64) -> Value {
    if at_ms == 0 {
        Value::Null
    } else {
        json!(format_rfc3339_ms(at_ms))
    }
}

fn suite_nodes(suites: &[FakeSuite], total: usize) -> Value {
    let total = total.max(suites.len());
    let capped = &suites[..suites.len().min(PAGE_SIZE)];
    let nodes: Vec<Value> = capped
        .iter()
        .map(|s| {
            let mut node = json!({
                "status": s.status,
                "conclusion": s.conclusion,
                "app": { "slug": s.app },
                "createdAt": format_rfc3339_ms(s.created_at_ms),
                "checkRuns": { "totalCount": s.runs },
            });
            if !s.workflow.is_empty() {
                let event = if s.event.is_empty() { "push" } else { &s.event };
                node["workflowRun"] = json!({ "event": event, "workflow": { "name": s.workflow } });
            }
            node
        })
        .collect();
    json!({ "totalCount": total, "nodes": nodes })
}

fn commit_node(s: &ServerState, repo: &str, sha: &str) -> Value {
    let Some(commit) = s.commits.get(&format!("{repo}@{sha}")) else {
        return Value::Null;
    };
    let rollup = if commit.rollup.is_empty() {
        Value::Null
    } else {
        let total = commit.total.max(commit.checks.len());
        let capped = &commit.checks[..commit.checks.len().min(PAGE_SIZE)];
        let nodes: Vec<Value> = capped.iter().map(check_node).collect();
        json!({ "state": commit.rollup, "contexts": { "totalCount": total, "nodes": nodes } })
    };
    json!({
        "oid": sha,
        "checkSuites": suite_nodes(&commit.suites, commit.suite_total),
        "statusCheckRollup": rollup,
    })
}

fn check_node(c: &FakeCheck) -> Value {
    if c.status_context {
        return json!({
            "__typename": "StatusContext",
            "context": c.name,
            "state": c.conclusion,
            "targetUrl": c.url,
        });
    }
    let status = if !c.status.is_empty() {
        c.status.as_str()
    } else if !c.conclusion.is_empty() {
        "COMPLETED"
    } else {
        "IN_PROGRESS"
    };
    let mut node = json!({
        "__typename": "CheckRun",
        "name": c.name,
        "status": status,
        "conclusion": c.conclusion,
        "detailsUrl": c.url,
    });
    if !c.event.is_empty() {
        node["checkSuite"] = json!({ "workflowRun": { "event": c.event } });
    }
    node
}
