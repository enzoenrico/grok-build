//! Cursor Cloud Agents HTTP API. ACP `session/prompt` does not create a cloud agent.
//! A message that starts with `&` and a task is sent here. The pager owns the job list, so one
//! session can have many runs. `& <task>` starts another job, or follows the job `/cloud <id>` focused.
//! `&` and `& status` read that focused job. `& cancel` stops it. A run that is still going is followed
//! on its event stream.
//!
//! Auth matches `agent login`. The session token is sent as Bearer to `https://api2.cursor.sh`,
//! the same backend `agent` uses for `StartBackgroundComposerFromSnapshot`. `CURSOR_AUTH_TOKEN`,
//! then `CURSOR_API_KEY`, then the stored access token, then a stored API key. A `crsr_` key is
//! exchanged for a session token first, which is what the CLI does before calling that backend.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloudAgent {
    pub id: String,
    pub url: Option<String>,
    pub run_id: Option<String>,
    pub run_status: Option<String>,
    pub result: Option<String>,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudEvent {
    Assistant(String),
    ToolDone {
        name: String,
    },
    Result {
        status: String,
        text: String,
        pr_url: Option<String>,
    },
    Error {
        message: String,
    },
}

pub(crate) fn run_is_terminal(status: Option<&str>) -> bool {
    matches!(status, Some("FINISHED" | "ERROR" | "CANCELLED" | "EXPIRED"))
}

pub(crate) fn event_text(event: &CloudEvent, saw_assistant: bool) -> Option<String> {
    match event {
        CloudEvent::Assistant(text) => Some(text.clone()),
        CloudEvent::ToolDone { name } => Some(format!("Tool {name}\n")),
        CloudEvent::Result {
            status,
            text,
            pr_url,
        } => {
            let mut msg = format!("Run {status}.\n");
            if !saw_assistant && !text.is_empty() {
                msg.push_str(text);
                if !text.ends_with('\n') {
                    msg.push('\n');
                }
            }
            if let Some(url) = pr_url {
                msg.push_str(url);
                msg.push('\n');
            }
            Some(msg)
        }
        CloudEvent::Error { message } => Some(format!("Cloud agent run failed. {message}\n")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudAuth {
    Basic(String),
    Bearer(String),
}

#[derive(Debug, Clone, Deserialize, Default)]
pub(crate) struct StoredLogin {
    #[serde(default, rename = "accessToken")]
    access_token: Option<String>,
    #[serde(default, rename = "apiKey")]
    api_key: Option<String>,
}

pub(crate) const LOGIN_REQUIRED: &str =
    "Run `agent login`, or set CURSOR_API_KEY, to send this to a Cursor cloud agent.";

pub(crate) const CLOUD_API_DEFAULT: &str = "https://api2.cursor.sh";

const SERVICE: &str = "aiserver.v1.BackgroundComposerService";

pub(crate) fn cloud_api_base() -> String {
    for key in ["CURSOR_CLOUD_API", "CURSOR_API_ENDPOINT"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim();
            if !value.is_empty() {
                return value.to_owned();
            }
        }
    }
    CLOUD_API_DEFAULT.to_owned()
}

pub(crate) fn resolve_cloud_auth() -> Result<CloudAuth, String> {
    let auth_token = std::env::var("CURSOR_AUTH_TOKEN").ok();
    let api_key = std::env::var("CURSOR_API_KEY").ok();
    let stored = read_stored_login()?;
    cloud_auth_from_sources(auth_token.as_deref(), api_key.as_deref(), stored.as_ref())
}

pub(crate) fn cloud_auth_from_sources(
    auth_token: Option<&str>,
    api_key: Option<&str>,
    stored: Option<&StoredLogin>,
) -> Result<CloudAuth, String> {
    if let Some(token) = nonempty(auth_token) {
        return Ok(CloudAuth::Bearer(token.to_owned()));
    }
    if let Some(key) = nonempty(api_key) {
        return Ok(CloudAuth::Bearer(key.to_owned()));
    }
    if let Some(stored) = stored {
        if let Some(token) = nonempty(stored.access_token.as_deref()) {
            return Ok(CloudAuth::Bearer(token.to_owned()));
        }
        if let Some(key) = nonempty(stored.api_key.as_deref()) {
            return Ok(CloudAuth::Bearer(key.to_owned()));
        }
    }
    Err(LOGIN_REQUIRED.to_owned())
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn read_stored_login() -> Result<Option<StoredLogin>, String> {
    #[cfg(target_os = "macos")]
    if keychain_is_default_store()
        && let Some(login) = read_macos_keychain()
        && (nonempty(login.access_token.as_deref()).is_some()
            || nonempty(login.api_key.as_deref()).is_some())
    {
        return Ok(Some(login));
    }
    read_auth_file()
}

fn read_auth_file() -> Result<Option<StoredLogin>, String> {
    let path = cursor_auth_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(format!(
                "Cursor login file at {} could not be read. Run `agent login` again.",
                path.display()
            ));
        }
    };
    serde_json::from_str(&text).map(Some).map_err(|_| {
        format!(
            "Cursor login file at {} could not be read. Run `agent login` again.",
            path.display()
        )
    })
}

fn cursor_auth_path() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let xdg = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from);
    let appdata = std::env::var("APPDATA")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from);
    cursor_auth_path_for(
        std::env::consts::OS,
        &home,
        xdg.as_deref(),
        appdata.as_deref(),
    )
}

