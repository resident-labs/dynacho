use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::ci::{
    CiRule, GqlAuthor, GqlPull, GqlRollup, GqlSuites, dispatched, null_default, summarize_ci,
};
use crate::error::GitHubError;
use crate::feeds::{
    FEED_MAIN, FeedEntry, LIST_FEEDS, ListFeed, MAX_FEED_PAGES, Probe, RestItem, mentioned_by,
    next_page,
};
use crate::time::{FEED_OVERLAP_MS, MINUTE_MS, POLL_EVERY_MS, SECOND_MS};
use crate::types::{
    CiRun, CommitCI, FeedItem, GitHubAction, GitHubFeed, Observed, PrState, Pull,
};

#[cfg(target_arch = "wasm32")]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[cfg(not(target_arch = "wasm32"))]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const CI_RUNS_READ: usize = 100;

const SUITE_FIELDS: &str = "checkSuites(first:100){totalCount pageInfo{hasNextPage} nodes{status conclusion app{slug} createdAt checkRuns{totalCount} workflowRun{event workflow{name}}}}";

const PULL_FIELDS: &str = "number state merged headRefOid headRepository{nameWithOwner} mergeable mergeStateStatus reviewDecision
latestOpinionatedReviews(first:20,writersOnly:true){nodes{state author{login}}}
commits(last:1){nodes{commit{oid checkSuites(first:100){totalCount pageInfo{hasNextPage} nodes{status conclusion app{slug} createdAt checkRuns{totalCount} workflowRun{event workflow{name}}}} statusCheckRollup{state contexts(first:50){totalCount pageInfo{hasNextPage} nodes{__typename ...on CheckRun{name status conclusion checkSuite{conclusion matchingPullRequests(first:2){nodes{number}} workflowRun{event runNumber workflow{id}}}} ...on StatusContext{context state}}}}}}}
reviews(last:20){nodes{fullDatabaseId state body url author{login} submittedAt lastEditedAt}}
comments(last:20){nodes{body author{login} createdAt lastEditedAt}}";

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub trait HttpTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, GitHubError>>;

    fn now_ms(&self) -> i64;

    fn sleep_ms<'a>(&'a self, _ms: u64) -> BoxFuture<'a, Result<(), GitHubError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone, Copy)]
enum QuotaKind {
    Rest,
    GraphQl,
}

struct SendSpec<'a> {
    method: &'a str,
    path: &'a str,
    body: Option<Vec<u8>>,
    etag: &'a str,
}

#[derive(Default)]
struct Quota {
    low: bool,
    limit: i64,
    remaining: i64,
    reset_ms: i64,
    until_ms: i64,
}

impl Quota {
    fn note(&mut self, limit: i64, remaining: i64, reset_ms: i64) {
        self.low = limit > 0 && remaining * 5 < limit;
        self.limit = limit;
        self.remaining = remaining;
        self.reset_ms = reset_ms;
    }

    fn low_at(&self, now_ms: i64) -> bool {
        (self.low && now_ms < self.reset_ms) || now_ms < self.until_ms
    }
}

#[derive(Clone)]
struct CachedRead {
    etag: String,
    body: Vec<u8>,
}

#[derive(Default)]
struct ClientState {
    rest: Quota,
    graphql: Quota,
    etags: BTreeMap<String, CachedRead>,
    viewer: String,
    resting: BTreeMap<String, i64>,
}

impl ClientState {
    fn quota_mut(&mut self, kind: QuotaKind) -> &mut Quota {
        match kind {
            QuotaKind::Rest => &mut self.rest,
            QuotaKind::GraphQl => &mut self.graphql,
        }
    }

    fn quota(&self, kind: QuotaKind) -> &Quota {
        match kind {
            QuotaKind::Rest => &self.rest,
            QuotaKind::GraphQl => &self.graphql,
        }
    }
}

#[derive(Clone, Default)]
pub struct SharedClientState(Arc<Mutex<ClientState>>);

impl SharedClientState {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ClientState> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn viewer(&self) -> String {
        self.lock().viewer.clone()
    }

    pub fn clear_viewer(&self) {
        self.lock().viewer.clear();
    }

