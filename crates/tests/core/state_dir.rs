// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-project state-directory redirection: precedence, lazy private creation,
//! CLI status/help, and exclusion from MCP search/glob traversal.

#[path = "../common/mod.rs"]
mod common;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use mindctx_core::config::{
    STATE_DIR_ENV_VAR, StateDirSource, ensure_state_dir, resolve_state_dir,
};
use mindctx_core::wire::WireMode;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().expect("file has parent")).unwrap();
    fs::write(path, content).unwrap();
}

fn call_request(name: &'static str, args: Value) -> CallToolRequestParams {
    CallToolRequestParams::new(name).with_arguments(
        args.as_object()
            .cloned()
            .expect("tool arguments must be a JSON object"),
    )
}

fn envelope_text(result: &rmcp::model::CallToolResult) -> String {
    let raw = result
        .content
        .first()
        .and_then(|block| block.as_text())
        .unwrap_or_else(|| panic!("tool result must contain text: {result:?}"))
        .text
        .clone();
    let envelope: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("tool result must be envelope JSON: {error}: {raw}"));
    envelope["text"].as_str().unwrap_or("").to_string()
}

fn run_status(cwd: &Path, state_flag: Option<&Path>, state_env: Option<&Path>) -> Output {
    let mut command = Command::new(common::mindctx_bin());
    command
        .arg("status")
        .current_dir(cwd)
        .env_remove(STATE_DIR_ENV_VAR);
    if let Some(path) = state_flag {
        command.arg("--state-dir").arg(path);
    }
    if let Some(path) = state_env {
        command.env(STATE_DIR_ENV_VAR, path);
    }
    command.output().expect("run mindctx status")
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "command failed: status={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn precedence_is_flag_then_env_then_default() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let flag = PathBuf::from("host/flag-state");
    let env = PathBuf::from("host/env-state");

    let from_flag = resolve_state_dir(&root, Some(&flag), Some(env.as_os_str())).unwrap();
    assert_eq!(from_flag.source(), StateDirSource::Flag);
    assert_eq!(from_flag.path(), flag);

    let from_env = resolve_state_dir(&root, None, Some(env.as_os_str())).unwrap();
    assert_eq!(from_env.source(), StateDirSource::Env);
    assert_eq!(from_env.path(), env);

    let from_default = resolve_state_dir(&root, None, None).unwrap();
    assert_eq!(from_default.source(), StateDirSource::Default);
    assert_eq!(from_default.path(), root.join(".mindctx"));
}

#[test]
fn empty_state_dir_sources_are_rejected_instead_of_falling_through() {
    let root = Path::new("/project");
    let flag_error = resolve_state_dir(root, Some(Path::new("")), Some(OsStr::new("env")))
        .expect_err("empty flag must fail even when env is set");
    assert!(flag_error.to_string().contains("--state-dir"));

    let env_error = resolve_state_dir(root, None, Some(OsStr::new("")))
        .expect_err("empty env must fail instead of using the default");
    assert!(env_error.to_string().contains(STATE_DIR_ENV_VAR));
}

#[test]
fn state_dir_is_created_lazily_private_and_holds_state_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    let target = tmp.path().join("app-data/mindctx/root-id");
    let state = resolve_state_dir(&root, Some(&target), None).unwrap();

    assert_eq!(state.config_path(), target.join("config.toml"));
    assert_eq!(state.index_db_path(), target.join("index.db"));
    assert_eq!(state.artifact_path("cache"), target.join("cache"));
    assert!(
        !target.exists(),
        "resolution itself must not create anything"
    );

    state.ensure().expect("create state directory on a write");
    assert!(target.is_dir());
    assert!(
        !root.join(".mindctx").exists(),
        "redirected state must never create <root>/.mindctx"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "state directory must be owner-only");
    }

    write(&state.config_path(), "[core]\n");
    write(&state.index_db_path(), "index-state");
    write(&state.artifact_path("journal/current"), "journal-state");
    assert!(state.config_path().exists());
    assert!(state.index_db_path().exists());
    assert!(state.artifact_path("journal/current").exists());
    assert!(!root.join(".mindctx").exists());
}