fn cursor_auth_path_for(
    os: &str,
    home: &Path,
    xdg_config_home: Option<&Path>,
    appdata: Option<&Path>,
) -> PathBuf {
    match os {
        "windows" => {
            let base = appdata
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join("AppData").join("Roaming"));
            base.join("Cursor").join("auth.json")
        }
        "macos" => home.join(".cursor").join("auth.json"),
        _ => {
            let base = xdg_config_home
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".config"));
            base.join("cursor").join("auth.json")
        }
    }
}

#[cfg(target_os = "macos")]
fn keychain_is_default_store() -> bool {
    !matches!(
        std::env::var("AGENT_CLI_CREDENTIAL_STORE").ok().as_deref(),
        Some("file" | "memory")
    )
}

#[cfg(target_os = "macos")]
fn read_macos_keychain() -> Option<StoredLogin> {
    Some(StoredLogin {
        access_token: keychain_secret("cursor-access-token"),
        api_key: keychain_secret("cursor-api-key"),
    })
}

#[cfg(target_os = "macos")]
fn keychain_secret(service: &str) -> Option<String> {
    let output = std::process::Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            service,
            "-a",
            "cursor-user",
            "-w",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let secret = String::from_utf8(output.stdout).ok()?;
    let secret = secret.trim();
    if secret.is_empty() {
        None
    } else {
        Some(secret.to_owned())
    }
}

fn credential(auth: &CloudAuth) -> &str {
    match auth {
        CloudAuth::Basic(key) | CloudAuth::Bearer(key) => key,
    }
}

fn authorization_header(auth: &CloudAuth) -> String {
    format!("Bearer {}", credential(auth))
}

fn curl_auth_args(auth: &CloudAuth) -> Vec<String> {
    vec![
        "-H".to_owned(),
        format!("Authorization: {}", authorization_header(auth)),
    ]
}

pub(crate) fn handoff_text(prompt: &str) -> Option<String> {
    let rest = prompt.trim().strip_prefix('&')?.trim();
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloudRepo {
    pub url: String,
    pub starting_ref: Option<String>,
}

fn start_body(
    text: &str,
    repo: Option<&CloudRepo>,
    model_id: Option<&str>,
    branch_name: Option<&str>,
) -> Value {
    let mut body = json!({
        "prompt": text,
        "autoBranch": true,
        "returnImmediately": true,
        "source": "CLI",
        "snapshotWorkspaceRootPath": "/workspace",
        "addInitialMessageToResponses": true,
    });
    if let Some(repo) = repo {
        let host = repo.url.trim_start_matches("https://").trim_start_matches("http://");
        body["repoUrl"] = json!(host);
        body["snapshotNameOrId"] = json!(host);
        let mut starting = json!({ "url": repo.url });
        if let Some(starting_ref) = &repo.starting_ref {
            starting["ref"] = json!(starting_ref);
            body["baseBranch"] = json!(starting_ref);
        }
        body["devcontainerStartingPoint"] = starting;
    }
    if let Some(branch_name) = branch_name {
        body["customBranchName"] = json!(branch_name);
    }
    if let Some(model) = model_id.and_then(cloud_model_from_id) {
        let mut details = json!({
            "modelName": model.get("id").and_then(Value::as_str).unwrap_or(""),
        });
        if let Some(id) = model.get("id") {
            details["id"] = id.clone();
        }
        if let Some(params) = model.get("params") {
            details["params"] = params.clone();
        }
        body["modelDetails"] = details;
    }
    body
}

pub(crate) fn cloud_model_from_id(raw: &str) -> Option<Value> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let Some((id, rest)) = raw.split_once('[') else {
        return Some(json!({ "id": raw }));
    };
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let inside = rest.strip_suffix(']').unwrap_or(rest);
    let params: Vec<Value> = inside
        .split(',')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            let key = key.trim();
            let value = value.trim();
            if key.is_empty() || value.is_empty() {
                None
            } else {
                Some(json!({ "id": key, "value": value }))
            }
        })
        .collect();
    if params.is_empty() {
        Some(json!({ "id": id }))
    } else {
        Some(json!({ "id": id, "params": params }))
    }
}

pub(crate) fn normalize_git_remote(remote: &str) -> Option<String> {
    let remote = remote.trim();
    if remote.is_empty() {
        return None;
    }
    let url = if let Some(rest) = remote.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        if host.is_empty() || path.is_empty() || host.contains('/') {
            return None;
        }
        format!("https://{host}/{path}")
    } else if let Some(rest) = remote.strip_prefix("ssh://") {
        let rest = rest.strip_prefix("git@").unwrap_or(rest);
        format!("https://{rest}")
    } else if let Some(rest) = remote.strip_prefix("http://") {
        format!("https://{rest}")
    } else if remote.starts_with("https://") {
        remote.to_owned()
    } else {
        return None;
    };
    let url = strip_userinfo(&url)?;
    let url = trim_repo_url(url);
    let without = url.strip_prefix("https://")?;
    let (host, path) = without.split_once('/')?;
    if host.is_empty() || path.is_empty() {
        None
    } else {
        Some(url)
    }
}

fn strip_userinfo(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    if let Some((userinfo, hostpath)) = rest.split_once('@')
        && !userinfo.contains('/')
    {
        return Some(format!("https://{hostpath}"));
    }
    Some(url.to_owned())
}

