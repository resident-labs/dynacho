use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

use dyna_github_core::{format_rfc3339_ms, ymd_ms};
use dyna_session_contracts::{
    DeliverReq, DeliverRes, GetNodeReq, ListNodesReq, ListNodesRes, METHOD_DELIVER,
    METHOD_GET_NODE, METHOD_LIST_NODES, SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvPutReq};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::manifest::{OPS_SERVICE, RESPONSIBILITIES_SERVICE, SERVICE};
use crate::ops::PluginState;

pub(crate) type HttpHook = dyn Fn(&HttpRequest) -> Option<HttpResponse> + Send + Sync;

#[derive(Clone, Default)]
pub(crate) struct MockPull {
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
    pub rollup: String,
    pub rollup_head: String,
    pub review_decision: String,
    pub comments: Vec<(i64, String, String)>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Default)]
pub(crate) struct MockIssue {
    pub repo: String,
    pub number: i64,
    pub title: String,
    pub author: String,
    pub state: String,
    pub body: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub comments: Vec<(i64, String, String)>,
    pub events: Vec<(i64, String, String, Value)>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordedHold {
    pub action: String,
    pub session_id: String,
    pub kind: String,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordedNotice {
    pub target_session_id: String,
    pub kind: String,
    pub wake: bool,
    pub text: String,
}

struct MockState {
    kv: BTreeMap<(String, String), Value>,
    token: String,
    now_ms: i64,
    tick_ms: i64,
    pulls: BTreeMap<(String, i64), MockPull>,
    issues: BTreeMap<(String, i64), MockIssue>,
    holds: Vec<RecordedHold>,
    notices: Vec<RecordedNotice>,
    timers: Vec<String>,
    http_hook: Option<Arc<HttpHook>>,
    cred_fetches: usize,
    sessions: Vec<(String, String, String)>,
    parents: BTreeMap<String, String>,
    roots: BTreeMap<String, String>,
    submitted: Vec<Value>,
    ops_mounted: bool,
    tool_calls: Vec<(String, Value)>,
    sandbox_runtime_id: Option<String>,
    sandbox_calls: Vec<(String, Value)>,
    sandbox_fail_msg: Option<String>,
    session_tree_fail: Option<String>,
}

impl MockState {
    fn new() -> Self {
        Self {
            kv: BTreeMap::new(),
            token: "secret-token".to_owned(),
            now_ms: ymd_ms(2026, 11, 1, 12, 0),
            tick_ms: ymd_ms(2026, 11, 1, 11, 0),
            pulls: BTreeMap::new(),
            issues: BTreeMap::new(),
            holds: Vec::new(),
            notices: Vec::new(),
            timers: Vec::new(),
            http_hook: None,
            cred_fetches: 0,
            sessions: Vec::new(),
            parents: BTreeMap::new(),
            roots: BTreeMap::new(),
            submitted: Vec::new(),
            ops_mounted: true,
            tool_calls: Vec::new(),
            sandbox_runtime_id: None,
            sandbox_calls: Vec::new(),
            sandbox_fail_msg: None,
            session_tree_fail: None,
        }
    }

    fn next_ts(&mut self) -> String {
        self.tick_ms += 1_000;
        format_rfc3339_ms(self.tick_ms)
    }
}

pub(crate) struct MockHost {
    state: Mutex<MockState>,
    gate: Gate,
    logs: Mutex<Vec<String>>,
    me: Weak<MockHost>,
    ops_state: PluginState,
}

impl MockHost {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            state: Mutex::new(MockState::new()),
            gate: Gate::default(),
            logs: Mutex::new(Vec::new()),
            me: me.clone(),
            ops_state: PluginState::new(),
        })
    }

    pub(crate) fn add_session(&self, room_id: &str, session_id: &str, name: &str) {
        self.state.lock().unwrap().sessions.push((
            room_id.to_owned(),
            session_id.to_owned(),
            name.to_owned(),
        ));
    }

    pub(crate) fn set_parent(&self, session_id: &str, parent: &str) {
        self.state
            .lock()
            .unwrap()
            .parents
            .insert(session_id.to_owned(), parent.to_owned());
    }

    pub(crate) fn set_root(&self, room_id: &str, session_id: &str) {
        self.state
            .lock()
            .unwrap()
            .roots
            .insert(room_id.to_owned(), session_id.to_owned());
    }

    pub(crate) fn unmount_ops(&self) {
        self.state.lock().unwrap().ops_mounted = false;
    }

    pub(crate) fn submitted_ops(&self) -> Vec<Value> {
        self.state.lock().unwrap().submitted.clone()
    }

    pub(crate) fn tool_calls(&self) -> Vec<(String, Value)> {
        self.state.lock().unwrap().tool_calls.clone()
    }

    pub(crate) fn set_sandbox_runtime(&self, runtime_id: Option<&str>) {
        self.state.lock().unwrap().sandbox_runtime_id = runtime_id.map(str::to_owned);
    }

    pub(crate) fn set_sandbox_fail(&self, msg: Option<&str>) {
        self.state.lock().unwrap().sandbox_fail_msg = msg.map(str::to_owned);
    }

    pub(crate) fn set_session_tree_fail(&self, msg: Option<&str>) {
        self.state.lock().unwrap().session_tree_fail = msg.map(str::to_owned);
    }

    pub(crate) fn sandbox_calls(&self) -> Vec<(String, Value)> {
        self.state.lock().unwrap().sandbox_calls.clone()
    }

    fn handle_runtimes(&self, method: &str, input: &Value) -> Result<Value, HostError> {
        let s = self.state.lock().unwrap();
        match method {
            "get_thread_sandbox" => {
                let sid = input["session_id"].as_str().unwrap_or("");
                Ok(json!({ "session_id": sid, "runtime_id": s.sandbox_runtime_id }))
            }
            "list" => {
                let runtimes = s
                    .sandbox_runtime_id
                    .as_ref()
                    .map(|id| {
                        vec![json!({
                            "id": id,
                            "plugin_id": "test.sandbox",
                            "service": "service.test_sandbox",
                            "label": "Test Sandbox",
                            "icon": "box",
                            "description": "test",
                            "readiness": "ready"
                        })]
                    })
                    .unwrap_or_default();
                Ok(json!({ "runtimes": runtimes, "default_runtime_id": "local" }))
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_test_sandbox(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut s = self.state.lock().unwrap();
        s.sandbox_calls.push((method.to_owned(), input));
        if let Some(ref msg) = s.sandbox_fail_msg {
            Ok(json!({
                "ok": false,
                "summary": "exit 1",
                "output": msg,
                "additions": 0,
                "deletions": 0,
                "exit_code": 1
            }))
        } else {
            Ok(json!({
                "ok": true,
                "summary": "exit 0",
                "output": "ok",
                "additions": 0,
                "deletions": 0,
                "exit_code": 0
            }))
        }
    }

    fn tree_node(s: &MockState, room: &str, id: &str, name: &str) -> SessionTreeNode {
        let parent_id = s.parents.get(id).cloned().or_else(|| {
            s.roots
                .get(room)
                .filter(|root| root.as_str() != id)
                .cloned()
        });
        SessionTreeNode {
            session_id: id.to_owned(),
            scope_id: room.to_owned(),
            name: (!name.is_empty()).then(|| name.to_owned()),
            parent_id,
            ..SessionTreeNode::default()
        }
    }

    fn handle_session_tree(&self, method: &str, input: &Value) -> Result<Value, HostError> {
        let s = self.state.lock().unwrap();
        if let Some(msg) = s.session_tree_fail.as_deref() {
            return Err(HostError::new("transient", msg));
        }
        match method {
            METHOD_GET_NODE => {
                let req: GetNodeReq = serde_json::from_value(input.clone()).unwrap();
                let found = s
                    .sessions
                    .iter()
                    .find(|(_, sid, _)| sid == &req.session_id)
                    .ok_or_else(|| {
                        HostError::new("session_not_found", format!("missing {}", req.session_id))
                    })?;
                Ok(serde_json::to_value(Self::tree_node(&s, &found.0, &found.1, &found.2)).unwrap())
            }
            METHOD_LIST_NODES => {
                let req: ListNodesReq = serde_json::from_value(input.clone()).unwrap();
                let nodes: Vec<SessionTreeNode> = s
                    .sessions
                    .iter()
                    .filter(|(room, _, _)| req.scope_id.as_deref().is_none_or(|id| id == room))
                    .map(|(room, id, name)| Self::tree_node(&s, room, id, name))
                    .collect();
                Ok(serde_json::to_value(ListNodesRes { nodes }).unwrap())
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    async fn handle_op_submit(&self, input: Value) -> Result<Value, HostError> {
        {
            let mut s = self.state.lock().unwrap();
            if !s.ops_mounted {
                return Err(HostError::new("service_not_found", OPS_SERVICE));
            }
            s.submitted.push(input.clone());
        }
        let room_root = self
            .state
            .lock()
            .unwrap()
            .roots
            .get(input["room_id"].as_str().unwrap_or(""))
            .cloned();
        let runs_at_once = input["class"] == "auto"
            || (input["class"] == "delegated"
                && room_root.is_some()
                && room_root.as_deref() == input["actor_session"].as_str());
        let operation = if runs_at_once {
            self.run_approved_op(&input).await
        } else {
            json!({
                "id": "op_1",
                "state": "pending",
                "decider": room_root.map(|root| json!({ "kind": "session", "session": root })),
            })
        };
        Ok(json!({ "operation": operation }))
    }

    pub(crate) async fn run_approved_op(&self, input: &Value) -> Value {
        let exec = json!({
            "op_id": "op_1",
            "kind": input["kind"],
            "room_id": input["room_id"],
            "actor": { "session": input["actor_session"] },
            "args": input["args"],
            "requested_by": input["plugin_id"],
        });
        let host: Arc<dyn Host> = self.me.upgrade().unwrap();
        let ran =
            api::dispatch(&self.ops_state, host, (SERVICE, "execute_approved"), exec).await;
        match ran {
            Ok(output) => json!({
                "id": "op_1",
                "state": "done",
                "result": { "ok": true, "summary": "ok", "output": output }
            }),
            Err(err) => json!({
                "id": "op_1",
                "state": "failed",
                "result": { "ok": false, "summary": err.message, "cause": err.code }
            }),
        }
    }

    pub(crate) fn set_token(&self, token: &str) {
        self.state.lock().unwrap().token = token.to_owned();
    }

    pub(crate) fn set_http_hook(&self, hook: Arc<HttpHook>) {
        self.state.lock().unwrap().http_hook = Some(hook);
    }

    pub(crate) fn cred_fetches(&self) -> usize {
        self.state.lock().unwrap().cred_fetches
    }

    pub(crate) fn raw_put(&self, namespace: &str, key: &str, value: Value) {
        let mut s = self.state.lock().unwrap();
        s.kv.insert((namespace.to_owned(), key.to_owned()), value);
    }

    pub(crate) fn holds(&self) -> Vec<RecordedHold> {
        self.state.lock().unwrap().holds.clone()
    }

    pub(crate) fn notices(&self) -> Vec<RecordedNotice> {
        self.state.lock().unwrap().notices.clone()
    }

    pub(crate) fn add_pull(&self, mut p: MockPull) {
        if p.state.is_empty() {
            p.state = "OPEN".to_owned();
        }
        if p.author.is_empty() {
            p.author = "owner-account".to_owned();
        }
        if p.head.is_empty() {
            p.head = "head1".to_owned();
        }
        if p.head_repo.is_empty() {
            p.head_repo = p.repo.clone();
        }
        if p.title.is_empty() {
            p.title = format!("PR {}", p.number);
        }
        let mut s = self.state.lock().unwrap();
        let ts = s.next_ts();
        if p.created_at.is_empty() {
            p.created_at = ts.clone();
        }
        if p.updated_at.is_empty() {
            p.updated_at = ts;
        }
        s.pulls.insert((p.repo.clone(), p.number), p);
    }

    pub(crate) fn edit_pull(&self, repo: &str, number: i64, f: impl FnOnce(&mut MockPull)) {
        let mut s = self.state.lock().unwrap();
        let ts = s.next_ts();
        if let Some(p) = s.pulls.get_mut(&(repo.to_owned(), number)) {
            f(p);
            p.updated_at = ts;
        }
    }

    pub(crate) fn add_issue(&self, mut i: MockIssue) {
        if i.state.is_empty() {
            i.state = "OPEN".to_owned();
        }
        if i.author.is_empty() {
            i.author = "owner-account".to_owned();
        }
        if i.title.is_empty() {
            i.title = format!("Issue {}", i.number);
        }
        let mut s = self.state.lock().unwrap();
        let ts = s.next_ts();
        if i.created_at.is_empty() {
            i.created_at = ts.clone();
        }
        if i.updated_at.is_empty() {
            i.updated_at = ts;
        }
        s.issues.insert((i.repo.clone(), i.number), i);
    }

    pub(crate) fn edit_issue(&self, repo: &str, number: i64, f: impl FnOnce(&mut MockIssue)) {
        let mut s = self.state.lock().unwrap();
        let ts = s.next_ts();
        if let Some(i) = s.issues.get_mut(&(repo.to_owned(), number)) {
            f(i);
            i.updated_at = ts;
        }
    }

    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut s = self.state.lock().unwrap();
        match method {
            "kv_get" => {
                let req: KvGetReq = serde_json::from_value(input).unwrap();
                let value = s.kv.get(&(req.namespace, req.key)).cloned();
                Ok(json!({ "value": value }))
            }
            "kv_put" => {
                let req: KvPutReq = serde_json::from_value(input).unwrap();
                s.kv.insert((req.namespace, req.key), req.value);
                Ok(json!({}))
            }
            "kv_delete" => {
                let req: KvDeleteReq = serde_json::from_value(input).unwrap();
                s.kv.remove(&(req.namespace, req.key));
                Ok(json!({}))
            }
            "kv_list" => {
                let ns = input.get("namespace").and_then(Value::as_str).unwrap_or("");
                let prefix = input.get("prefix").and_then(Value::as_str).unwrap_or("");
                let entries: Vec<Value> = s
                    .kv
                    .iter()
                    .filter(|((n, k), _)| n == ns && k.starts_with(prefix))
                    .map(|((_, k), v)| json!({ "key": k, "value": v }))
                    .collect();
                Ok(json!({ "entries": entries }))
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_http(&self, input: Value) -> Result<Value, HostError> {
        let req: HttpRequest = serde_json::from_value(input).unwrap();
        let hook = self.state.lock().unwrap().http_hook.clone();
        if let Some(hook) = hook
            && let Some(resp) = hook(&req)
        {
            return Ok(serde_json::to_value(resp).unwrap());
        }
        let s = self.state.lock().unwrap();
        let path = req
            .url
            .strip_prefix("https://api.github.com")
            .unwrap_or(&req.url);
        let resp = if req.method == "POST" && path == "/graphql" {
            serve_mock_graphql(&s, req.body.as_deref().unwrap_or(""))
        } else {
            serve_mock_rest(&s, &req.method, path)
        };
        Ok(serde_json::to_value(resp).unwrap())
    }
}

impl Host for MockHost {
    fn gate(&self) -> &Gate {
        &self.gate
    }

    fn log(&self, _level: &str, message: &str) {
        self.logs.lock().unwrap().push(message.to_owned());
    }

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service == OPS_SERVICE && method == "op_submit" {
            return Box::pin(self.handle_op_submit(input));
        }
        let res = match service {
            services::STORAGE => self.handle_storage(method, input),
            services::HTTP => self.handle_http(input),
            services::GITHUB if method == "get_credential" => {
                let mut s = self.state.lock().unwrap();
                s.cred_fetches += 1;
                Ok(json!({ "token": s.token, "scheme": "Bearer" }))
            }
            services::TIMER => {
                self.state.lock().unwrap().timers.push(method.to_owned());
                Ok(json!({}))
            }
            RESPONSIBILITIES_SERVICE => {
                self.state.lock().unwrap().holds.push(RecordedHold {
                    action: method.to_owned(),
                    session_id: input["session_id"].as_str().unwrap_or("").to_owned(),
                    kind: input["kind"].as_str().unwrap_or("").to_owned(),
                    id: input["id"].as_str().unwrap_or("").to_owned(),
                });
                Ok(json!({}))
            }
            SESSION_INBOX if method == METHOD_DELIVER => {
                let req: DeliverReq = serde_json::from_value(input).unwrap();
                let mut s = self.state.lock().unwrap();
                s.notices.push(RecordedNotice {
                    target_session_id: req.session_id,
                    kind: req.kind,
                    wake: req.wake,
                    text: req.text,
                });
                Ok(serde_json::to_value(DeliverRes {
                    delivered: true,
                    woke: req.wake,
                })
                .unwrap())
            }
            SESSION_TREE => self.handle_session_tree(method, &input),
            services::TOOLS => {
                self.state
                    .lock()
                    .unwrap()
                    .tool_calls
                    .push((method.to_owned(), input));
                Ok(json!({}))
            }
            services::RUNTIMES => self.handle_runtimes(method, &input),
            "service.test_sandbox" => self.handle_test_sandbox(method, input),
            _ => Err(HostError::new("service_not_found", service)),
        };
        Box::pin(async move { res })
    }

    fn now_ms(&self) -> i64 {
        self.state.lock().unwrap().now_ms
    }
}

pub(crate) async fn call_owner(
    state: &PluginState,
    host: &Arc<MockHost>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let h: Arc<dyn Host> = Arc::clone(host) as Arc<dyn Host>;
    api::dispatch(state, h, (SERVICE, method), input).await
}

pub(crate) async fn call_session(
    state: &PluginState,
    host: &Arc<MockHost>,
    who: (&str, &str),
    method: &str,
    payload: Value,
) -> Result<Value, HostError> {
    let h: Arc<dyn Host> = Arc::clone(host) as Arc<dyn Host>;
    let env = json!({
        "session_id": who.0,
        "room_id": who.1,
        "payload": payload,
    });
    let link_method = format!("link_{method}");
    api::dispatch(state, h, (SERVICE, &link_method), env).await
}

fn ok_json(val: Value) -> HttpResponse {
    HttpResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: serde_json::to_string(&val).unwrap(),
    }
}

fn serve_mock_rest(s: &MockState, method: &str, path: &str) -> HttpResponse {
    let clean = path.split('?').next().unwrap_or(path);
    if method == "GET" && clean == "/user" {
        return ok_json(json!({
            "id": 42,
            "login": "owner-account",
            "name": "Owner Account"
        }));
    }
    let parts: Vec<&str> = clean.trim_matches('/').split('/').collect();
    if parts.len() < 3 || parts[0] != "repos" {
        return HttpResponse {
            status: 404,
            headers: BTreeMap::new(),
            body: r#"{"message":"Not Found"}"#.to_owned(),
        };
    }
    let repo = format!("{}/{}", parts[1], parts[2]);
    let rest = parts[3..].join("/");
    if method == "GET" && rest.is_empty() {
        return ok_json(json!({ "default_branch": "main" }));
    }
    if method == "GET" && rest.starts_with("git/ref/heads/") {
        return ok_json(json!({ "object": { "sha": "base" } }));
    }
    if method == "GET" && rest == "issues" {
        return serve_issues_feed(s, &repo);
    }
    if method == "GET" && rest == "issues/comments" {
        return serve_comments_feed(s, &repo);
    }
    if method == "GET" && rest == "issues/events" {
        return serve_events_feed(s, &repo);
    }
    if method == "GET" && rest == "pulls/comments" {
        return ok_json(json!([]));
    }
    if method == "GET" && parts.len() == 5 && parts[3] == "pulls" {
        return serve_single_pull(s, &repo, parts[4]);
    }
    if method == "GET" && parts.len() == 5 && parts[3] == "issues" {
        return serve_single_issue(s, &repo, parts[4]);
    }
    HttpResponse {
        status: 404,
        headers: BTreeMap::new(),
        body: r#"{"message":"Not Found"}"#.to_owned(),
    }
}

fn serve_single_pull(s: &MockState, repo: &str, num_str: &str) -> HttpResponse {
    let Ok(num) = num_str.parse::<i64>() else {
        return HttpResponse {
            status: 404,
            headers: BTreeMap::new(),
            body: r#"{"message":"Not Found"}"#.to_owned(),
        };
    };
    let Some(p) = s.pulls.get(&(repo.to_owned(), num)) else {
        return HttpResponse {
            status: 404,
            headers: BTreeMap::new(),
            body: r#"{"message":"Not Found"}"#.to_owned(),
        };
    };
    let state = if p.state == "OPEN" { "open" } else { "closed" };
    ok_json(json!({
        "number": p.number,
        "html_url": format!("https://github.com/{}/pull/{}", p.repo, p.number),
        "title": p.title,
        "draft": p.draft,
        "state": state,
        "merged": p.state == "MERGED",
        "user": { "login": p.author },
        "head": { "sha": p.head, "ref": p.head_branch, "repo": { "full_name": p.head_repo } },
        "base": { "repo": { "full_name": p.repo } },
        "labels": [],
        "assignees": [],
        "body": ""
    }))
}

fn serve_single_issue(s: &MockState, repo: &str, num_str: &str) -> HttpResponse {
    let Ok(num) = num_str.parse::<i64>() else {
        return HttpResponse {
            status: 404,
            headers: BTreeMap::new(),
            body: r#"{"message":"Not Found"}"#.to_owned(),
        };
    };
    if let Some(p) = s.pulls.get(&(repo.to_owned(), num)) {
        return ok_json(json!({
            "number": p.number,
            "html_url": format!("https://github.com/{}/pull/{}", p.repo, p.number),
            "title": p.title,
            "state": "open",
            "user": { "login": p.author },
            "pull_request": { "merged_at": null },
            "repository_url": format!("https://api.github.com/repos/{repo}")
        }));
    }
    let Some(i) = s.issues.get(&(repo.to_owned(), num)) else {
        return HttpResponse {
            status: 404,
            headers: BTreeMap::new(),
            body: r#"{"message":"Not Found"}"#.to_owned(),
        };
    };
    let labels: Vec<Value> = i.labels.iter().map(|l| json!({ "name": l })).collect();
    let assignees: Vec<Value> = i.assignees.iter().map(|a| json!({ "login": a })).collect();
    ok_json(json!({
        "number": i.number,
        "html_url": format!("https://github.com/{}/issues/{}", i.repo, i.number),
        "title": i.title,
        "state": i.state.to_lowercase(),
        "body": i.body,
        "user": { "login": i.author },
        "labels": labels,
        "assignees": assignees,
        "repository_url": format!("https://api.github.com/repos/{repo}")
    }))
}

fn serve_issues_feed(s: &MockState, repo: &str) -> HttpResponse {
    let mut out = Vec::new();
    for ((r, _), i) in &s.issues {
        if r != repo {
            continue;
        }
        let labels: Vec<Value> = i.labels.iter().map(|l| json!({ "name": l })).collect();
        let assignees: Vec<Value> = i.assignees.iter().map(|a| json!({ "login": a })).collect();
        out.push(json!({
            "number": i.number,
            "html_url": format!("https://github.com/{}/issues/{}", i.repo, i.number),
            "title": i.title,
            "state": i.state.to_lowercase(),
            "body": i.body,
            "user": { "login": i.author },
            "labels": labels,
            "assignees": assignees,
            "created_at": i.created_at,
            "updated_at": i.updated_at
        }));
    }
    for ((r, _), p) in &s.pulls {
        if r != repo {
            continue;
        }
        out.push(json!({
            "number": p.number,
            "html_url": format!("https://github.com/{}/pull/{}", p.repo, p.number),
            "title": p.title,
            "draft": p.draft,
            "state": if p.state == "OPEN" { "open" } else { "closed" },
            "body": "",
            "user": { "login": p.author },
            "pull_request": { "merged_at": if p.state == "MERGED" { json!(p.updated_at) } else { Value::Null } },
            "created_at": p.created_at,
            "updated_at": p.updated_at
        }));
    }
    ok_json(Value::Array(out))
}

fn serve_comments_feed(s: &MockState, repo: &str) -> HttpResponse {
    let mut out = Vec::new();
    for ((r, _), p) in &s.pulls {
        if r != repo {
            continue;
        }
        for (id, author, body) in &p.comments {
            out.push(json!({
                "id": id,
                "body": body,
                "user": { "login": author },
                "html_url": format!("https://github.com/{repo}/pull/{}#c{id}", p.number),
                "issue_url": format!("https://api.github.com/repos/{repo}/issues/{}", p.number),
                "created_at": p.updated_at,
                "updated_at": p.updated_at
            }));
        }
    }
    for ((r, _), i) in &s.issues {
        if r != repo {
            continue;
        }
        for (id, author, body) in &i.comments {
            out.push(json!({
                "id": id,
                "body": body,
                "user": { "login": author },
                "html_url": format!("https://github.com/{repo}/issues/{}#c{id}", i.number),
                "issue_url": format!("https://api.github.com/repos/{repo}/issues/{}", i.number),
                "created_at": i.updated_at,
                "updated_at": i.updated_at
            }));
        }
    }
    ok_json(Value::Array(out))
}

fn serve_events_feed(s: &MockState, repo: &str) -> HttpResponse {
    let mut out = Vec::new();
    for ((r, _), i) in &s.issues {
        if r != repo {
            continue;
        }
        for (id, ev, actor, extra) in &i.events {
            let mut obj = json!({
                "id": id,
                "event": ev,
                "actor": { "login": actor },
                "created_at": i.updated_at,
                "issue": {
                    "number": i.number,
                    "html_url": format!("https://github.com/{repo}/issues/{}", i.number),
                    "title": i.title,
                    "state": i.state.to_lowercase(),
                    "user": { "login": i.author }
                }
            });
            if let (Some(map), Some(ex)) = (obj.as_object_mut(), extra.as_object()) {
                for (k, v) in ex {
                    map.insert(k.clone(), v.clone());
                }
            }
            out.push(obj);
        }
    }
    ok_json(Value::Array(out))
}

fn serve_mock_graphql(s: &MockState, body: &str) -> HttpResponse {
    let parsed: Value = serde_json::from_str(body).unwrap();
    let query = parsed["query"].as_str().unwrap_or("");
    let Some(vars) = parsed["variables"].as_object() else {
        return ok_json(json!({ "data": { "viewer": { "login": "owner-account" } } }));
    };
    let repo = format!(
        "{}/{}",
        vars.get("owner").and_then(Value::as_str).unwrap_or(""),
        vars.get("name").and_then(Value::as_str).unwrap_or("")
    );
    let mut repository = serde_json::Map::new();
    let mut rest = query;
    while let Some(pos) = rest.find(":pullRequest(number:") {
        let prefix = &rest[..pos];
        let after = &rest[pos + 20..];
        let end = after.find(')').unwrap_or(0);
        if let Some(pr_pos) = prefix.rfind("pr")
            && let Ok(alias_n) = prefix[pr_pos + 2..].parse::<i64>()
            && let Ok(pr_n) = after[..end].parse::<i64>()
        {
            if let Some(p) = s.pulls.get(&(repo.clone(), pr_n)) {
                repository.insert(format!("pr{alias_n}"), mock_pull_gql(p));
            } else {
                repository.insert(format!("pr{alias_n}"), Value::Null);
            }
        }
        rest = &after[end..];
    }
    ok_json(json!({
        "data": {
            "viewer": { "login": "owner-account" },
            "repository": repository
        }
    }))
}

fn mock_pull_gql(p: &MockPull) -> Value {
    let rollup = if p.rollup.is_empty() {
        Value::Null
    } else {
        let (status, conclusion) = match p.rollup.as_str() {
            "PENDING" | "EXPECTED" => ("IN_PROGRESS", Value::Null),
            "FAILURE" | "ERROR" => ("COMPLETED", json!("FAILURE")),
            _ => ("COMPLETED", json!("SUCCESS")),
        };
        json!({
            "state": p.rollup,
            "contexts": {
                "totalCount": 1,
                "nodes": [{ "__typename": "CheckRun", "name": "build", "status": status, "conclusion": conclusion }]
            }
        })
    };
    let oid = if p.rollup_head.is_empty() {
        p.head.as_str()
    } else {
        p.rollup_head.as_str()
    };
    json!({
        "number": p.number,
        "state": p.state,
        "merged": p.state == "MERGED",
        "headRefOid": p.head,
        "headRefName": p.head_branch,
        "headRepository": { "nameWithOwner": p.head_repo },
        "mergeable": if p.mergeable.is_empty() { "MERGEABLE" } else { p.mergeable.as_str() },
        "mergeStateStatus": if p.merge_state.is_empty() { "CLEAN" } else { p.merge_state.as_str() },
        "reviewDecision": if p.review_decision.is_empty() { Value::Null } else { json!(p.review_decision) },
        "latestOpinionatedReviews": { "nodes": [] },
        "commits": { "nodes": [{ "commit": { "oid": oid, "checkSuites": { "totalCount": 0, "nodes": [] }, "statusCheckRollup": rollup } }] },
        "reviews": { "nodes": [] },
        "comments": { "nodes": [] }
    })
}
