use std::collections::HashMap;
use std::error::Error;
use std::future::ready;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use maki_agent::cancel::CancelMap;
use maki_agent::permissions::PermissionManager;
use maki_agent::prompt::ResolvedPrompts;
use maki_agent::session::StoredSession;
use maki_agent::tools::{
    BackgroundFor, FileAccess, RequestTools, ToolAudience, ToolRegistry, local_tool,
};
use maki_agent::{
    Agent, AgentInput, AgentMode, AgentParams, AgentRunParams, DoneReason, EventSender, History,
    InputSource, NotesCell, RunContext, RunContextBuilder, RunLedger, display_order,
};
use maki_config::{AgentConfig, DefaultEffect, ModelPolicy, PermissionsConfig, ProjectConfig};
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, ContextGauge, Message, Model, ModelInfo, ProviderEvent,
    RequestOptions, Role, StopReason, StreamResponse, TokenUsage,
};
use maki_storage::id::SessionRef;
use maki_storage::sessions::SessionClaim;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

const MODEL: &str = "anthropic/claude-sonnet-4-20250514";
const SYSTEM: &str = "You are a coding assistant.";
const TOOL: &str = "bench_echo";
const TOOL_ID: &str = "continuation-call";
const OUTPUT: &str = "benchmark tool output";
const ANSWER: &str = "benchmark answer";
const TEXT: &str = "Inspect the project source and report the current result. ";
const DEFAULT_MESSAGES: usize = 10_000;
const MAX_CONTEXT_TOKENS: u32 = 10_000_000;
const MAX_MESSAGES: usize = 100_000;

#[derive(Default)]
struct OfflineProvider {
    calls: AtomicUsize,
    wire_bytes: AtomicUsize,
    request_ns: AtomicUsize,
}

impl Provider for OfflineProvider {
    fn stream_message<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [Message],
        system: &'a str,
        tools: &'a Value,
        _: &'a UnboundedSender<ProviderEvent>,
        _: RequestOptions,
        _: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(async move {
            let start = Instant::now();
            let body = json!({
                "model": model.id,
                "system": system,
                "tools": tools,
                "messages": messages,
            });
            let wire = serde_json::to_vec(&body)?;
            self.request_ns
                .fetch_add(start.elapsed().as_nanos() as usize, Ordering::Relaxed);
            self.wire_bytes.fetch_add(wire.len(), Ordering::Relaxed);
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            let (content, stop_reason) = match call {
                0 => (
                    vec![ContentBlock::tool_use(
                        TOOL_ID,
                        TOOL,
                        json!({"value": "hello"}),
                    )],
                    StopReason::ToolUse,
                ),
                1 => {
                    let returned = messages.last().is_some_and(|message| {
                        message.content.iter().any(|block| {
                            matches!(block, ContentBlock::ToolResult { tool_use_id, content, .. }
                                if tool_use_id == TOOL_ID && content == OUTPUT)
                        })
                    });
                    if !returned {
                        return Err(AgentError::Tool {
                            tool: TOOL.into(),
                            message: "benchmark tool result missing".into(),
                        });
                    }
                    (
                        vec![ContentBlock::Text {
                            text: ANSWER.into(),
                        }],
                        StopReason::EndTurn,
                    )
                }
                _ => {
                    return Err(AgentError::Tool {
                        tool: TOOL.into(),
                        message: "unexpected benchmark request".into(),
                    });
                }
            };
            Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    content,
                    ..Default::default()
                },
                usage: TokenUsage::default(),
                stop_reason: Some(stop_reason),
                ..Default::default()
            })
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(ready(Ok(Vec::new())))
    }
}

#[derive(Serialize)]
struct Report {
    format: u32,
    messages: usize,
    session_bytes: u64,
    load_ns: u128,
    restore_ns: u128,
    display_ns: u128,
    continuation_ns: u128,
    request_construction_ns: usize,
    request_bytes_total: usize,
    requests: usize,
    tool_calls: usize,
    final_messages: usize,
}

fn history(count: usize) -> Vec<Message> {
    (0..count)
        .map(|index| match index % 4 {
            0 => Message::user(TEXT.repeat(4)),
            1 => Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(
                    format!("call-{index}"),
                    "read",
                    json!({"path": "src/main.rs", "offset": 1}),
                )],
                ..Default::default()
            },
            2 => Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(
                    format!("call-{}", index - 1),
                    TEXT.repeat(8),
                    false,
                )],
                ..Default::default()
            },
            _ => Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: TEXT.repeat(2),
                }],
                ..Default::default()
            },
        })
        .collect()
}