fn trim_repo_url(mut url: String) -> String {
    while url.ends_with('/') {
        url.pop();
    }
    if let Some(stripped) = url.strip_suffix(".git") {
        url = stripped.to_owned();
    }
    while url.ends_with('/') {
        url.pop();
    }
    url
}

pub(crate) fn repo_from_cwd(cwd: &std::path::Path) -> Option<CloudRepo> {
    let remote = git_output(cwd, &["remote", "get-url", "origin"])?;
    let url = normalize_git_remote(&remote)?;
    let starting_ref = git_output(cwd, &["symbolic-ref", "--short", "HEAD"]).and_then(|name| {
        let name = name.trim();
        if name.is_empty() || name == "HEAD" {
            None
        } else {
            Some(name.to_owned())
        }
    });
    Some(CloudRepo { url, starting_ref })
}

fn git_output(cwd: &std::path::Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

fn follow_up_body(agent_id: &str, text: &str, model_id: Option<&str>) -> Value {
    let mut body = json!({
        "bcId": agent_id,
        "followup": text,
        "synchronous": false,
        "followupSource": "CLI",
    });
    if let Some(model) = model_id.and_then(cloud_model_from_id) {
        body["modelDetails"] = json!({
            "modelName": model.get("id").and_then(Value::as_str).unwrap_or(""),
        });
    }
    body
}

pub(crate) fn parse_cloud_response(body: &str) -> Result<CloudAgent, String> {
    let value: Value = serde_json::from_str(body).map_err(|err| err.to_string())?;
    let mut agent = CloudAgent {
        id: String::new(),
        url: None,
        run_id: None,
        run_status: None,
        result: None,
        branch: None,
        pr_url: None,
    };
    absorb_cloud_agent(&mut agent, &value);
    if agent.id.is_empty() {
        return Err("cloud agent response has no id".to_owned());
    }
    if agent.url.is_none() {
        agent.url = Some(format!("https://cursor.com/agents/{}", agent.id));
    }
    Ok(agent)
}

fn absorb_cloud_agent(agent: &mut CloudAgent, value: &Value) {
    if let Some(composers) = value.get("composers").and_then(Value::as_array) {
        if let Some(first) = composers.first() {
            absorb_cloud_agent(agent, first);
        }
    }
    for nested in ["composer", "agent", "run"] {
        if let Some(child) = value.get(nested) {
            absorb_cloud_agent(agent, child);
        }
    }
    if let Some(messages) = value.get("conversation").and_then(Value::as_array) {
        if let Some(text) = messages.iter().rev().find_map(|message| {
            message
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        }) {
            agent.result = Some(text.to_owned());
        }
    }
    if agent.id.is_empty() {
        if let Some(id) = text_field(value, &["bcId", "agentId"]) {
            agent.id = id;
        } else if let Some(id) = text_field(value, &["id"])
            && !id.starts_with("run-")
        {
            agent.id = id;
        }
    }
    if agent.url.is_none() {
        agent.url = text_field(value, &["url"]);
    }
    if agent.run_id.is_none() {
        agent.run_id = text_field(value, &["initialRunId", "latestRunId", "runId"]);
    }
    if agent.run_id.is_none()
        && let Some(id) = text_field(value, &["id"])
        && id != agent.id
        && (id.starts_with("run-")
            || value.get("agentId").is_some()
            || value.get("result").is_some())
    {
        agent.run_id = Some(id);
    }
    if let Some(status) = text_field(value, &["status"]) {
        if matches!(status.as_str(), "ACTIVE" | "IDLE") {
            if agent.run_status.is_none() {
                agent.run_status = Some(status);
            }
        } else if !status.is_empty() {
            agent.run_status = Some(status);
        }
    }
    if let Some(result) = text_field(value, &["result"]) {
        agent.result = Some(result);
    }
    if agent.branch.is_none() {
        agent.branch = text_field(value, &["branchName"]);
    }
    if agent.pr_url.is_none() {
        agent.pr_url = text_field(value, &["prUrl"]);
    }
    let (branch, pr) = git_fields(value);
    if agent.branch.is_none() {
        agent.branch = branch;
    }
    if agent.pr_url.is_none() {
        agent.pr_url = pr;
    }
}

fn text_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    })
}

fn pr_url(value: &Value) -> Option<String> {
    git_fields(value).1
}

/// Branch name and pull request URL from a cloud agent or run payload.
fn git_fields(value: &Value) -> (Option<String>, Option<String>) {
    for pointer in ["/run/git/branches", "/git/branches"] {
        let Some(branches) = value.pointer(pointer).and_then(Value::as_array) else {
            continue;
        };
        let branch = branches.iter().find_map(|entry| {
            entry
                .get("branchName")
                .and_then(Value::as_str)
                .or_else(|| entry.get("name").and_then(Value::as_str))
                .map(str::to_owned)
        });
        let pr = branches
            .iter()
            .find_map(|entry| entry.get("prUrl").and_then(Value::as_str))
            .map(str::to_owned);
        if branch.is_some() || pr.is_some() {
            return (branch, pr);
        }
    }
    (None, None)
}

