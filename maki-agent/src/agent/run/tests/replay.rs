use std::borrow::Cow;
use std::collections::VecDeque;
use std::future::pending;
use std::sync::{Arc, Mutex};

use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, Message, Model, ModelInfo, ProviderEvent, RequestOptions, StopReason,
    StreamResponse,
};
use maki_storage::id::SessionRef;
use serde_json::{Value, json};
use test_case::test_case;
use tokio::sync::mpsc::UnboundedSender;

use super::{
    Agent, AgentConfig, AgentEvent, AgentInput, CapturedRequest, DescriptionContext, DoneReason,
    ExecFuture, HeaderFuture, HeaderResult, History, ParseError, RequestTools, RunContext, Tool,
    ToolContext, ToolExecResult, ToolInvocation, ToolOutput, ToolRegistry, ToolSource,
    USER_CANCEL_MARKER, assert_append_only, assert_ends_with_cancel_marker, assistant_response,
    default_input, default_model, drain_events, make_agent_with, sync_builder, with_compact,
};
use crate::agent::history::Cutter;
use crate::cancel::{CancelHandle, CancelToken};

const SYSTEM: &str = "Replay coding session";
const EDIT: &str = "edit";
const PATH: &str = "src/config.rs";
const ORIGINAL: &str = "timeout = 30";
const STALE: &str = "timeout = 20";
const UPDATED: &str = "timeout = 45";
const EDIT_FAILED: &str = "old text not found";
const EDITED: &str = "edited src/config.rs";
const FIRST_ID: &str = "edit-stale";
const SECOND_ID: &str = "edit-correct";
const INITIAL_TASK: &str = "Change the timeout to 45 seconds";
const PARTIAL: &str = "The edit succeeded; checking the result";
const RESUMED: &str = "The timeout is now 45 seconds.";
const COMPACT_TASK: &str = "Summarize the current work";
const BEFORE_COMPACT: &str = "The change is ready to summarize.";
const SUMMARY: &str = "Updated src/config.rs timeout from 30 to 45 seconds.";
const AFTER_COMPACT: &str = "The timeout change is complete.";
const FOLLOW_UP: &str = "Which file was changed?";
const FINAL: &str = "src/config.rs";

struct EditTool {
    file: Arc<Mutex<String>>,
    calls: Arc<Mutex<Vec<Value>>>,
}

struct EditInvocation {
    file: Arc<Mutex<String>>,
    input: Value,
}

impl Tool for EditTool {
    fn name(&self) -> &str {
        EDIT
    }

    fn description(&self, _: &DescriptionContext) -> Cow<'_, str> {
        EDIT.into()
    }

    fn schema(&self) -> Value {
        json!({ "type": "object" })
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        self.calls.lock().unwrap().push(input.clone());
        Ok(Box::new(EditInvocation {
            file: Arc::clone(&self.file),
            input: input.clone(),
        }))
    }
}

impl ToolInvocation for EditInvocation {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(EDIT.into()))
    }

    fn execute<'a>(self: Box<Self>, _: &'a ToolContext) -> ExecFuture<'a> {
        Box::pin(async move {
            assert_eq!(self.input["path"], PATH);
            let old = self.input["old_string"].as_str().unwrap();
            let new = self.input["new_string"].as_str().unwrap();
            let mut file = self.file.lock().unwrap();
            let result = if file.as_str() == old {
                *file = new.to_owned();
                Ok(ToolOutput::Plain(EDITED.into()))
            } else {
                Err(EDIT_FAILED.to_owned())
            };
            ToolExecResult::from(result)
        })
    }
}