    pub fn low(&self, now_ms: i64) -> (i64, bool) {
        let state = self.lock();
        let mut reset_ms = 0i64;
        let mut is_low = false;
        for quota in [&state.rest, &state.graphql] {
            if !quota.low_at(now_ms) {
                continue;
            }
            is_low = true;
            reset_ms = reset_ms.max(quota.reset_ms).max(quota.until_ms);
        }
        (reset_ms, is_low)
    }

    pub fn forget_repo(&self, repo: &str) {
        let prefix = format!("{repo} ");
        self.lock()
            .resting
            .retain(|key, _| !key.starts_with(&prefix));
    }
}

pub struct GitHubClient<T: HttpTransport> {
    token: String,
    account_label: String,
    transport: T,
    state: SharedClientState,
}

impl<T: HttpTransport> GitHubClient<T> {
    pub fn new(token: impl Into<String>, transport: T) -> Self {
        Self::with_state(token, transport, SharedClientState::new())
    }

    pub fn with_state(token: impl Into<String>, transport: T, state: SharedClientState) -> Self {
        Self {
            token: token.into(),
            account_label: String::new(),
            transport,
            state,
        }
    }

    pub fn state(&self) -> &SharedClientState {
        &self.state
    }

    pub fn with_account_label(mut self, label: impl Into<String>) -> Self {
        self.account_label = label.into();
        self
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn now_ms(&self) -> i64 {
        self.transport.now_ms()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ClientState> {
        self.state.lock()
    }

    pub fn viewer(&self) -> String {
        self.state.viewer()
    }

    pub fn low(&self) -> (i64, bool) {
        self.state.low(self.transport.now_ms())
    }

    pub fn note_rest_quota(&self, limit: i64, remaining: i64, reset_ms: i64) {
        self.lock_state().rest.note(limit, remaining, reset_ms);
    }

    pub fn forget_repo(&self, repo: &str) {
        self.state.forget_repo(repo);
    }

    fn note_interval(&self, headers: &BTreeMap<String, String>, key: String) {
        let seconds = header_value(headers, "X-Poll-Interval")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        let wait_ms = seconds.saturating_mul(SECOND_MS);
        if wait_ms > POLL_EVERY_MS {
            let until = self.transport.now_ms().saturating_add(wait_ms);
            self.lock_state().resting.insert(key, until);
        }
    }

    fn resting_for(&self, key: &str) -> bool {
        let now_ms = self.transport.now_ms();
        self.lock_state()
            .resting
            .get(key)
            .is_some_and(|&until| now_ms < until)
    }

    fn refused(&self, kind: QuotaKind, headers: &BTreeMap<String, String>) {
        let now_ms = self.transport.now_ms();
        let mut until_ms = now_ms.saturating_add(10 * MINUTE_MS);
        if let Some(secs) = header_value(headers, "Retry-After").and_then(|v| v.parse::<i64>().ok())
        {
            until_ms = now_ms.saturating_add(secs.saturating_mul(SECOND_MS));
        } else if let Some(reset_secs) =
            header_value(headers, "X-RateLimit-Reset").and_then(|v| v.parse::<i64>().ok())
        {
            let reset_ms = reset_secs.saturating_mul(SECOND_MS);
            if reset_ms > until_ms {
                until_ms = reset_ms;
            }
        }
        let mut state = self.lock_state();
        let quota = state.quota_mut(kind);
        if until_ms > quota.until_ms {
            quota.until_ms = until_ms;
        }
    }

    fn redact(&self, text: &str) -> String {
        if self.token.is_empty() {
            text.to_string()
        } else {
            text.replace(&self.token, "***")
        }
    }

    async fn send(&self, kind: QuotaKind, spec: SendSpec<'_>) -> Result<HttpResponse, GitHubError> {
        for attempt in 0u32..3 {
            let response = self.send_once(kind, &spec).await?;
            let retryable = response.status == 502 || response.status == 504;
            if attempt == 2 || !retryable {
                return Ok(response);
            }
            self.transport.sleep_ms((1u64 << attempt) * 200).await?;
        }
        Err(GitHubError::Transport("retry loop exhausted".to_string()))
    }

    async fn send_once(
        &self,
        kind: QuotaKind,
        spec: &SendSpec<'_>,
    ) -> Result<HttpResponse, GitHubError> {
        let paused = {
            let now_ms = self.transport.now_ms();
            let state = self.lock_state();
            now_ms < state.quota(kind).until_ms
        };
        if paused {
            return Err(GitHubError::Paused);
        }
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), format!("Bearer {}", self.token));
        headers.insert(
            "Accept".to_string(),
            "application/vnd.github+json".to_string(),
        );
        headers.insert("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string());
        if !spec.etag.is_empty() {
            headers.insert("If-None-Match".to_string(), spec.etag.to_string());
        }
        let response = self
            .transport
            .send(HttpRequest {
                method: spec.method.to_string(),
                path: spec.path.to_string(),
                headers,
                body: spec.body.clone(),
            })
            .await?;
        self.record_quota_headers(kind, &response.headers);
        if (response.status == 403 || response.status == 429)
            && (header_value(&response.headers, "Retry-After").is_some()
                || header_value(&response.headers, "X-RateLimit-Remaining") == Some("0"))
        {
            self.refused(kind, &response.headers);
            return Err(GitHubError::Paused);
        }
        Ok(response)
    }

    fn record_quota_headers(&self, kind: QuotaKind, headers: &BTreeMap<String, String>) {
        let limit = header_value(headers, "X-RateLimit-Limit").and_then(|v| v.parse::<i64>().ok());
        let remaining =
            header_value(headers, "X-RateLimit-Remaining").and_then(|v| v.parse::<i64>().ok());
        let reset = header_value(headers, "X-RateLimit-Reset").and_then(|v| v.parse::<i64>().ok());
        if let (Some(limit), Some(remaining), Some(reset)) = (limit, remaining, reset) {
            self.lock_state()
                .quota_mut(kind)
                .note(limit, remaining, reset.saturating_mul(SECOND_MS));
        }
    }

    pub async fn get(
        &self,
        path: &str,
        etag: &str,
    ) -> Result<(BTreeMap<String, String>, Option<Vec<u8>>), GitHubError> {
        let res = self.get_inner(path, etag).await;
        res.map_err(|err| err.with_account(&self.account_label))
    }

    async fn get_inner(
        &self,
        path: &str,
        etag: &str,
    ) -> Result<(BTreeMap<String, String>, Option<Vec<u8>>), GitHubError> {
        let response = self
            .send(
                QuotaKind::Rest,
                SendSpec {
                    method: "GET",
                    path,
                    body: None,
                    etag,
                },
            )
            .await?;
        match response.status {
            200 => Ok((response.headers, Some(response.body))),
            304 => Ok((response.headers, None)),
            404 | 301 | 302 | 307 => Err(GitHubError::not_found()),
            status => Err(GitHubError::Http(status)),
        }
    }

    async fn cached(&self, path: &str) -> Result<Vec<u8>, GitHubError> {
        let last = self.lock_state().etags.get(path).cloned();
        let etag = last.as_ref().map_or("", |c| c.etag.as_str());
        let (headers, data) = self.get(path, etag).await?;
        let Some(body) = data else {
            return Ok(last.map_or_else(Vec::new, |c| c.body));
        };
        if let Some(new_etag) = header_value(&headers, "ETag")
            && !new_etag.is_empty()
        {
            self.lock_state().etags.insert(
                path.to_string(),
                CachedRead {
                    etag: new_etag.to_string(),
                    body: body.clone(),
                },
            );
        }
        Ok(body)
    }

    pub async fn pull(&self, repo: &str, number: i64) -> Result<Pull, GitHubError> {
        if !valid_repo(repo) || number <= 0 {
            return Err(GitHubError::not_found());
        }
        let data = self
            .cached(&format!("/repos/{repo}/pulls/{number}"))
            .await?;
        let payload: RestPullPayload =
            serde_json::from_slice(&data).map_err(|e| GitHubError::Decode(e.to_string()))?;
        if payload.item.number != number || !valid_repo(&payload.base.repo.full_name) {
            return Err(GitHubError::Decode(
                "GitHub answer has no such pull request".to_string(),
            ));
        }
        let item = payload.item.feed_item();
        let state = if payload.merged {
            PrState::Merged
        } else if item.state == "closed" {
            PrState::Closed
        } else {
            PrState::Open
        };
        Ok(Pull {
            repo: payload.base.repo.full_name,
            head_repo: payload
                .head
                .repo
                .map_or_else(String::new, |r| r.full_name),
            head_branch: payload.head.ref_name,
            number,
            url: item.url,
            title: item.title,
            author: item.author,
            draft: item.draft,
            state,
            head: payload.head.sha,
            meta: item.meta,
        })
    }

    pub async fn issue(&self, repo: &str, number: i64) -> Result<(String, FeedItem), GitHubError> {
        if !valid_repo(repo) || number <= 0 {
            return Err(GitHubError::not_found());
        }
        let data = self
            .cached(&format!("/repos/{repo}/issues/{number}"))
            .await?;
        let item: RestItem =
            serde_json::from_slice(&data).map_err(|e| GitHubError::Decode(e.to_string()))?;
        if item.number != number || item.pull_request.is_some() {
            return Err(GitHubError::not_found());
        }
        let resolved = item
            .repository_url
            .split_once("/repos/")
            .map(|(_, name)| name)
            .filter(|name| valid_repo(name))
            .unwrap_or(repo)
            .to_string();
        Ok((resolved, item.feed_item()))
    }

    async fn graphql(
        &self,
        query: &str,
        variables: Option<&BTreeMap<String, String>>,
        require_complete: bool,
    ) -> Result<Option<BTreeMap<String, Value>>, GitHubError> {
        let res = self.graphql_inner(query, variables, require_complete).await;
        res.map_err(|err| err.with_account(&self.account_label))
    }

    async fn graphql_inner(
        &self,
        query: &str,
        variables: Option<&BTreeMap<String, String>>,
        require_complete: bool,
    ) -> Result<Option<BTreeMap<String, Value>>, GitHubError> {
        let body = serde_json::to_vec(&json!({ "query": query, "variables": variables }))
            .map_err(|e| GitHubError::Decode(e.to_string()))?;
        let response = self
            .send(
                QuotaKind::GraphQl,
                SendSpec {
                    method: "POST",
                    path: "/graphql",
                    body: Some(body),
                    etag: "",
                },
            )
            .await?;
        if response.status != 200 {
            return Err(GitHubError::Http(response.status));
        }
        let payload: GqlResponse = serde_json::from_slice(&response.body)
            .map_err(|e| GitHubError::Decode(e.to_string()))?;
        if let Some(viewer) = payload.data.viewer
            && !viewer.login.is_empty()
        {
            self.lock_state().viewer = viewer.login;
        }
        for failure in &payload.errors {
            if failure.kind == "RATE_LIMITED" {
                self.refused(QuotaKind::GraphQl, &response.headers);
                return Err(GitHubError::Paused);
            }
        }
        if payload.data.repository.is_none() && variables.is_some() {
            return Err(self.missing_repo_error(&payload.errors));
        }
        if require_complete
            && let Some(first) = payload.errors.first()
        {
            return Err(GitHubError::Incomplete(self.redact(&first.message)));
        }
        Ok(payload.data.repository)
    }

    fn missing_repo_error(&self, errors: &[GqlError]) -> GitHubError {
        if let Some(first) = errors.first() {
            let msg = self.redact(&first.message);
            if first.kind == "NOT_FOUND" {
                return GitHubError::not_found_detail(msg);
            }
            return GitHubError::Api(msg);
        }
        GitHubError::Api("repository not readable".to_string())
    }

    pub async fn load_viewer(&self) -> Result<(), GitHubError> {
        if !self.viewer().is_empty() {
            return Ok(());
        }
        let _ = self.graphql("query{viewer{login}}", None, false).await?;
        Ok(())
    }

    pub async fn read(
        &self,
        repo: &str,
        numbers: &[i64],
    ) -> Result<BTreeMap<i64, Observed>, GitHubError> {
        if numbers.is_empty() {
            return Ok(BTreeMap::new());
        }
        let (owner, name) = split_repo(repo)?;
        let mut fields = String::new();
        for &number in numbers {
            fields.push_str(&format!("pr{number}:pullRequest(number:{number}){{...pull}}\n"));
        }
        let query = format!(
            "query($owner:String!,$name:String!){{viewer{{login}} repository(owner:$owner,name:$name){{\n{fields}}}}}\nfragment pull on PullRequest{{{PULL_FIELDS}}}"
        );
        let vars = repo_vars(owner, name);
        let repository = self
            .graphql(&query, Some(&vars), false)
            .await?
            .unwrap_or_default();
        let viewer = self.viewer();
        let now_ms = self.transport.now_ms();
        let mut pulls = BTreeMap::new();
        for &number in numbers {
            let key = format!("pr{number}");
            let Some(raw) = repository.get(&key) else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            let pull: GqlPull =
                serde_json::from_value(raw.clone()).map_err(|e| GitHubError::Decode(e.to_string()))?;
            pulls.insert(number, pull.observed(&viewer, now_ms));
        }
        Ok(pulls)
    }

    pub async fn open_pr_heads(
        &self,
        repo: &str,
        refs: &[String],
    ) -> Result<BTreeMap<String, bool>, GitHubError> {
        let (owner, name) = split_repo(repo)?;
        let mut open = BTreeMap::new();
        for batch in refs.chunks(50) {
            let mut fields = String::new();
            for (idx, r) in batch.iter().enumerate() {
                let quoted =
                    serde_json::to_string(r).map_err(|e| GitHubError::Decode(e.to_string()))?;
                fields.push_str(&format!(
                    "r{idx}:ref(qualifiedName:{quoted}){{associatedPullRequests(states:[OPEN],first:1){{nodes{{number}}}}}}\n"
                ));
            }
            let query = format!(
                "query($owner:String!,$name:String!){{repository(owner:$owner,name:$name){{\n{fields}}}}}"
            );
            let vars = repo_vars(owner, name);
            let repository = self
                .graphql(&query, Some(&vars), true)
                .await?
                .unwrap_or_default();
            for (idx, r) in batch.iter().enumerate() {
                let key = format!("r{idx}");
                let answer: Option<RefPullsAnswer> = repository
                    .get(&key)
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                let Some(nodes) = answer.and_then(|a| a.associated_pull_requests.nodes) else {
                    return Err(GitHubError::Incomplete(format!(
                        "incomplete GitHub PR check for {r}"
                    )));
                };
                open.insert(r.clone(), !nodes.is_empty());
            }
        }
        Ok(open)
    }

    pub async fn commits_ci(
        &self,
        repo: &str,
        shas: &[String],
    ) -> Result<BTreeMap<String, CommitCI>, GitHubError> {
        let (owner, name) = split_repo(repo)?;
        let mut vars = repo_vars(owner, name);
        let mut declared = String::new();
        let mut fields = String::new();
        for (idx, sha) in shas.iter().enumerate() {
            vars.insert(format!("h{idx}"), sha.clone());
            declared.push_str(&format!(",$h{idx}:GitObjectID!"));
            fields.push_str(&format!(" h{idx}:object(oid:$h{idx}){{...ci}}"));
        }
        let query = format!(
            "query($owner:String!,$name:String!{declared}){{viewer{{login}} repository(owner:$owner,name:$name){{{fields}}}}} fragment ci on Commit{{{SUITE_FIELDS} statusCheckRollup{{state contexts(first:{CI_RUNS_READ}){{totalCount pageInfo{{hasNextPage}} nodes{{__typename ...on CheckRun{{name status conclusion detailsUrl checkSuite{{workflowRun{{event}}}}}} ...on StatusContext{{context state targetUrl}}}}}}}}}}"
        );
        let repository = self
            .graphql(&query, Some(&vars), false)
            .await?
            .unwrap_or_default();
        let now_ms = self.transport.now_ms();
        let mut reads = BTreeMap::new();
        for (idx, sha) in shas.iter().enumerate() {
            let key = format!("h{idx}");
            let commit = parse_commit_ci_node(repository.get(&key))?;
            reads.insert(sha.clone(), build_commit_ci(commit, now_ms));
        }
        Ok(reads)
    }

    async fn walk(
        &self,
        repo: &str,
        feed: &ListFeed,
        row: Option<&GitHubFeed>,
        viewer: &str,
    ) -> Result<FeedRead, GitHubError> {
        let started = row.is_some_and(|r| !r.repo.is_empty());
        let mut read = FeedRead {
            row: row.cloned().unwrap_or_default(),
            fresh: Vec::new(),
            moved: false,
            gap: false,
        };
        read.row.repo = repo.to_string();
        read.row.feed = feed.name.to_string();
        let from_ms = walk_lower_bound(row);
        let mut next = format!("/repos/{repo}{}", feed.path_suffix);
        let mut etag = read.row.etag.clone();
        for page in 0..=MAX_FEED_PAGES {
            if next.is_empty() {
                break;
            }
            if page == MAX_FEED_PAGES {
                read.gap = true;
                break;
            }
            let (headers, data) = self.get(&next, &etag).await?;
            if page == 0 {
                self.note_interval(&headers, format!("{repo} {}", feed.name));
            }
            let Some(data) = data else {
                return Ok(read);
            };
            if page == 0 {
                read.row.etag = header_value(&headers, "ETag").unwrap_or("").to_string();
                read.moved = true;
            }
            let entries = (feed.parse)(&data, repo, viewer)?;
            let done = record_walk_entries(&entries, started, from_ms, &mut read);
            if done {
                break;
            }
            next = next_page(header_value(&headers, "Link").unwrap_or(""));
            etag.clear();
        }
        let cutoff_secs = (read.row.cursor.at_ms - FEED_OVERLAP_MS).div_euclid(1_000);
        read.row
            .cursor
            .seen
            .retain(|_, &mut born| born >= cutoff_secs);
        Ok(read)
    }

    async fn read_main(
        &self,
        repo: &str,
        mut row: GitHubFeed,
    ) -> Result<GitHubFeed, GitHubError> {
        row.repo = repo.to_string();
        row.feed = FEED_MAIN.to_string();
        if row.cursor.branch.is_empty() {
            let (_, data) = self.get(&format!("/repos/{repo}"), "").await?;
            let data = data.unwrap_or_default();
            let about: RepoDefaultBranch =
                serde_json::from_slice(&data).map_err(|e| GitHubError::Decode(e.to_string()))?;
            row.cursor.branch = about.default_branch;
        }
        let ref_path = format!("/repos/{repo}/git/ref/heads/{}", row.cursor.branch);
        let (headers, data) = match self.get(&ref_path, &row.etag).await {
            Ok(pair) => pair,
            Err(err) if err.is_not_found() => {
                row.cursor.branch.clear();
                row.etag.clear();
                return Ok(row);
            }
            Err(err) => return Err(err),
        };
        self.note_interval(&headers, format!("{repo} {FEED_MAIN}"));
        let Some(data) = data else {
            return Ok(row);
        };
        let git_ref: GitRefResponse =
            serde_json::from_slice(&data).map_err(|e| GitHubError::Decode(e.to_string()))?;
        row.etag = header_value(&headers, "ETag").unwrap_or("").to_string();
        row.cursor.head = git_ref.object.sha;
        Ok(row)
    }

    pub async fn probe(
        &self,
        repo: &str,
        rows: &BTreeMap<String, GitHubFeed>,
    ) -> Result<Probe, GitHubError> {
        let mut probe = Probe::default();
        let mut fresh = Vec::new();
        let mut healthy = false;
        let mut any_paused = false;
        let viewer = self.viewer();
        for feed in &LIST_FEEDS {
            if self.resting_for(&format!("{repo} {}", feed.name)) {
                continue;
            }
            let existing = rows.get(feed.name);
            match self.walk(repo, feed, existing, &viewer).await {
                Ok(read) => {
                    healthy = true;
                    let is_new = existing.is_none_or(|r| r.repo.is_empty());
                    probe.resync = probe.resync || read.gap || is_new;
                    if read.gap {
                        let at = existing.map_or(0, |r| r.cursor.at_ms);
                        let from = at - FEED_OVERLAP_MS;
                        if probe.gap_from_ms == 0 || from < probe.gap_from_ms {
                            probe.gap_from_ms = from;
                        }
                    }
                    if read.moved {
                        probe.feeds.push(read.row);
                    }
                    fresh.extend(read.fresh);
                }
                Err(err) if err.is_cancelled() => return Err(err),
                Err(err) => {
                    if err.is_paused() {
                        any_paused = true;
                    }
                    probe.degraded.push(format!("{} feed: {err}", feed.name));
                }
            }
        }
        if !probe.degraded.is_empty() && probe.gap_from_ms == 0 {
            if any_paused {
                return Err(GitHubError::Paused);
            }
            return Err(GitHubError::Api(probe.degraded.join("; ")));
        }
        self.probe_main(repo, rows, healthy, &mut probe).await?;
        finalize_probe_entries(fresh, &viewer, &mut probe);
        Ok(probe)
    }

    async fn probe_main(
        &self,
        repo: &str,
        rows: &BTreeMap<String, GitHubFeed>,
        healthy: bool,
        probe: &mut Probe,
    ) -> Result<(), GitHubError> {
        let was = rows.get(FEED_MAIN).cloned().unwrap_or_default();
        probe.branch = was.cursor.branch.clone();
        if self.resting_for(&format!("{repo} {FEED_MAIN}")) {
            return Ok(());
        }
        match self.read_main(repo, was.clone()).await {
            Ok(row) => {
                probe.branch = row.cursor.branch.clone();
                if row.etag != was.etag || row.cursor.branch != was.cursor.branch {
                    probe.feeds.push(row.clone());
                }
                if row.cursor.head != was.cursor.head {
                    probe.main = row.cursor.head;
                    probe.moved = !was.cursor.head.is_empty();
                }
                Ok(())
            }
            Err(err) if !healthy || err.is_cancelled() => Err(err),
            Err(err) => {
                probe.degraded.push(format!("default branch feed: {err}"));
                Ok(())
            }
        }
    }
}

struct FeedRead {
    row: GitHubFeed,
    fresh: Vec<FeedEntry>,
    moved: bool,
    gap: bool,
}

fn walk_lower_bound(row: Option<&GitHubFeed>) -> i64 {
    let Some(row) = row else {
        return -FEED_OVERLAP_MS;
    };
    let mut from = row.cursor.at_ms - FEED_OVERLAP_MS;
    if row.cursor.start_ms != 0 {
        let start = row.cursor.start_ms + SECOND_MS;
        if start > from {
            from = start;
        }
    }
    from
}

fn record_walk_entries(
    entries: &[FeedEntry],
    started: bool,
    from_ms: i64,
    read: &mut FeedRead,
) -> bool {
    let cursor = &mut read.row.cursor;
    for line in entries {
        if line.born_ms > cursor.at_ms {
            cursor.at_ms = line.born_ms;
        }
        if !started || line.born_ms < from_ms {
            continue;
        }
        if !cursor.seen.contains_key(&line.key) {
            read.fresh.push(line.clone());
            cursor
                .seen
                .insert(line.key.clone(), line.born_ms.div_euclid(1_000));
        }
    }
    if !started {
        cursor.start_ms = cursor.at_ms;
        return true;
    }
    entries.last().is_none_or(|last| last.listed_ms < from_ms)
}

fn finalize_probe_entries(mut fresh: Vec<FeedEntry>, viewer: &str, probe: &mut Probe) {
    fresh.reverse();
    fresh.sort_by_key(|entry| entry.born_ms);
    for line in &fresh {
        if let Some(seen) = &line.seen {
            probe.seen.insert(seen.number, seen.clone());
        }
    }
    for line in &fresh {
        let Some(mut item) = line.item.clone() else {
            continue;
        };
        if let Some(seen) = probe.seen.get(&item.number) {
            item.author = seen.author.clone();
        }
        if item.action == GitHubAction::Mentioned {
            item.actor = mentioned_by(&fresh, &item, line.born_ms);
            item.outside = item.actor != viewer;
        }
        probe.items.push(item);
    }
}

fn parse_commit_ci_node(raw: Option<&Value>) -> Result<GqlCommitCiNode, GitHubError> {
    let Some(raw) = raw else {
        return Ok(GqlCommitCiNode::default());
    };
    if raw.is_null() {
        return Ok(GqlCommitCiNode::default());
    }
    serde_json::from_value(raw.clone()).map_err(|e| GitHubError::Decode(e.to_string()))
}

fn build_commit_ci(mut commit: GqlCommitCiNode, now_ms: i64) -> CommitCI {
    let orig_suites = commit.check_suites.nodes.len();
    commit
        .check_suites
        .nodes
        .retain(|s| s.workflow_run.as_ref().is_none_or(|r| !dispatched(&r.event)));
    let dropped_suites = orig_suites - commit.check_suites.nodes.len();
    commit.check_suites.total_count = commit
        .check_suites
        .total_count
        .saturating_sub(dropped_suites);
    if let Some(rollup) = commit.status_check_rollup.as_mut() {
        let orig_nodes = rollup.contexts.nodes.len();
        rollup.contexts.nodes.retain(|c| {
            c.check_suite
                .workflow_run
                .as_ref()
                .is_none_or(|r| !dispatched(&r.event))
        });
        let dropped = orig_nodes - rollup.contexts.nodes.len();
        rollup.contexts.total_count = rollup.contexts.total_count.saturating_sub(dropped);
        if rollup.contexts.nodes.is_empty() && !rollup.contexts.page_info.has_next_page {
            commit.status_check_rollup = None;
        }
    }
    let (result, _) = summarize_ci(
        commit.status_check_rollup.as_ref(),
        &commit.check_suites,
        CiRule::MainHead,
        0,
        now_ms,
    );
    let mut read = CommitCI {
        result,
        runs: Vec::new(),
        truncated: false,
    };
    if let Some(rollup) = commit.status_check_rollup {
        read.truncated = rollup.contexts.page_info.has_next_page
            || rollup.contexts.total_count > rollup.contexts.nodes.len();
        for check in rollup.contexts.nodes {
            let run = if check.typename == "StatusContext" {
                CiRun {
                    name: check.context,
                    conclusion: check.state,
                    url: check.target_url,
                }
            } else {
                CiRun {
                    name: check.name,
                    conclusion: check.conclusion,
                    url: check.details_url,
                }
            };
            read.runs.push(run);
        }
    }
    read
}

pub fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    valid_part(owner) && valid_part(name)
}

