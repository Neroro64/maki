//! fix-ledger-workspace #145, requirement 9 (Jobs' ruling 07:42): in a session
//! that has a session cwd, everything the model is told names the SESSION cwd
//! as its working directory - the `{environment}` block of `spawn_interactive`
//! and the instruction files. `initial_wd` is the source; the process cwd must
//! not appear anywhere in the built prompt.
//!
//! Deterministic, no model: the native `openai` provider points at a local
//! canned server (`OPENAI_BASE_URL`), scripted to answer one turn in text; the
//! assertion reads the request body the provider received.
//!
//! The process cwd B and the session cwd W each hold an `AGENTS.md` with a
//! different marker: the system prompt must name W's path and W's marker, and
//! neither of B's path nor B's marker.
//!
//! One test in its own test binary: the test chdirs the process to B and sets
//! process-wide env before anything boots, safe because nothing else runs in
//! this binary (nextest isolates it too).

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use maki_agent::headless::{BackgroundMode, InteractiveParams, spawn_interactive};
use maki_agent::session::Resumed;
use maki_agent::types::AgentEvent;
use maki_agent::{AgentConfig, AgentInput, AgentMode, InputSource, SessionDefaults};
use maki_config::project::{self, TrustMode};
use maki_providers::test_support::{Canned, serve};
use maki_providers::{Model, Timeouts};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::sessions::SessionClaim;
use tempfile::TempDir;

const MODEL_SPEC: &str = "openai/session-cwd-prompt-test";
const PROMPT: &str = "stay quiet";
const RELAY_WAIT: Duration = Duration::from_secs(30);

/// Turn 1: the model answers in text; the run ends, one request was sent.
const TEXT_TURN: &str = r#"data: {"choices":[{"delta":{"content":"done"}}]}

data: {"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}

data: [DONE]

"#;

static SCRIPT: &[Canned] = &[Canned::sse(TEXT_TURN)];

/// A marker only the session cwd's AGENTS.md carries, and one only the
/// process cwd's copy carries.
const WORKSPACE_MARKER: &str = "WORKSPACE-CWD-AGENTS-MARKER";
const PROCESS_MARKER: &str = "PROCESS-CWD-AGENTS-MARKER";

fn write(path: &std::path::Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

#[tokio::test]
async fn the_prompt_names_the_session_cwd_and_its_instructions_not_the_process_cwd() {
    let home = TempDir::new().unwrap();
    let editor = TempDir::new().unwrap(); // B: the process cwd
    let workspace = TempDir::new().unwrap(); // W: the session cwd
    let (base_url, requests) = serve(SCRIPT);

    write(
        &editor.path().join("AGENTS.md"),
        &format!("{PROCESS_MARKER}\n"),
    );
    write(
        &workspace.path().join("AGENTS.md"),
        &format!("{WORKSPACE_MARKER}\n"),
    );

    // Isolated state dirs and the canned server, BEFORE anything boots.
    let env_pairs = [
        ("HOME", home.path().to_owned()),
        ("XDG_CONFIG_HOME", home.path().join("config")),
        ("XDG_DATA_HOME", home.path().join("data")),
        ("XDG_STATE_HOME", home.path().join("state")),
        ("XDG_CACHE_HOME", home.path().join("cache")),
        ("OPENAI_BASE_URL", PathBuf::from(&base_url)),
        (
            "OPENAI_API_KEY",
            PathBuf::from("session-cwd-prompt-test-key"),
        ),
    ];
    for (key, value) in &env_pairs {
        // SAFETY: single-threaded here, before the runtime spawns work.
        unsafe { env::set_var(key, value) };
    }
    env::set_current_dir(editor.path()).unwrap();

    let id = MakiId::generate();
    let dir = StateDir::from_path(home.path().to_path_buf());
    let (handle, mut events) = spawn_interactive(InteractiveParams {
        model: Model::from_spec(MODEL_SPEC).unwrap(),
        config: AgentConfig {
            max_turns: Some(1),
            ..AgentConfig::default()
        },
        permissions_config: Default::default(),
        timeouts: Timeouts::default(),
        prompt_slots: Arc::default(),
        excluded_tools: Vec::new(),
        mcp_handle: None,
        initial_wd: workspace.path().to_path_buf(),
        resumed: Resumed::empty(maki_storage::id::SessionRef::from(id)),
        claim: SessionClaim::acquire(id, &dir).expect("nothing else holds it"),
        yolo: false,
        unattended: true,
        host_prompt: Default::default(),
        defaults: SessionDefaults::default(),
        model_policy: Arc::default(),
        plugin_rules: Arc::default(),
        project_config: project::resolve_noninteractive(workspace.path(), TrustMode::Session)
            .project_config,
        local_tools: Default::default(),
        background: BackgroundMode::Blocking,
        stop: maki_agent::CancelToken::none(),
    })
    .await;

    handle
        .input_tx
        .send(
            AgentInput::from_defaults(
                PROMPT.into(),
                AgentMode::Build,
                Vec::new(),
                SessionDefaults::default(),
                InputSource::Headless,
            )
            .into(),
        )
        .unwrap();
    loop {
        let envelope = tokio::time::timeout(RELAY_WAIT, events.next())
            .await
            .expect("the run must end by itself")
            .expect("the stream must not close early");
        if matches!(envelope.event, AgentEvent::Done { .. }) {
            break;
        }
    }

    let recorded = requests.lock().unwrap();
    assert!(
        !recorded.is_empty(),
        "the provider must have received the first request"
    );
    let raw = String::from_utf8_lossy(&recorded[0].body).into_owned();

    let w = workspace.path().to_string_lossy().into_owned();
    let b = editor.path().to_string_lossy().into_owned();
    assert!(
        raw.contains(&w),
        "the prompt must name the SESSION cwd as the working directory (missing {w})"
    );
    assert!(
        raw.contains(WORKSPACE_MARKER),
        "the prompt must carry the session cwd's instruction file (missing {WORKSPACE_MARKER})"
    );
    assert!(
        !raw.contains(&b),
        "the prompt must not name the process cwd {b}; body:\n{raw}"
    );
    assert!(
        !raw.contains(PROCESS_MARKER),
        "the prompt must not carry the process cwd's instruction file ({PROCESS_MARKER}); body:\n{raw}"
    );
}