enum Expected {
    Text(&'static str),
    Result {
        id: &'static str,
        content: &'static str,
        is_error: bool,
    },
}

enum Reply {
    Edit { id: &'static str, old: &'static str },
    Text(&'static str),
    Cancel(&'static str),
}

struct Step {
    summary: bool,
    expected: Vec<Expected>,
    reply: Reply,
}

struct ReplayProvider {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<CapturedRequest>>,
    cancel: CancelHandle,
}

impl ReplayProvider {
    fn assert_consumed(&self) {
        assert!(self.steps.lock().unwrap().is_empty(), "unused replay steps");
    }
}

impl Provider for ReplayProvider {
    fn stream_message<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [Message],
        system: &'a str,
        tools: &'a Value,
        events: &'a UnboundedSender<ProviderEvent>,
        opts: RequestOptions,
        session_id: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(async move {
            let step = self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected replay request");
            if step.summary {
                assert_ne!(system, SYSTEM);
                assert_eq!(tools, &json!([]));
            } else {
                assert_eq!(system, SYSTEM);
                assert!(
                    tools
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["name"] == EDIT)
                );
            }
            for expected in step.expected {
                match expected {
                    Expected::Text(text) => assert!(messages.iter().any(|message| {
                        message.content.iter().any(|block| {
                            matches!(block, ContentBlock::Text { text: actual } if actual.contains(text))
                        })
                    }), "missing replay text: {text}"),
                    Expected::Result { id, content, is_error } => assert!(messages.iter().any(|message| {
                        message.content.iter().any(|block| {
                            matches!(block, ContentBlock::ToolResult {
                                tool_use_id, content: actual, is_error: error, ..
                            } if tool_use_id == id && actual == content && *error == is_error)
                        })
                    }), "missing replay result: {id}"),
                }
            }
            self.requests.lock().unwrap().push(CapturedRequest {
                model: model.id.clone(),
                system: system.to_owned(),
                tools: tools.clone(),
                messages: messages
                    .iter()
                    .map(|message| serde_json::to_value(message).unwrap())
                    .collect(),
                opts,
                session_id: session_id.map(|session| session.as_str().to_owned()),
            });
            match step.reply {
                Reply::Edit { id, old } => {
                    let mut response = assistant_response(vec![ContentBlock::tool_use(
                        id,
                        EDIT,
                        json!({ "path": PATH, "old_string": old, "new_string": UPDATED }),
                    )]);
                    response.stop_reason = Some(StopReason::ToolUse);
                    Ok(response)
                }
                Reply::Text(text) => Ok(assistant_response(vec![ContentBlock::Text {
                    text: text.into(),
                }])),
                Reply::Cancel(text) => {
                    events
                        .send(ProviderEvent::TextDelta { text: text.into() })
                        .unwrap();
                    self.cancel.fire();
                    pending().await
                }
            }
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(async { unimplemented!() })
    }
}

fn result(id: &'static str, content: &'static str, is_error: bool) -> Expected {
    Expected::Result {
        id,
        content,
        is_error,
    }
}

fn step(expected: Vec<Expected>, reply: Reply) -> Step {
    Step {
        summary: false,
        expected,
        reply,
    }
}

fn configure(agent: &mut Agent<'_>, file: &Arc<Mutex<String>>, calls: &Arc<Mutex<Vec<Value>>>) {
    let registry = ToolRegistry::new();
    registry
        .register(
            Arc::new(EditTool {
                file: Arc::clone(file),
                calls: Arc::clone(calls),
            }),
            ToolSource {
                plugin: EDIT.into(),
            },
        )
        .unwrap();
    agent.registry = Arc::new(registry);
    agent.auto_compact = false;
    agent.context = sync_builder(|model, _| {
        RunContext::fixed(
            SYSTEM.into(),
            RequestTools::assembled(json!([{ "name": EDIT }]), &AgentConfig::default(), model),
        )
    });
}

#[test_case(false ; "in_memory")]
#[test_case(true ; "restored")]
#[tokio::test]
async fn replay_edit_failure_cancel_resume_and_compaction(restore: bool) {
    let steps = vec![
        step(
            vec![Expected::Text(INITIAL_TASK)],
            Reply::Edit {
                id: FIRST_ID,
                old: STALE,
            },
        ),
        step(
            vec![result(FIRST_ID, EDIT_FAILED, true)],
            Reply::Edit {
                id: SECOND_ID,
                old: ORIGINAL,
            },
        ),
        step(
            vec![
                result(FIRST_ID, EDIT_FAILED, true),
                result(SECOND_ID, EDITED, false),
            ],
            Reply::Cancel(PARTIAL),
        ),
        step(
            vec![
                Expected::Text(PARTIAL),
                Expected::Text(Cutter::User.cut_reply_note()),
                Expected::Text(USER_CANCEL_MARKER),
                result(SECOND_ID, EDITED, false),
            ],
            Reply::Text(RESUMED),
        ),
        step(
            vec![Expected::Text(RESUMED), Expected::Text(COMPACT_TASK)],
            Reply::Text(BEFORE_COMPACT),
        ),
        Step {
            summary: true,
            expected: vec![
                result(FIRST_ID, EDIT_FAILED, true),
                result(SECOND_ID, EDITED, false),
                Expected::Text(RESUMED),
                Expected::Text(BEFORE_COMPACT),
            ],
            reply: Reply::Text(SUMMARY),
        },
        step(vec![Expected::Text(SUMMARY)], Reply::Text(AFTER_COMPACT)),
        step(
            vec![
                Expected::Text(SUMMARY),
                Expected::Text(AFTER_COMPACT),
                Expected::Text(FOLLOW_UP),
            ],
            Reply::Text(FINAL),
        ),
    ];
    let (trigger, cancel) = CancelToken::new();
    let provider = Arc::new(ReplayProvider {
        steps: Mutex::new(steps.into()),
        requests: Mutex::default(),
        cancel: trigger.handle(),
    });
    let file = Arc::new(Mutex::new(ORIGINAL.to_owned()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut history = History::new(Vec::new());
    let (mut agent, _events) = make_agent_with(provider.clone(), default_model(), &mut history);
    configure(&mut agent, &file, &calls);
    agent.cancel = cancel;
    let reason = agent
        .run(AgentInput {
            message: INITIAL_TASK.into(),
            ..default_input()
        })
        .await
        .unwrap();
    assert_eq!(reason, DoneReason::Cancelled);
    drop(agent);
    assert_ends_with_cancel_marker(&history);
    assert_eq!(*file.lock().unwrap(), UPDATED);

    if restore {
        let messages = history.as_slice().to_vec();
        history = History::restored(messages).with_frame(history.frame().cloned());
    }
    let (mut agent, mut events) = make_agent_with(provider.clone(), default_model(), &mut history);
    configure(&mut agent, &file, &calls);
    assert_eq!(
        agent
            .resume(Vec::new(), RequestOptions::default())
            .await
            .unwrap(),
        DoneReason::EndTurn
    );
    with_compact(&mut agent);
    assert_eq!(
        agent
            .run(AgentInput {
                message: COMPACT_TASK.into(),
                ..default_input()
            })
            .await
            .unwrap(),
        DoneReason::EndTurn
    );
    assert_eq!(
        agent
            .run(AgentInput {
                message: FOLLOW_UP.into(),
                ..default_input()
            })
            .await
            .unwrap(),
        DoneReason::EndTurn
    );
    drop(agent);
    assert!(drain_events(&mut events).iter().any(|event| matches!(
        &event.event,
        AgentEvent::CompactionDone { summary, .. } if summary == SUMMARY
    )));

    provider.assert_consumed();
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [
            json!({ "path": PATH, "old_string": STALE, "new_string": UPDATED }),
            json!({ "path": PATH, "old_string": ORIGINAL, "new_string": UPDATED }),
        ]
    );
    assert_eq!(*file.lock().unwrap(), UPDATED);
    assert_eq!(
        history.as_slice().last().unwrap().first_text_content(),
        Some(FINAL)
    );
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 8);
    for pair in requests[..5].windows(2) {
        assert_append_only(&pair[0], &pair[1]);
    }
    assert_append_only(&requests[6], &requests[7]);
    assert!(!requests[6].messages.starts_with(&requests[4].messages));
}
