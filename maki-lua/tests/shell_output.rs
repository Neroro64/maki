use std::fs;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::thread;
use std::time::{Duration, Instant};

use maki_agent::output_store::{OutputQuery, query_outputs};
use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::{ToolContext, ToolRegistry};
use maki_agent::{AgentEvent, AgentMode, CancelToken, EventSender, ToolOutput};
use maki_lua::PluginHost;
use maki_lua::test_support::{BundledLoad, load_source_as_bundled, runtime};
use maki_storage::id::SessionRef;
use maki_storage::paths::{session_data_dir, session_outputs_dir, state_dir};
use serde_json::{Value, json};
use test_case::test_case;
use tokio::sync::mpsc::unbounded_channel;

const REF_PREFIX: &str = "Full output: ";
const DIAGNOSTIC: &str = "original-diagnostic";
const PARTIAL: &str = "partial-capture";
const EXIT_FAILURE: &str = "Exit code: 7";
const EXIT_SUCCESS: &str = "Exit code: 0";
const FAILURE_TOTAL: &str = "Total output lines: 26\n";
const TAIL_TOTAL: &str = "Total output lines: 6\n";
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const BASH_FAILURE: &str = "printf 'first\\n'; i=1; while [ \"$i\" -le 24 ]; do if [ \"$i\" -eq 12 ]; then printf 'original-diagnostic\\n'; else printf 'record-%s\\n' \"$i\"; fi; i=$((i + 1)); done; printf 'last\\n'; exit 7";
const PWSH_FAILURE: &str = "'first'; 1..24 | ForEach-Object { if ($_ -eq 12) { 'original-diagnostic' } else { \"record-$_\" } }; 'last'; & (Get-Process -Id $PID).Path -NoProfile -NonInteractive -Command 'exit 7'";
const BASH_PARTIAL: &str = "printf 'partial-capture\\n'; sleep 30";
const PWSH_PARTIAL: &str = "[Console]::WriteLine('partial-capture'); Start-Sleep -Seconds 30";

fn setup() -> (Arc<ToolRegistry>, PluginHost, ToolContext) {
    let registry = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&registry)).unwrap();
    for (name, source) in [
        ("bash", include_str!("../../plugins/bash/init.lua")),
        ("pwsh", include_str!("../../plugins/pwsh/init.lua")),
        ("read", include_str!("../../plugins/read/init.lua")),
        (
            "output_search",
            include_str!("../../plugins/output_search/init.lua"),
        ),
    ] {
        load_source_as_bundled(&host, name, source, BundledLoad::default()).unwrap();
    }
    let mut ctx = stub_ctx(&AgentMode::Build);
    ctx.session_id = Some(SessionRef::generate());
    ctx.config.rtk = false;
    ctx.config.max_output_lines = 4;
    ctx.config.max_output_bytes = 256;
    (registry, host, ctx)
}

fn run(
    registry: &ToolRegistry,
    tool: &str,
    input: Value,
    ctx: &ToolContext,
) -> Result<String, String> {
    let entry = registry.get(tool).unwrap();
    let invocation = entry.tool.parse(&input).unwrap();
    match runtime().block_on(invocation.execute(ctx)).output {
        Ok(ToolOutput::Plain(output) | ToolOutput::Markdown(output)) => Ok(output.text),
        Ok(other) => panic!("unexpected shell output: {other:?}"),
        Err(error) => Err(error),
    }
}

fn output_ref(output: &str) -> &str {
    let id = output
        .lines()
        .find_map(|line| line.strip_prefix(REF_PREFIX))
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| panic!("missing output ref: {output}"));
    assert!(id.starts_with("out_"), "{id}");
    id
}

fn search(registry: &ToolRegistry, ctx: &ToolContext, input: Value) -> String {
    run(registry, "output_search", input, ctx).unwrap()
}

fn remove_session_data(ctx: &ToolContext) {
    let session = ctx.session_id.as_ref().unwrap().id();
    fs::remove_dir_all(session_data_dir(&state_dir().unwrap(), session)).unwrap();
}