fn refresh(api_base: &str, auth: &CloudAuth, agent: &mut CloudAgent) -> Result<(), String> {
    let listed = rpc(
        api_base,
        auth,
        "ListBackgroundComposers",
        &json!({
            "n": 1,
            "bcId": agent.id,
            "includeStatus": true,
            "includeArchived": true,
        }),
    )?;
    absorb_cloud_agent(agent, &listed);
    let conversation = rpc(
        api_base,
        auth,
        "GetBackgroundComposerConversation",
        &json!({ "bcId": agent.id }),
    )?;
    absorb_cloud_agent(agent, &conversation);
    if agent.url.is_none() && !agent.id.is_empty() {
        agent.url = Some(format!("https://cursor.com/agents/{}", agent.id));
    }
    Ok(())
}

pub(crate) fn refresh_existing(
    api_base: &str,
    auth: &CloudAuth,
    agent_id: &str,
) -> Result<CloudAgent, String> {
    let mut agent = CloudAgent {
        id: agent_id.to_owned(),
        url: None,
        run_id: None,
        run_status: None,
        result: None,
        branch: None,
        pr_url: None,
    };
    refresh(api_base, auth, &mut agent)?;
    Ok(agent)
}

pub(crate) fn cancel_existing(
    api_base: &str,
    auth: &CloudAuth,
    agent_id: &str,
) -> Result<CloudAgent, String> {
    let mut agent = refresh_existing(api_base, auth, agent_id)?;
    if run_is_terminal(agent.run_status.as_deref()) {
        return Ok(agent);
    }
    let _ = rpc(
        api_base,
        auth,
        "PauseBackgroundComposer",
        &json!({ "bcId": agent.id, "source": "CLI" }),
    )?;
    let _ = refresh(api_base, auth, &mut agent);
    if !run_is_terminal(agent.run_status.as_deref()) {
        agent.run_status = Some("CANCELLED".to_owned());
    }
    Ok(agent)
}

pub(crate) fn dispatch(
    api_base: &str,
    auth: &CloudAuth,
    agent_id: Option<&str>,
    text: &str,
    repo: Option<&CloudRepo>,
    model_id: Option<&str>,
) -> Result<CloudAgent, String> {
    let (method, body) = match agent_id {
        Some(id) => (
            "AddAsyncFollowupBackgroundComposer",
            follow_up_body(id, text, model_id),
        ),
        None => (
            "StartBackgroundComposerFromSnapshot",
            start_body(text, repo, model_id, None),
        ),
    };
    let raw = match rpc(api_base, auth, method, &body) {
        Ok(raw) => raw,
        Err(err) if is_agent_busy(&err) => {
            let Some(id) = agent_id else {
                return Err(err);
            };
            let mut agent = refresh_existing(api_base, auth, id)?;
            if agent.result.is_none() {
                agent.result = Some(
                    "Still running, so this task was not sent. Send & status to read it, or & cancel to stop it."
                        .to_owned(),
                );
            }
            return Ok(agent);
        }
        Err(err) => return Err(err),
    };
    let mut agent = parse_cloud_response(&raw.to_string())?;
    let _ = refresh(api_base, auth, &mut agent);
    Ok(agent)
}

/// Create one cloud agent on `branch_name`. A non-2xx response is an error for this member only.
pub(crate) fn create_agent(
    api_base: &str,
    auth: &CloudAuth,
    text: &str,
    repo: Option<&CloudRepo>,
    model_id: Option<&str>,
    branch_name: &str,
) -> Result<CloudAgent, String> {
    let body = start_body(text, repo, model_id, Some(branch_name));
    let raw = rpc(
        api_base,
        auth,
        "StartBackgroundComposerFromSnapshot",
        &body,
    )?;
    let mut agent = parse_cloud_response(&raw.to_string())?;
    let _ = refresh(api_base, auth, &mut agent);
    if agent.branch.is_none() {
        agent.branch = Some(branch_name.to_owned());
    }
    Ok(agent)
}

pub(crate) fn follow_run(
    api_base: &str,
    auth: &CloudAuth,
    agent_id: &str,
    run_id: &str,
    on_event: impl FnMut(CloudEvent),
) -> Result<(), String> {
    let _ = run_id;
    let raw = rpc_raw(
        api_base,
        auth,
        "GetBackgroundComposerConversation",
        &json!({ "bcId": agent_id }),
    )?;
    if raw.trim_start().starts_with("event:") || raw.contains("\nevent:") {
        emit_sse(&raw, on_event);
        return Ok(());
    }
    let value: Value = serde_json::from_str(&raw).map_err(|err| err.to_string())?;
    emit_conversation(&value, on_event);
    Ok(())
}

fn emit_conversation(value: &Value, mut on_event: impl FnMut(CloudEvent)) {
    let messages = value
        .get("conversation")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut last_text = String::new();
    for message in &messages {
        if let Some(text) = message.get("text").and_then(Value::as_str) {
            if !text.is_empty() {
                last_text = text.to_owned();
                on_event(CloudEvent::Assistant(text.to_owned()));
            }
        }
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                if let Some(name) = call
                    .get("tool_name")
                    .or_else(|| call.get("name"))
                    .and_then(Value::as_str)
                {
                    on_event(CloudEvent::ToolDone {
                        name: name.to_owned(),
                    });
                }
            }
        }
    }
    let status = text_field(value, &["status"]).unwrap_or_else(|| "FINISHED".to_owned());
    if run_is_terminal(Some(status.as_str())) || !last_text.is_empty() {
        on_event(CloudEvent::Result {
            status,
            text: last_text,
            pr_url: pr_url(value),
        });
    }
}

