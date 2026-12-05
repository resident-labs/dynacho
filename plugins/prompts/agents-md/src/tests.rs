use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::projects::{
    GetSessionProjectReq, ListSessionProjectsRes, LocalFsReadReq, LocalFsReadRes, ProjectInfo,
    SessionProjectRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde_json::{Value, json};

use crate::handler;
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::ID;
use crate::models::{AgentsMdConfig, SystemPromptPayload};

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    files: Mutex<BTreeMap<String, String>>,
    project_root: Option<String>,
    default_project_root: Option<String>,
    projects_available: bool,
}

impl FakeHost {
    fn add_file(&self, path: &str, content: &str) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_owned(), content.to_owned());
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::PROJECTS, "get_session_project") => self.get_project(input),
            (services::PROJECTS, "list_session_projects") => self.list_session_projects(),
            (services::FS_LOCAL, "read") => self.read_local(input),
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
            )),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let value = self
            .kv
            .lock()
            .unwrap()
            .get(&(req.namespace, req.key))
            .cloned();
        encode(&KvGetRes { value })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        self.kv
            .lock()
            .unwrap()
            .insert((req.namespace, req.key), req.value);
        Ok(Value::Null)
    }

    fn get_project(&self, input: Value) -> Result<Value, HostError> {
        if !self.projects_available {
            return Err(HostError::new("service_not_found", "no projects"));
        }
        let req: GetSessionProjectReq = decode(input)?;
        let root = self.project_root.as_ref().or(self.default_project_root.as_ref());
        let project = root.map(|root| ProjectInfo {
            id: "p1".to_owned(),
            name: "demo".to_owned(),
            root_path: root.clone(),
            git_branch: None,
            changed_count: 0,
        });
        encode(&SessionProjectRes {
            session_id: req.session_id,
            project,
        })
    }

    fn list_session_projects(&self) -> Result<Value, HostError> {
        if !self.projects_available {
            return Err(HostError::new("service_not_found", "no projects"));
        }
        let assignments = self
            .project_root
            .as_ref()
            .map(|_| BTreeMap::from([("s1".to_owned(), "p1".to_owned())]))
            .unwrap_or_default();
        encode(&ListSessionProjectsRes { assignments })
    }

    fn read_local(&self, input: Value) -> Result<Value, HostError> {
        let req: LocalFsReadReq = decode(input)?;
        let full = if req.root == "/" {
            format!("/{}", req.path)
        } else {
            format!("{}/{}", req.root.trim_end_matches('/'), req.path)
        };
        let content = self
            .files
            .lock()
            .unwrap()
            .get(&full)
            .cloned()
            .ok_or_else(|| HostError::new("not_found", format!("missing {full}")))?;
        encode(&LocalFsReadRes {
            total_lines: content.lines().count() as u32,
            content,
        })
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = self.handle(service, method, input);
        Box::pin(async move { res })
    }
}

#[test]
fn loads_extra_and_project_paths_deduplicated_and_ignores_missing() {
    let host = FakeHost {
        project_root: Some("/work/demo".to_owned()),
        projects_available: true,
        ..FakeHost::default()
    };
    host.add_file("/box/pi/AGENTS.md", "Global rules.");
    host.add_file("/work/demo/AGENTS.md", "Project rules.");

    let cfg = encode(&AgentsMdConfig {
        extra_paths: vec![
            "/box/pi/AGENTS.md".to_owned(),
            "/box/missing/AGENTS.md".to_owned(),
            "/work/demo/AGENTS.md".to_owned(),
        ],
        max_bytes_per_file: 32_768,
    })
    .unwrap();
    block_on(handler::apply_mount_config(&host, cfg));

    let payload = encode(&SystemPromptPayload {
        session_id: "s1".to_owned(),
        base: String::new(),
        sections: Vec::new(),
    })
    .unwrap();
    let out: SystemPromptPayload =
        decode(block_on(handler::on_system_prompt(&host, payload)).unwrap()).unwrap();
    assert_eq!(out.sections.len(), 1);
    assert_eq!(out.sections[0].id, ID);
    let text = &out.sections[0].content;
    assert_eq!(
        text,
        "<project_instructions source=\"standing\">\nGlobal rules.\n</project_instructions>\n\n\
         <project_instructions source=\"standing\">\nProject rules.\n</project_instructions>"
    );
    assert!(!text.contains("/box/pi/AGENTS.md"));
    assert!(!text.contains("/work/demo/AGENTS.md"));
}