#[test_case("bash", BASH_FAILURE; "bash")]
#[test_case("pwsh", PWSH_FAILURE; "pwsh")]
fn failing_shell_keeps_original_diagnostics_readable(tool: &str, command: &str) {
    let (registry, host, ctx) = setup();
    let output = run(&registry, tool, json!({ "command": command }), &ctx).unwrap_err();
    assert!(output.contains("[truncated"), "{output}");
    assert!(!output.contains(DIAGNOSTIC), "{output}");
    assert!(output.ends_with(EXIT_FAILURE), "{output}");
    assert!(output.contains(FAILURE_TOTAL), "{output}");
    let id = output_ref(&output);
    let diagnostic = search(
        &registry,
        &ctx,
        json!({ "ref": id, "offset": 13, "limit": 1 }),
    );
    assert!(diagnostic.contains(DIAGNOSTIC), "{diagnostic}");
    drop(host);
    let outputs_dir =
        session_outputs_dir(&state_dir().unwrap(), ctx.session_id.as_ref().unwrap().id());
    let capture = query_outputs(
        &outputs_dir,
        &OutputQuery {
            target: Some(id.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(capture.lines().any(|line| line == "1: first"), "{capture}");
    assert!(capture.lines().any(|line| line == "26: last"), "{capture}");
    remove_session_data(&ctx);
}

#[test_case("bash", "printf '1\\n2\\n3\\n4\\n5\\n6'"; "bash")]
#[test_case("pwsh", "1..6"; "pwsh")]
fn shell_tail_preserves_the_earlier_output(tool: &str, command: &str) {
    let (registry, _host, ctx) = setup();
    let output = run(
        &registry,
        tool,
        json!({ "command": command, "tail": 2 }),
        &ctx,
    )
    .unwrap();
    assert!(output.starts_with("5\n6\n"), "{output}");
    assert!(output.contains(TAIL_TOTAL), "{output}");
    assert!(output.ends_with(EXIT_SUCCESS), "{output}");
    let capture = search(&registry, &ctx, json!({ "ref": output_ref(&output) }));
    assert_eq!(
        capture.lines().take(6).collect::<Vec<_>>(),
        ["1: 1", "2: 2", "3: 3", "4: 4", "5: 5", "6: 6"]
    );
    remove_session_data(&ctx);
}

#[test_case("bash", "exit 7"; "bash")]
#[test_case("pwsh", "& (Get-Process -Id $PID).Path -NoProfile -NonInteractive -Command 'exit 7'"; "pwsh")]
fn silent_shell_failure_keeps_its_exit_code(tool: &str, command: &str) {
    let (registry, _host, ctx) = setup();
    assert_eq!(
        run(&registry, tool, json!({ "command": command }), &ctx).unwrap_err(),
        EXIT_FAILURE
    );
}

#[test_case("bash", "printf 'complete'"; "bash")]
#[test_case("pwsh", "'complete'"; "pwsh")]
fn complete_successful_output_needs_no_retained_log(tool: &str, command: &str) {
    let (registry, _host, ctx) = setup();
    assert_eq!(
        run(&registry, tool, json!({ "command": command }), &ctx).unwrap(),
        "complete"
    );
}

#[test_case("bash", BASH_PARTIAL; "bash")]
#[test_case("pwsh", PWSH_PARTIAL; "pwsh")]
fn shell_timeout_retains_partial_diagnostics(tool: &str, command: &str) {
    let (registry, _host, ctx) = setup();
    let output = run(
        &registry,
        tool,
        json!({ "command": command, "timeout": 5 }),
        &ctx,
    )
    .unwrap_err();
    assert!(output.contains("timed out after 5s"), "{output}");
    assert!(!output.contains(EXIT_SUCCESS), "{output}");
    let capture = search(&registry, &ctx, json!({ "ref": output_ref(&output) }));
    assert!(capture.contains(PARTIAL), "{capture}");
    remove_session_data(&ctx);
}

#[test_case("bash", BASH_PARTIAL; "bash")]
#[test_case("pwsh", PWSH_PARTIAL; "pwsh")]
fn shell_cancellation_retains_streamed_diagnostics(tool: &'static str, command: &'static str) {
    let (events_tx, mut events) = unbounded_channel();
    let event_tx = EventSender::new(events_tx, 0);
    let (trigger, token) = CancelToken::new();
    let (result_tx, results) = sync_channel(1);
    let worker = thread::spawn(move || {
        let (registry, _host, mut ctx) = setup();
        ctx.event_tx = event_tx;
        ctx.tool_use_id = Some(tool.into());
        ctx.cancel = token;
        let output = run(&registry, tool, json!({ "command": command }), &ctx).unwrap_err();
        let capture = search(&registry, &ctx, json!({ "ref": output_ref(&output) }));
        remove_session_data(&ctx);
        result_tx.send((output, capture)).unwrap();
    });
    let deadline = Instant::now() + WAIT_TIMEOUT;
    let body = loop {
        if let Ok(event) = events.try_recv()
            && let AgentEvent::LiveToolBuf { id, body } = event.event
            && id == tool
        {
            break body;
        }
        assert!(
            Instant::now() < deadline,
            "shell must publish its live buffer"
        );
        thread::sleep(POLL_INTERVAL);
    };
    loop {
        if body.take().text().lines().any(|line| line == PARTIAL) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "shell must stream before cancellation"
        );
        thread::sleep(POLL_INTERVAL);
    }
    trigger.cancel();
    let (output, capture) = results
        .recv_timeout(WAIT_TIMEOUT)
        .expect("cancelled shell must settle");
    assert!(output.contains("[cancelled by user after "), "{output}");
    assert!(!output.contains(EXIT_SUCCESS), "{output}");
    assert!(capture.contains(PARTIAL), "{capture}");
    worker.join().unwrap();
}