fn emit_sse(body: &str, mut on_event: impl FnMut(CloudEvent)) {
    let mut parser = SseParser::default();
    for line in body.split_inclusive('\n') {
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(event) = parser.push_line(line) {
            on_event(event);
        }
    }
    if let Some(event) = parser.finish() {
        on_event(event);
    }
}

#[derive(Default)]
struct SseParser {
    event: String,
    data: String,
}

impl SseParser {
    fn push_line(&mut self, line: &str) -> Option<CloudEvent> {
        if line.is_empty() {
            return self.finish();
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event = rest.trim().to_owned();
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(rest.trim_start());
        }
        None
    }

    fn finish(&mut self) -> Option<CloudEvent> {
        let event = std::mem::take(&mut self.event);
        let data = std::mem::take(&mut self.data);
        if event.is_empty() && data.is_empty() {
            None
        } else {
            decode_event(&event, &data)
        }
    }
}

fn decode_event(event: &str, data: &str) -> Option<CloudEvent> {
    let value: Value = serde_json::from_str(data).unwrap_or(Value::Null);
    match event {
        "assistant" => value
            .get("text")
            .and_then(Value::as_str)
            .map(|text| CloudEvent::Assistant(text.to_owned())),
        "tool_call" => {
            if value.get("status").and_then(Value::as_str) == Some("completed") {
                Some(CloudEvent::ToolDone {
                    name: value
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned(),
                })
            } else {
                None
            }
        }
        "result" => Some(CloudEvent::Result {
            status: value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("FINISHED")
                .to_owned(),
            text: value
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            pr_url: pr_url(&value),
        }),
        "error" => Some(CloudEvent::Error {
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_owned(),
        }),
        _ => None,
    }
}

fn is_agent_busy(err: &str) -> bool {
    err.contains(" 409") || err.contains("HTTP 409")
}

fn rpc(api_base: &str, auth: &CloudAuth, method: &str, body: &Value) -> Result<Value, String> {
    let raw = rpc_raw(api_base, auth, method, body)?;
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&raw).map_err(|err| err.to_string())
}

fn rpc_raw(api_base: &str, auth: &CloudAuth, method: &str, body: &Value) -> Result<String, String> {
    let url = format!(
        "{}/{SERVICE}/{method}",
        api_base.trim_end_matches('/')
    );
    request("POST", &url, auth, Some(&body.to_string()))
}

fn request(
    method: &str,
    url: &str,
    auth: &CloudAuth,
    body: Option<&str>,
) -> Result<String, String> {
    let auth = ensure_session(url, auth)?;
    if url.starts_with("https://") {
        return request_via_curl(method, url, &auth, body);
    }
    request_via_tcp(method, url, &auth, body)
}

/// `crsr_` user API keys are not session tokens. The CLI exchanges them before calling api2.
fn ensure_session(url: &str, auth: &CloudAuth) -> Result<CloudAuth, String> {
    let token = credential(auth);
    if !token.starts_with("crsr_") || url.contains("exchange_user_api_key") {
        return Ok(CloudAuth::Bearer(token.to_owned()));
    }
    let origin = url
        .split("/aiserver.v1.")
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    let exchange = format!("{origin}/auth/exchange_user_api_key");
    let raw = if exchange.starts_with("https://") {
        request_via_curl(
            "POST",
            &exchange,
            &CloudAuth::Bearer(token.to_owned()),
            Some("{}"),
        )?
    } else {
        request_via_tcp(
            "POST",
            &exchange,
            &CloudAuth::Bearer(token.to_owned()),
            Some("{}"),
        )?
    };
    let value: Value = serde_json::from_str(&raw).map_err(|err| err.to_string())?;
    let access = value
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| format!("cloud agent login exchange failed: {raw}"))?;
    Ok(CloudAuth::Bearer(access.to_owned()))
}

fn request_via_curl(
    method: &str,
    url: &str,
    auth: &CloudAuth,
    body: Option<&str>,
) -> Result<String, String> {
    let mut args = vec!["-sS".to_owned(), "-X".to_owned(), method.to_owned()];
    args.extend(curl_auth_args(auth));
    args.extend([
        "-H".to_owned(),
        "Accept: application/json".to_owned(),
        "-w".to_owned(),
        "\n%{http_code}".to_owned(),
        url.to_owned(),
    ]);
    let mut cmd = std::process::Command::new("curl");
    cmd.args(args);
    if let Some(body) = body {
        cmd.args(["-H", "Content-Type: application/json", "-d", body]);
    }
    let output = cmd.output().map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (payload, code) = text
        .rsplit_once('\n')
        .ok_or_else(|| "curl returned no status".to_owned())?;
    if !code.starts_with('2') {
        return Err(cloud_http_error(code, payload));
    }
    Ok(payload.to_owned())
}

fn request_via_tcp(
    method: &str,
    url: &str,
    auth: &CloudAuth,
    body: Option<&str>,
) -> Result<String, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported cloud API url {url}"))?;
    let (host_port, path) = rest
        .split_once('/')
        .ok_or_else(|| format!("cloud API url {url} has no path"))?;
    let path = format!("/{path}");
    let mut stream = TcpStream::connect(host_port).map_err(|err| err.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| err.to_string())?;
    let header = authorization_header(auth);
    let body = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: {header}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|err| err.to_string())?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|err| err.to_string())?;
    let text = String::from_utf8_lossy(&raw);
    let (head, payload) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "cloud API response has no body".to_owned())?;
    let status = head
        .lines()
        .next()
        .ok_or_else(|| "cloud API response has no status".to_owned())?;
    if !status.contains(" 2") {
        return Err(format!("{status}: {payload}"));
    }
    Ok(payload.to_owned())
}