async fn benchmark(count: usize) -> Result<Report, Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let mut session = StoredSession::new(MODEL, &dir.path().to_string_lossy());
    session.replace_messages(history(count));
    let id = session.id;
    let claim = SessionClaim::acquire_in(id, dir.path())?;
    session.save_to(&claim, dir.path())?;
    let session_bytes = std::fs::metadata(dir.path().join(format!("{id}.jsonl")))?.len();
    drop(session);
    drop(claim);

    let started = Instant::now();
    let loaded = StoredSession::read_only_from(id, dir.path())?;
    let load_ns = started.elapsed().as_nanos();
    let messages = loaded.take_messages();
    let started = Instant::now();
    let mut history = History::restored(messages);
    let restore_ns = started.elapsed().as_nanos();
    let started = Instant::now();
    let display = display_order(history.as_slice());
    let display_ns = started.elapsed().as_nanos();
    if display.len() != count {
        return Err("display restore lost messages".into());
    }
    drop(display);

    let provider = Arc::new(OfflineProvider::default());
    let mut model = Model::from_spec(MODEL)?;
    model.context_window = MAX_CONTEXT_TOKENS;
    model.supports_vision_override = Some(false);
    let config = AgentConfig::default();
    let definitions =
        json!([{"name": TOOL, "description": "echo", "input_schema": {"type": "object"}}]);
    let tools = RequestTools::assembled(definitions, &config, &model);
    let context: RunContextBuilder =
        Arc::new(move |_, _| Box::pin(ready(RunContext::fixed(SYSTEM.into(), tools.clone()))));
    let cwd = dir.path().to_path_buf();
    let permissions = PermissionManager::new(
        PermissionsConfig {
            default: DefaultEffect::Allow,
            ..Default::default()
        },
        cwd.clone(),
        ProjectConfig::discover(&cwd),
        Arc::default(),
    );
    let params = AgentParams {
        provider: provider.clone(),
        model,
        config,
        tool_output_lines: Default::default(),
        permissions: Arc::new(permissions),
        session_id: None,
        state_dir: None,
        request_session_id: None,
        background_for: BackgroundFor::None,
        task_id: None,
        mailbox: None,
        timeouts: Default::default(),
        file_access: FileAccess::fresh(),
        prompt_slots: Arc::new(ResolvedPrompts::default()),
        subagent_cancels: Arc::new(CancelMap::new()),
        ledger: Arc::new(RunLedger::default()),
        audience: ToolAudience::MAIN,
        model_policy: Arc::new(ModelPolicy::default()),
        notes: NotesCell::default(),
    };
    let dispatches = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&dispatches);
    let mut local = HashMap::new();
    local.insert(
        TOOL.to_owned(),
        local_tool(ToolAudience::MAIN, move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            Box::pin(ready(Ok(OUTPUT.to_owned())))
        }),
    );
    let mut gauge = ContextGauge::default();
    let (tx, _rx) = unbounded_channel();
    let run = AgentRunParams {
        history: &mut history,
        gauge: &mut gauge,
        event_tx: EventSender::new(tx, 0),
        context,
    };
    let mut agent = Agent::new(params, run)
        .with_registry(Arc::new(ToolRegistry::new()))
        .with_local_tools(Arc::new(local));
    let input = AgentInput {
        message: "Continue the task.".into(),
        mode: AgentMode::Build,
        images: Vec::new(),
        preamble: Vec::new(),
        earlier: Vec::new(),
        thinking: Default::default(),
        fast: false,
        workflow: false,
        prompt: None,
        source: InputSource::Headless,
    };
    let started = Instant::now();
    let reason = agent.run(input).await?;
    let continuation_ns = started.elapsed().as_nanos();
    drop(agent);
    let requests = provider.calls.load(Ordering::Relaxed);
    let tool_calls = dispatches.load(Ordering::Relaxed);
    if !matches!(reason, DoneReason::EndTurn) || requests != 2 || tool_calls != 1 {
        return Err(format!(
            "unexpected continuation: {reason:?}, {requests} requests, {tool_calls} tool calls"
        )
        .into());
    }
    Ok(Report {
        format: 1,
        messages: count,
        session_bytes,
        load_ns,
        restore_ns,
        display_ns,
        continuation_ns,
        request_construction_ns: provider.request_ns.load(Ordering::Relaxed),
        request_bytes_total: provider.wire_bytes.load(Ordering::Relaxed),
        requests,
        tool_calls,
        final_messages: history.len(),
    })
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let count = match args.next() {
        Some(value) => value.parse::<usize>()?,
        None => DEFAULT_MESSAGES,
    };
    if count == 0 || count > MAX_MESSAGES || count % 4 != 0 || args.next().is_some() {
        return Err("pass a message count divisible by 4 between 4 and 100000".into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let report = runtime.block_on(benchmark(count))?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}
