//! fix-ledger-workspace #145: a relative path a tool hands over resolves
//! against the session cwd - what the host passed for this session - never
//! the host process's cwd. One test per use the brief names: file tool path
//! resolution, the shell tool's working directory, the search default path.
//! With no session cwd (maki's own CLI, TUI, maki-job) the process cwd stays,
//! so the no-cwd case is the same shape with the process cwd as the session
//! cwd. The permission layer's own resolution is pinned in maki-agent.

use std::fs;
use std::sync::Arc;

use maki_agent::AgentMode;
use maki_agent::PermissionsConfig;
use maki_agent::agent::tool_dispatch;
use maki_agent::permissions::PermissionManager;
use maki_agent::tools::interpreter_bridge;
use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::{CallOrigin, ToolContext, ToolRegistry};
use maki_config::{PluginFileConfig, PluginsConfig};
use maki_lua::PluginHost;
use maki_lua::test_support::runtime;
use serde_json::json;
use std::collections::HashMap;

const CALL_ID: &str = "session-cwd-test";

fn host_with(registry: &Arc<ToolRegistry>) -> PluginHost {
    let mut host = PluginHost::new(Arc::clone(registry)).unwrap();
    host.load_builtins(&PluginsConfig::from_plugins(HashMap::from([
        ("bash".to_owned(), PluginFileConfig::default()),
        ("write".to_owned(), PluginFileConfig::default()),
        ("grep".to_owned(), PluginFileConfig::default()),
    ])))
    .unwrap();
    host
}

/// A context whose session cwd is `dir` (never the test process's cwd: the
/// runner's process cwd is the workspace dir of the repo itself).
fn ctx_with_session_cwd(registry: &Arc<ToolRegistry>, dir: &std::path::Path) -> ToolContext {
    let mut ctx = stub_ctx(&AgentMode::Build);
    ctx.registry = Arc::clone(registry);
    ctx.permissions = Arc::new(PermissionManager::new(
        PermissionsConfig {
            default: maki_config::DefaultEffect::Allow,
            ..Default::default()
        },
        dir.to_owned(),
        maki_config::ProjectConfig::discover(dir),
        Arc::default(),
    ));
    ctx
}

fn run(ctx: &ToolContext, tool: &str, input: serde_json::Value) -> Result<String, String> {
    let done = runtime().block_on(tool_dispatch::run(
        CALL_ID.into(),
        tool,
        &input,
        ctx,
        CallOrigin::Model,
    ));
    interpreter_bridge::flatten(&done)
}

/// Requirement 2, file tool path resolution: `write` with a relative path
/// lands under the session cwd, not the process cwd.
#[test]
fn write_resolves_a_relative_path_against_the_session_cwd() {
    let session = tempfile::tempdir().unwrap();
    let reg = Arc::new(ToolRegistry::new());
    let _host = host_with(&reg);
    let ctx = ctx_with_session_cwd(&reg, session.path());

    let out = run(&ctx, "write", json!({ "path": "rel.txt", "content": "hi" }))
        .expect("write inside the session cwd must succeed");
    assert!(
        out.contains("rel.txt"),
        "write should report the written file, got: {out}"
    );
    assert_eq!(
        fs::read_to_string(session.path().join("rel.txt")).unwrap(),
        "hi",
        "the file must land under the session cwd"
    );
    assert!(
        !std::env::current_dir().unwrap().join("rel.txt").exists(),
        "nothing may land in the host process's cwd"
    );
}

/// Requirement 2, the shell tool's working directory: bash runs the job in
/// the session cwd. The maki process itself never chdirs - `pwd` must answer
/// the session cwd while the process cwd is somewhere else.
#[test]
fn bash_runs_in_the_session_cwd() {
    let session = tempfile::tempdir().unwrap();
    let reg = Arc::new(ToolRegistry::new());
    let _host = host_with(&reg);
    let ctx = ctx_with_session_cwd(&reg, session.path());

    let out = run(&ctx, "bash", json!({ "command": "pwd" })).expect("pwd must run");
    assert!(
        out.contains(session.path().to_str().unwrap()),
        "bash's job cwd must be the session cwd {session:?}, got: {out}"
    );
}

/// Requirement 2, the search default path: grep with no path searches the
/// session cwd, so it finds a file that only exists there.
#[test]
fn grep_defaults_to_the_session_cwd() {
    let session = tempfile::tempdir().unwrap();
    fs::write(session.path().join("needle.txt"), "unfindable-marker").unwrap();
    let reg = Arc::new(ToolRegistry::new());
    let _host = host_with(&reg);
    let ctx = ctx_with_session_cwd(&reg, session.path());

    let out = run(&ctx, "grep", json!({ "pattern": "unfindable-marker" })).expect("grep must run");
    assert!(
        out.contains("needle.txt"),
        "grep must find the marker under the session cwd, got: {out}"
    );
}

/// Requirement 3: with no session cwd given, the process cwd stays - the
/// session cwd IS the process cwd, so bash's `pwd` answers the process cwd
/// and nothing moves.
#[test]
fn with_no_session_cwd_the_process_cwd_stays() {
    let reg = Arc::new(ToolRegistry::new());
    let _host = host_with(&reg);
    let ctx = ctx_with_session_cwd(&reg, &std::env::current_dir().unwrap());

    let out = run(&ctx, "bash", json!({ "command": "pwd" })).expect("pwd must run");
    let process_cwd = std::env::current_dir().unwrap();
    assert!(
        out.contains(process_cwd.to_str().unwrap()),
        "with no session cwd, bash must stay in the process cwd {process_cwd:?}, got: {out}"
    );
}