fn cloud_http_error(code: &str, payload: &str) -> String {
    format!("cloud agent HTTP {code}: {payload}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn create_and_follow_up_round_trip_against_a_local_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let replies = [
                r#"{"agent":{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"ACTIVE"},"run":{"id":"run-1","status":"CREATING"}}"#,
                r#"{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"ACTIVE","latestRunId":"run-1"}"#,
                r#"{"id":"run-1","agentId":"bc-1","status":"FINISHED","result":"Refactored auth."}"#,
                r#"{"run":{"id":"run-2","agentId":"bc-1","status":"CREATING"}}"#,
                r#"{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"IDLE","latestRunId":"run-2"}"#,
                r#"{"id":"run-2","agentId":"bc-1","status":"FINISHED","result":"Added the tests."}"#,
            ];
            for body in replies {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0_u8; 8192];
                let _ = sock.read(&mut buf).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
            }
        });
        let base = format!("http://{addr}");
        let created = dispatch(
            &base,
            &CloudAuth::Basic("test-key".to_owned()),
            None,
            "refactor the auth module",
            None,
            None,
        )
        .unwrap();
        assert_eq!(created.id, "bc-1");
        assert_eq!(
            created.url.as_deref(),
            Some("https://cursor.com/agents/bc-1")
        );
        assert_eq!(created.run_status.as_deref(), Some("FINISHED"));
        assert_eq!(created.result.as_deref(), Some("Refactored auth."));
        let follow = dispatch(
            &base,
            &CloudAuth::Basic("test-key".to_owned()),
            Some("bc-1"),
            "add tests",
            None,
            None,
        )
        .unwrap();
        assert_eq!(follow.id, "bc-1");
        assert_eq!(follow.run_status.as_deref(), Some("FINISHED"));
        assert_eq!(follow.result.as_deref(), Some("Added the tests."));
    }

    #[test]
    fn refresh_reads_the_latest_run_without_posting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let replies = [
                r#"{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"IDLE","latestRunId":"run-9"}"#,
                r#"{"id":"run-9","agentId":"bc-1","status":"FINISHED","result":"Still the same answer."}"#,
            ];
            for body in replies {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0_u8; 8192];
                let n = sock.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let ok = req.starts_with("POST ")
                    && !req.contains("StartBackgroundComposerFromSnapshot");
                let payload = if ok {
                    body.to_owned()
                } else {
                    r#"{"error":"posted"}"#.to_owned()
                };
                let status = if ok { "200 OK" } else { "400 Bad Request" };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
            }
        });
        let base = format!("http://{addr}");
        let agent =
            refresh_existing(&base, &CloudAuth::Basic("test-key".to_owned()), "bc-1").unwrap();
        assert_eq!(agent.id, "bc-1");
        assert_eq!(agent.url.as_deref(), Some("https://cursor.com/agents/bc-1"));
        assert_eq!(agent.run_id.as_deref(), Some("run-9"));
        assert_eq!(agent.run_status.as_deref(), Some("FINISHED"));
        assert_eq!(agent.result.as_deref(), Some("Still the same answer."));
    }

    #[test]
    fn a_running_cloud_agent_streams_its_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = "\
event: status
data: {\"runId\":\"run-1\",\"status\":\"RUNNING\"}

event: assistant
data: {\"text\":\"I'll update the README now.\"}

event: tool_call
data: {\"callId\":\"call-1\",\"name\":\"read_file\",\"status\":\"running\"}

event: tool_call
data: {\"callId\":\"call-1\",\"name\":\"read_file\",\"status\":\"completed\"}

event: result
data: {\"status\":\"FINISHED\",\"text\":\"Added README.md.\",\"git\":{\"branches\":[{\"prUrl\":\"https://github.com/acme/app/pull/123\"}]}}

event: done
data: {}
";
        thread::spawn(move || {
            let replies = [
                (
                    "POST",
                    r#"{"agent":{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"ACTIVE"},"run":{"id":"run-1","status":"CREATING"}}"#,
                ),
                (
                    "GET",
                    r#"{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"ACTIVE","latestRunId":"run-1"}"#,
                ),
                (
                    "GET",
                    r#"{"id":"run-1","agentId":"bc-1","status":"RUNNING"}"#,
                ),
                ("GET", stream),
            ];
            for (_method, body) in replies {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0_u8; 8192];
                let n = sock.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let ok = req.starts_with("POST ");
                let payload = if ok {
                    body.to_owned()
                } else {
                    r#"{"error":"wrong method"}"#.to_owned()
                };
                let status = if ok { "200 OK" } else { "400 Bad Request" };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
            }
        });
        let base = format!("http://{addr}");
        let created = dispatch(
            &base,
            &CloudAuth::Basic("test-key".to_owned()),
            None,
            "update the readme",
            None,
            None,
        )
        .unwrap();
        assert_eq!(created.run_status.as_deref(), Some("RUNNING"));
        assert_eq!(created.result, None);
        assert!(!run_is_terminal(created.run_status.as_deref()));
        let mut events = Vec::new();
        follow_run(
            &base,
            &CloudAuth::Basic("test-key".to_owned()),
            "bc-1",
            "run-1",
            |event| events.push(event),
        )
        .unwrap();
        assert_eq!(
            events,
            vec![
                CloudEvent::Assistant("I'll update the README now.".to_owned()),
                CloudEvent::ToolDone {
                    name: "read_file".to_owned()
                },
                CloudEvent::Result {
                    status: "FINISHED".to_owned(),
                    text: "Added README.md.".to_owned(),
                    pr_url: Some("https://github.com/acme/app/pull/123".to_owned()),
                },
            ]
        );
        let mut saw_assistant = false;
        let texts: Vec<String> = events
            .iter()
            .filter_map(|event| {
                let text = event_text(event, saw_assistant);
                if matches!(event, CloudEvent::Assistant(_)) {
                    saw_assistant = true;
                }
                text
            })
            .collect();
        assert_eq!(
            texts,
            vec![
                "I'll update the README now.".to_owned(),
                "Tool read_file\n".to_owned(),
                "Run FINISHED.\nhttps://github.com/acme/app/pull/123\n".to_owned(),
            ]
        );
    }

    #[test]
    fn cancel_stops_a_running_cloud_run() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let replies = [
                r#"{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"ACTIVE","latestRunId":"run-1"}"#,
                r#"{"id":"run-1","agentId":"bc-1","status":"RUNNING"}"#,
                r#"{"id":"run-1"}"#,
                r#"{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"IDLE","latestRunId":"run-1"}"#,
                r#"{"id":"run-1","agentId":"bc-1","status":"CANCELLED","result":"Stopped."}"#,
            ];
            for (i, body) in replies.into_iter().enumerate() {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0_u8; 8192];
                let n = sock.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let ok = if i == 2 {
                    req.starts_with("POST ") && req.contains("PauseBackgroundComposer")
                } else {
                    req.starts_with("POST ")
                };
                let payload = if ok {
                    body.to_owned()
                } else {
                    r#"{"error":"wrong method"}"#.to_owned()
                };
                let status = if ok { "200 OK" } else { "400 Bad Request" };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
            }
        });
        let base = format!("http://{addr}");
        let agent =
            cancel_existing(&base, &CloudAuth::Basic("test-key".to_owned()), "bc-1").unwrap();
        assert_eq!(agent.id, "bc-1");
        assert_eq!(agent.run_id.as_deref(), Some("run-1"));
        assert_eq!(agent.run_status.as_deref(), Some("CANCELLED"));
        assert_eq!(agent.result.as_deref(), Some("Stopped."));
    }

    #[test]
    fn cancel_leaves_a_finished_run_alone() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let replies = [
                r#"{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"IDLE","latestRunId":"run-1"}"#,
                r#"{"id":"run-1","agentId":"bc-1","status":"FINISHED","result":"Already done."}"#,
            ];
            for body in replies {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0_u8; 8192];
                let _ = sock.read(&mut buf).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
            }
        });
        let base = format!("http://{addr}");
        let agent =
            cancel_existing(&base, &CloudAuth::Basic("test-key".to_owned()), "bc-1").unwrap();
        assert_eq!(agent.run_status.as_deref(), Some("FINISHED"));
        assert_eq!(agent.result.as_deref(), Some("Already done."));
    }

    #[test]
    fn follow_up_while_the_agent_is_busy_reads_the_running_run() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let replies = [
                ("409 Conflict", r#"{"code":"agent_busy"}"#),
                (
                    "200 OK",
                    r#"{"id":"bc-1","url":"https://cursor.com/agents/bc-1","status":"ACTIVE","latestRunId":"run-1"}"#,
                ),
                (
                    "200 OK",
                    r#"{"id":"run-1","agentId":"bc-1","status":"RUNNING"}"#,
                ),
            ];
            for (i, (status, body)) in replies.into_iter().enumerate() {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0_u8; 8192];
                let n = sock.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let ok = req.starts_with("POST ");
                let (status, payload) = if ok {
                    (status, body.to_owned())
                } else {
                    ("400 Bad Request", r#"{"error":"wrong method"}"#.to_owned())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
            }
        });
        let base = format!("http://{addr}");
        let agent = dispatch(
            &base,
            &CloudAuth::Basic("test-key".to_owned()),
            Some("bc-1"),
            "add tests",
            None,
            None,
        )
        .unwrap();
        assert_eq!(agent.id, "bc-1");
        assert_eq!(agent.run_status.as_deref(), Some("RUNNING"));
        assert_eq!(
            agent.result.as_deref(),
            Some(
                "Still running, so this task was not sent. Send & status to read it, or & cancel to stop it."
            )
        );
    }

    #[test]
    fn login_sources_prefer_the_cli_session() {
        let stored = serde_json::from_str::<StoredLogin>(
            r#"{"accessToken":"login-token","refreshToken":"refresh","apiKey":"stored-key"}"#,
        )
        .unwrap();
        assert_eq!(
            cloud_auth_from_sources(Some("env-token"), Some("env-key"), Some(&stored)).unwrap(),
            CloudAuth::Bearer("env-token".to_owned())
        );
        assert_eq!(
            cloud_auth_from_sources(None, Some("env-key"), Some(&stored)).unwrap(),
            CloudAuth::Bearer("env-key".to_owned())
        );
        assert_eq!(
            cloud_auth_from_sources(None, None, Some(&stored)).unwrap(),
            CloudAuth::Bearer("login-token".to_owned())
        );
        let session = serde_json::from_str::<StoredLogin>(
            r#"{"accessToken":"eyJhbGciOiJub25lIn0.payload.sig"}"#,
        )
        .unwrap();
        assert_eq!(
            cloud_auth_from_sources(None, None, Some(&session)).unwrap(),
            CloudAuth::Bearer("eyJhbGciOiJub25lIn0.payload.sig".to_owned())
        );
        let key_only = serde_json::from_str::<StoredLogin>(r#"{"apiKey":"stored-key"}"#).unwrap();
        assert_eq!(
            cloud_auth_from_sources(None, Some("  "), Some(&key_only)).unwrap(),
            CloudAuth::Bearer("stored-key".to_owned())
        );
        let err = cloud_auth_from_sources(None, None, None).unwrap_err();
        assert!(err.contains("agent login"), "{err}");
    }

    #[test]
    fn auth_file_path_matches_the_cli() {
        let home = std::path::Path::new("/home/u");
        assert_eq!(
            cursor_auth_path_for("linux", home, None, None),
            std::path::PathBuf::from("/home/u/.config/cursor/auth.json")
        );
        assert_eq!(
            cursor_auth_path_for("linux", home, Some(std::path::Path::new("/xdg")), None),
            std::path::PathBuf::from("/xdg/cursor/auth.json")
        );
        assert_eq!(
            cursor_auth_path_for("macos", home, None, None),
            std::path::PathBuf::from("/home/u/.cursor/auth.json")
        );
        assert_eq!(
            cursor_auth_path_for("windows", home, None, Some(std::path::Path::new("/App"))),
            std::path::PathBuf::from("/App/Cursor/auth.json")
        );
        assert_eq!(
            cursor_auth_path_for("windows", home, None, None),
            std::path::PathBuf::from("/home/u/AppData/Roaming/Cursor/auth.json")
        );
    }

    #[test]
    fn login_token_is_sent_as_bearer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0_u8; 8192];
            let n = sock.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = if req.contains("Authorization: Bearer login-token")
                && !req.contains("Authorization: Basic")
            {
                r#"{"agent":{"id":"bc-1","url":"https://cursor.com/agents/bc-1"},"run":{"id":"run-1","status":"FINISHED","result":"from login"}}"#
            } else {
                r#"{"error":"missing bearer"}"#
            };
            let status = if body.contains("bc-1") {
                "200 OK"
            } else {
                "401 Unauthorized"
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });
        let base = format!("http://{addr}");
        let created = dispatch(
            &base,
            &CloudAuth::Bearer("login-token".to_owned()),
            None,
            "refactor the auth module",
            None,
            None,
        )
        .unwrap();
        assert_eq!(created.id, "bc-1");
        assert_eq!(created.result.as_deref(), Some("from login"));
    }

    #[test]
    fn git_remotes_become_cloud_repo_urls() {
        assert_eq!(
            normalize_git_remote("git@github.com:acme/payments.git").as_deref(),
            Some("https://github.com/acme/payments")
        );
        assert_eq!(
            normalize_git_remote("ssh://git@github.com/acme/payments.git").as_deref(),
            Some("https://github.com/acme/payments")
        );
        assert_eq!(
            normalize_git_remote("https://user:secret@github.com/acme/payments.git/").as_deref(),
            Some("https://github.com/acme/payments")
        );
        assert_eq!(normalize_git_remote("/tmp/local.git"), None);
    }

    #[test]
    fn a_session_git_repo_is_sent_on_create() {
        let dir = std::env::temp_dir().join(format!("grok-cloud-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-b", "feature"])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        let remote = std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "git@github.com:acme/payments.git",
            ])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(remote.success());
        let repo = repo_from_cwd(&dir).unwrap();
        assert_eq!(repo.url, "https://github.com/acme/payments");
        assert_eq!(repo.starting_ref.as_deref(), Some("feature"));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0_u8; 8192];
            let n = sock.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let ok = req.contains("https://github.com/acme/payments")
                && req.contains("\"baseBranch\":\"feature\"")
                && req.contains("\"id\":\"grok-4.7\"")
                && req.contains("\"value\":\"256k\"")
                && req.contains("StartBackgroundComposerFromSnapshot");
            let body = if ok {
                r#"{"agent":{"id":"bc-1","url":"https://cursor.com/agents/bc-1"},"run":{"id":"run-1","status":"FINISHED","result":"on the repo"}}"#
            } else {
                r#"{"error":"missing repo"}"#
            };
            let status = if ok { "200 OK" } else { "400 Bad Request" };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });
        let base = format!("http://{addr}");
        let created = dispatch(
            &base,
            &CloudAuth::Basic("test-key".to_owned()),
            None,
            "refactor the auth module",
            Some(&repo),
            Some("grok-4.7[context=256k,fast=true]"),
        )
        .unwrap();
        assert_eq!(created.result.as_deref(), Some("on the repo"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_model_ids_turn_into_cloud_model_params() {
        assert_eq!(
            cloud_model_from_id("grok-4.7[context=256k,fast=true]"),
            Some(json!({
                "id": "grok-4.7",
                "params": [
                    { "id": "context", "value": "256k" },
                    { "id": "fast", "value": "true" }
                ]
            }))
        );
        assert_eq!(
            cloud_model_from_id("claude-opus-5-5"),
            Some(json!({ "id": "claude-opus-5-5" }))
        );
        assert_eq!(cloud_model_from_id("  "), None);
    }
}