#[test]
fn state_dir_creation_failure_is_self_contained() {
    let tmp = tempfile::tempdir().unwrap();
    let parent_file = tmp.path().join("not-a-directory");
    fs::write(&parent_file, "blocker").unwrap();
    let blocked_state = parent_file.join("state");

    let error = ensure_state_dir(&blocked_state).expect_err("file parent must block creation");
    let message = error.to_string();
    assert!(
        message.contains("cannot create state directory"),
        "{message}"
    );
    assert!(
        message.contains(&blocked_state.display().to_string()),
        "{message}"
    );
    assert!(message.contains("--state-dir"), "{message}");
    assert!(message.contains(STATE_DIR_ENV_VAR), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_search_and_glob_ignore_state_dir_inside_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let state_path = root.join("runtime-state");
    write(&root.join("visible.rs"), "STATE_NEEDLE\n");
    let state = resolve_state_dir(&root, Some(&state_path), None).unwrap();
    state.ensure().unwrap();
    write(&state.index_db_path(), "STATE_NEEDLE\n");
    write(
        &state.artifact_path("cache/state-secret.txt"),
        "STATE_NEEDLE\n",
    );

    let client = common::connected_client_with_state(root.clone(), WireMode::Envelope, state).await;

    let search = client
        .call_tool(call_request(
            "search",
            json!({"pattern": "STATE_NEEDLE", "output_mode": "files_with_matches"}),
        ))
        .await
        .expect("search round trip");
    let search_text = envelope_text(&search);
    assert!(search_text.contains("visible.rs"), "{search_text}");
    assert!(!search_text.contains("runtime-state"), "{search_text}");
    assert!(!search_text.contains("index.db"), "{search_text}");
    assert!(!search_text.contains("state-secret.txt"), "{search_text}");

    let direct_file = client
        .call_tool(call_request(
            "search",
            json!({
                "pattern": "STATE_NEEDLE",
                "path": "runtime-state/index.db",
                "output_mode": "content"
            }),
        ))
        .await
        .expect("direct-file search round trip");
    let direct_text = envelope_text(&direct_file);
    assert!(!direct_text.contains("index.db"), "{direct_text}");
    assert!(!direct_text.contains("STATE_NEEDLE"), "{direct_text}");

    let glob = client
        .call_tool(call_request(
            "glob",
            json!({
                "pattern": "**/*",
                "filter_mode": "all",
                "output_mode": "paths",
                "sort": "path",
                "limit": 100
            }),
        ))
        .await
        .expect("glob round trip");
    let glob_text = envelope_text(&glob);
    assert!(glob_text.contains("visible.rs"), "{glob_text}");
    assert!(!glob_text.contains("runtime-state"), "{glob_text}");
    assert!(!glob_text.contains("state-secret.txt"), "{glob_text}");

    let direct_dir = client
        .call_tool(call_request(
            "glob",
            json!({"pattern": "**/*", "filter_mode": "all", "path": "runtime-state"}),
        ))
        .await
        .expect("direct-directory glob round trip");
    let direct_dir_text = envelope_text(&direct_dir);
    assert!(!direct_dir_text.contains("index.db"), "{direct_dir_text}");
    assert!(
        !direct_dir_text.contains("state-secret.txt"),
        "{direct_dir_text}"
    );

    client.cancel().await.expect("client shutdown");
    assert!(
        !root.join(".mindctx").exists(),
        "redirected serve must not create <root>/.mindctx"
    );
}

#[test]
fn status_reports_effective_directory_and_source_without_creating_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let flag_dir = tmp.path().join("flag-state");
    let env_dir = tmp.path().join("env-state");
    write(&flag_dir.join("index.db"), "index present here");
    fs::create_dir_all(&env_dir).unwrap();

    let output = run_status(&root, Some(&flag_dir), Some(&env_dir));
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "Run directory: {} (source: flag;",
            flag_dir.display()
        )),
        "{text}"
    );
    assert!(text.contains("Index: present"), "{text}");
    assert!(!text.contains("Run directory: env-state"), "{text}");
    assert!(!root.join(".mindctx").exists());

    let output = run_status(&root, None, Some(&env_dir));
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "Run directory: {} (source: env;",
            env_dir.display()
        )),
        "{text}"
    );
    assert!(text.contains("Index: not built"), "{text}");
    assert!(!root.join(".mindctx").exists());

    let output = run_status(&root, None, None);
    let text = stdout(&output);
    let effective_root = text
        .lines()
        .find_map(|line| line.strip_prefix("Project root: "))
        .expect("status must report the effective project root");
    let default_dir = Path::new(effective_root).join(".mindctx");
    assert!(
        text.contains(&format!(
            "Run directory: {} (source: default;",
            default_dir.display()
        )),
        "{text}"
    );
    assert!(
        text.contains("not created (created on demand on first use)"),
        "{text}"
    );
    assert!(!default_dir.exists());
}

#[test]
fn serve_and_status_help_expose_state_dir() {
    for args in [["serve", "--help"], ["status", "--help"]] {
        let output = Command::new(common::mindctx_bin())
            .args(args)
            .env_remove(STATE_DIR_ENV_VAR)
            .output()
            .expect("run help");
        let text = stdout(&output);
        assert!(text.contains("--state-dir <DIR>"), "{text}");
        assert!(text.contains("MINDCTX_STATE_DIR"), "{text}");
    }
}
