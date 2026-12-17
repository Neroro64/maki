//! fix-ledger-workspace #145: a relative path a tool hands over resolves
//! against the session cwd - what the host passed for this session - never
//! the host process's cwd. One test per use the brief names: file tool path
//! resolution, the shell tool's working directory, the search default path.
//! With no session cwd (maki's own CLI, TUI, maki-job) the process cwd stays,
//! so the no-cwd case is the same shape with the process cwd as the session
//! cwd. The permission layer's own resolution is pinned in maki-agent.

use std::fs;
use std::sync::Arc;

use maki_agent::PermissionsConfig;
use maki_agent::agent::tool_dispatch;
use maki_agent::permissions::PermissionManager;
use maki_agent::tools::interpreter_bridge;
use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::{CallOrigin, ToolContext, ToolRegistry};
use maki_agent::{AgentEvent, AgentMode, EventSender};
use maki_config::{PluginFileConfig, PluginsConfig};
use maki_lua::PluginHost;
use maki_lua::test_support::runtime;
use serde_json::json;
use std::collections::HashMap;
use tokio::sync::mpsc::unbounded_channel;

const CALL_ID: &str = "session-cwd-test";

/// One host (and its registry) for the whole test binary. `from_plugins`
/// always loads every default builtin, the provider plugins among them, and
/// a provider plugin registers into a process-wide registry: a second
/// `load_builtins` in the same process fails with "provider 'synthetic' is
/// already registered" under plain `cargo test`, which shares one process
/// across the file's tests (nextest isolates them). The tests share the
/// host and differ only in the session cwd each context carries.
fn shared_host() -> (&'static Arc<ToolRegistry>, &'static PluginHost) {
    static HOST: std::sync::OnceLock<(&'static Arc<ToolRegistry>, &'static PluginHost)> =
        std::sync::OnceLock::new();
    *HOST.get_or_init(|| {
        let registry = Box::leak(Box::new(Arc::new(ToolRegistry::new())));
        let mut host = PluginHost::new(Arc::clone(registry)).unwrap();
        host.load_builtins(&PluginsConfig::from_plugins(HashMap::from([
            ("bash".to_owned(), PluginFileConfig::default()),
            ("write".to_owned(), PluginFileConfig::default()),
            ("grep".to_owned(), PluginFileConfig::default()),
        ])))
        .unwrap();
        let host = Box::leak(Box::new(host));
        (registry, host)
    })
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
    let (reg, _host) = shared_host();
    let ctx = ctx_with_session_cwd(reg, session.path());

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
    let (reg, _host) = shared_host();
    let ctx = ctx_with_session_cwd(reg, session.path());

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
    let (reg, _host) = shared_host();
    let ctx = ctx_with_session_cwd(reg, session.path());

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
    let (reg, _host) = shared_host();
    let ctx = ctx_with_session_cwd(reg, &std::env::current_dir().unwrap());

    let out = run(&ctx, "bash", json!({ "command": "pwd" })).expect("pwd must run");
    let process_cwd = std::env::current_dir().unwrap();
    assert!(
        out.contains(process_cwd.to_str().unwrap()),
        "with no session cwd, bash must stay in the process cwd {process_cwd:?}, got: {out}"
    );
}

/// The session cwd relative to the host process's cwd is never spelled out in
/// a display: the summary and the diff header a tool produces name the file
/// the way the session cwd spells it. A relative path from the model already
/// reads that way by accident, so these use an absolute path under the
/// session cwd - the host (rvim) hands the workspace path and the display
/// must still read as a workspace path.
///
/// Requirement 2, the relative_path display: an edit under the session cwd
/// shows the file in the session spelling, in the summary and in the diff
/// header (fix-ledger-workspace #145).
#[test]
fn edit_shows_the_file_in_the_session_cwd_spelling() {
    let session = tempfile::tempdir().unwrap();
    fs::write(session.path().join("note.txt"), "alpha\n").unwrap();
    let (reg, _host) = shared_host();
    let ctx = ctx_with_session_cwd(reg, session.path());

    let absolute = session.path().join("note.txt");
    let done = runtime().block_on(tool_dispatch::run(
        CALL_ID.into(),
        "edit",
        &json!({
            "path": absolute.to_string_lossy(),
            "old_string": "alpha",
            "new_string": "beta",
        }),
        &ctx,
        CallOrigin::Model,
    ));
    assert!(!done.is_error, "edit must succeed, got: {:?}", done.output);
    let text = done.output.as_text();
    assert!(
        text.contains("note.txt"),
        "the display must name the file, got: {text}"
    );
    assert!(
        !text.contains(session.path().to_str().unwrap()),
        "the display must spell the file relative to the session cwd, \
         not with the absolute session path, got: {text}"
    );
}

/// Requirement 2, tool headers: the start header names the file in the
/// session cwd's spelling (fix-ledger-workspace #145). The header comes from
/// the dispatch, which holds the run's context.
#[test]
fn tool_headers_spell_the_path_with_the_session_cwd() {
    let session = tempfile::tempdir().unwrap();
    let (reg, _host) = shared_host();
    let mut ctx = ctx_with_session_cwd(reg, session.path());
    let (events_tx, mut events) = unbounded_channel();
    ctx.event_tx = EventSender::new(events_tx, 0);

    let absolute = session.path().join("note.txt");
    let done = runtime().block_on(tool_dispatch::run(
        CALL_ID.into(),
        "write",
        &json!({ "path": absolute.to_string_lossy(), "content": "hi" }),
        &ctx,
        CallOrigin::Model,
    ));
    assert!(!done.is_error, "write must succeed, got: {:?}", done.output);

    let start = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|envelope| match envelope.event {
            AgentEvent::ToolStart(start) => Some(start),
            _ => None,
        })
        .expect("the write call must announce a ToolStart");
    assert!(
        start.summary.contains("note.txt"),
        "the header must name the file, got: {}",
        start.summary
    );
    assert!(
        !start.summary.contains(session.path().to_str().unwrap()),
        "the header must spell the path relative to the session cwd, \
         not with the absolute session path, got: {}",
        start.summary
    );
}

/// Requirement 2, snapshot discovery: the run's snapshot roots at the
/// session cwd's repository, not at the host process's cwd's repository
/// (fix-ledger-workspace #145). Both are git repositories here by
/// construction: the session cwd is a fresh repo, the runner's process cwd
/// is the checkout the test runs in.
#[test]
fn snapshot_discovery_roots_at_the_session_cwd() {
    const SESSION: &str = "snapshot-session-cwd-test";
    let session = tempfile::tempdir().unwrap();
    let initialized = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(session.path())
        .status()
        .unwrap();
    assert!(initialized.success());
    fs::write(session.path().join("note.txt"), "alpha\n").unwrap();
    let (reg, _host) = shared_host();
    let ctx = ctx_with_session_cwd(reg, session.path());
    ctx.file_access.set_snapshots_enabled(true);
    ctx.file_access.begin_snapshot_turn(SESSION, 0);

    let out = run(&ctx, "write", json!({ "path": "rel.txt", "content": "hi" }))
        .expect("write inside the session cwd must succeed");

    let reference = format!("refs/maki/snapshots/{SESSION}/0");
    let captured = std::process::Command::new("git")
        .args(["rev-parse", "--verify", &reference])
        .current_dir(session.path())
        .output()
        .unwrap();
    assert!(
        captured.status.success(),
        "the snapshot capture must root at the session cwd's repository, \
         got: {out:?} / {:?}",
        String::from_utf8_lossy(&captured.stderr)
    );
}