fn valid_part(part: &str) -> bool {
    if part.is_empty() || part == "." || part == ".." {
        return false;
    }
    part.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn split_repo(repo: &str) -> Result<(&str, &str), GitHubError> {
    if !valid_repo(repo) {
        return Err(GitHubError::InvalidRepo(repo.to_string()));
    }
    repo.split_once('/')
        .ok_or_else(|| GitHubError::InvalidRepo(repo.to_string()))
}

fn repo_vars(owner: &str, name: &str) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    vars.insert("owner".to_string(), owner.to_string());
    vars.insert("name".to_string(), name.to_string());
    vars
}

pub fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

#[derive(Deserialize)]
struct RestRepoFullName {
    #[serde(default)]
    full_name: String,
}

#[derive(Deserialize)]
struct RestPullHead {
    #[serde(default)]
    sha: String,
    #[serde(rename = "ref", default)]
    ref_name: String,
    #[serde(default)]
    repo: Option<RestRepoFullName>,
}

#[derive(Deserialize)]
struct RestPullBase {
    repo: RestRepoFullName,
}

#[derive(Deserialize)]
struct RestPullPayload {
    #[serde(flatten)]
    item: RestItem,
    #[serde(default)]
    merged: bool,
    head: RestPullHead,
    base: RestPullBase,
}

#[derive(Default, Deserialize)]
struct GqlData {
    #[serde(default)]
    viewer: Option<GqlAuthor>,
    #[serde(default)]
    repository: Option<BTreeMap<String, Value>>,
}

#[derive(Default, Deserialize)]
struct GqlError {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    message: String,
}

#[derive(Default, Deserialize)]
struct GqlResponse {
    #[serde(default, deserialize_with = "null_default")]
    data: GqlData,
    #[serde(default)]
    errors: Vec<GqlError>,
}

#[derive(Default, Deserialize)]
struct GqlCommitCiNode {
    #[serde(rename = "checkSuites", default)]
    check_suites: GqlSuites,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Option<GqlRollup>,
}

#[derive(Deserialize)]
struct RefPullsList {
    nodes: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct RefPullsAnswer {
    #[serde(rename = "associatedPullRequests")]
    associated_pull_requests: RefPullsList,
}

#[derive(Deserialize)]
struct RepoDefaultBranch {
    #[serde(default)]
    default_branch: String,
}

#[derive(Deserialize)]
struct GitRefObject {
    #[serde(default)]
    sha: String,
}

#[derive(Deserialize)]
struct GitRefResponse {
    object: GitRefObject,
}