#[test]
fn labels_standing_and_bound_project_without_host_paths() {
    let host = FakeHost {
        project_root: Some("/work/demo".to_owned()),
        projects_available: true,
        ..FakeHost::default()
    };
    host.add_file("/box/pi/AGENTS.md", "Global rules.");
    host.add_file("/work/demo/AGENTS.md", "Project rules.");

    let cfg = encode(&AgentsMdConfig {
        extra_paths: vec!["/box/pi/AGENTS.md".to_owned()],
        max_bytes_per_file: 32_768,
    })
    .unwrap();
    block_on(handler::apply_mount_config(&host, cfg));

    let payload = encode(&SystemPromptPayload {
        session_id: "s1".to_owned(),
        base: String::new(),
        sections: Vec::new(),
    })
    .unwrap();
    let out: SystemPromptPayload =
        decode(block_on(handler::on_system_prompt(&host, payload)).unwrap()).unwrap();
    assert_eq!(out.sections.len(), 1);
    assert_eq!(out.sections[0].id, ID);
    assert_eq!(
        out.sections[0].content,
        "<project_instructions source=\"standing\">\nGlobal rules.\n</project_instructions>\n\n\
         <project_instructions source=\"project\">\nProject rules.\n</project_instructions>"
    );
}

#[test]
fn empty_mount_payload_preserves_stored_config() {
    let host = FakeHost::default();
    host.add_file("/box/pi/AGENTS.md", "Persisted rules.");

    let cfg = encode(&AgentsMdConfig {
        extra_paths: vec!["/box/pi/AGENTS.md".to_owned()],
        max_bytes_per_file: 1024,
    })
    .unwrap();
    block_on(handler::apply_mount_config(&host, cfg));
    block_on(handler::apply_mount_config(&host, Value::Null));
    block_on(handler::apply_mount_config(&host, json!({})));

    let payload = encode(&SystemPromptPayload {
        session_id: "s1".to_owned(),
        base: String::new(),
        sections: Vec::new(),
    })
    .unwrap();
    let out: SystemPromptPayload =
        decode(block_on(handler::on_system_prompt(&host, payload)).unwrap()).unwrap();
    assert_eq!(out.sections.len(), 1);
    assert!(out.sections[0].content.contains("Persisted rules."));
}

#[test]
fn truncates_large_files_on_utf8_boundary_and_degrades_without_projects() {
    let host = FakeHost {
        projects_available: false,
        ..FakeHost::default()
    };
    host.add_file("/box/pi/AGENTS.md", "héllo world");
    let cfg = encode(&AgentsMdConfig {
        extra_paths: vec!["/box/pi/AGENTS.md".to_owned()],
        max_bytes_per_file: 2,
    })
    .unwrap();
    block_on(handler::apply_mount_config(&host, cfg));

    let payload = encode(&SystemPromptPayload {
        session_id: "s1".to_owned(),
        base: String::new(),
        sections: Vec::new(),
    })
    .unwrap();
    let out: SystemPromptPayload =
        decode(block_on(handler::on_system_prompt(&host, payload)).unwrap()).unwrap();
    assert_eq!(out.sections.len(), 1);
    assert!(out.sections[0].content.contains("\nh\n</project_instructions>"));
}

#[test]
fn a_session_with_no_bound_project_gets_no_project_agents_md_even_when_a_default_exists() {
    let host = FakeHost {
        default_project_root: Some("/work/default".to_owned()),
        projects_available: true,
        ..FakeHost::default()
    };
    host.add_file("/work/default/AGENTS.md", "Default project rules.");

    let payload = encode(&SystemPromptPayload {
        session_id: "s1".to_owned(),
        base: String::new(),
        sections: Vec::new(),
    })
    .unwrap();
    let out: SystemPromptPayload =
        decode(block_on(handler::on_system_prompt(&host, payload)).unwrap()).unwrap();
    assert!(out.sections.is_empty());
}
