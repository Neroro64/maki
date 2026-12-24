use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::LazyLock;
use std::time::Duration;

use maki_config::ThinkingDisplay;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

use crate::model::Model;
use crate::providers::copilot::copilot_usd;
use crate::providers::parse_tool_input;
use crate::types::{is_deferred_tool, rejects_sampling};
use crate::{
    AgentError, ContentBlock, EMPTY_RESPONSE_MARKER, InputTransformation, Message, ProviderEvent,
    Role, StopReason, StreamResponse, ThinkingConfig, TokenUsage,
};

pub(super) const BETA_TOOL_EXAMPLES_BEDROCK: &str = "tool-examples-2025-10-29";
/// Unlocks `defer_loading` and `tool_reference` expansion. The direct API
/// no longer requires it, but gateways that pin an older surface still do.
pub(super) const BETA_DEFERRED_TOOLS: &str = "advanced-tool-use-2025-11-20";
pub(super) const BETA_DEFERRED_TOOLS_BEDROCK: &str = "tool-search-tool-2025-10-19";
const BEDROCK_VENDOR_PREFIX: &str = "anthropic.";
const BEDROCK_VERSION_MARK: &str = "-v";

/// The messages API refuses requests without max_tokens. Anthropic-kind
/// models always get a window from the fallback table, so this only fires if
/// an unknown-window model is ever routed here; 32k is safe for every Claude.
pub(crate) const FALLBACK_MAX_TOKENS: u32 = 32_000;

/// A `-1m` suffix is our own convention for asking Anthropic for the 1M context
/// window. We strip it from the id before sending and add [`LONG_CONTEXT_BETA`]
/// to the request instead.
pub(crate) const LONG_CONTEXT_SUFFIX: &str = "-1m";
pub(crate) const LONG_CONTEXT_BETA: &str = "context-1m-2025-08-07";
pub(crate) const LONG_CONTEXT_WINDOW: u32 = 1_000_000;
pub(crate) const BASE_CONTEXT_WINDOW: u32 = 200_000;

pub(crate) const DISPLACED_ERROR_PREFIX: &str = "Tool call failed: ";
const THINKING_TYPE: &str = "thinking";

pub(crate) fn strip_long_context(model_id: &str) -> &str {
    model_id
        .strip_suffix(LONG_CONTEXT_SUFFIX)
        .unwrap_or(model_id)
}

/// Bedrock names a Claude model by its inference profile,
/// `us.anthropic.claude-sonnet-4-5-20250929-v1:0`. Curated rows and the catalog
/// key on the direct id inside it, so the profile's region and version wrap come off.
pub(crate) fn direct_model_id(model_id: &str) -> &str {
    let Some((_, claude)) = model_id.split_once(BEDROCK_VENDOR_PREFIX) else {
        return model_id;
    };
    match claude.rsplit_once(BEDROCK_VERSION_MARK) {
        Some((id, version)) if version.contains(':') => id,
        _ => claude,
    }
}

/// A `-1m` model is just its base entry with a wider window.
pub(crate) fn long_context_window(model_id: &str) -> Option<u32> {
    model_id
        .ends_with(LONG_CONTEXT_SUFFIX)
        .then_some(LONG_CONTEXT_WINDOW)
}

pub(super) const MESSAGE_CACHE_BREAKPOINTS: usize = 2;

static EMPTY_CONTENT: LazyLock<ContentBlock> = LazyLock::new(|| ContentBlock::Text {
    text: EMPTY_RESPONSE_MARKER.into(),
});

#[derive(Serialize)]
pub(crate) struct CacheControl {
    pub r#type: &'static str,
}

pub(crate) const EPHEMERAL: CacheControl = CacheControl {
    r#type: "ephemeral",
};
/// How long an [`EPHEMERAL`] entry lives unread: Anthropic's default, which
/// every read renews.
pub(crate) const EPHEMERAL_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
}

impl From<Usage> for TokenUsage {
    fn from(u: Usage) -> Self {
        Self {
            input: u.input_tokens,
            output: u.output_tokens,
            cache_creation: u.cache_creation_input_tokens,
            cache_read: u.cache_read_input_tokens,
            ..Default::default()
        }
    }
}

/// Skips entries of a shape this build doesn't know. The field is in beta, and
/// failing the whole event over it would lose its usage and stop reason too.
fn lenient_transformations<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<InputTransformation>>, D::Error> {
    let Value::Array(entries) = Value::deserialize(deserializer)? else {
        return Ok(None);
    };
    let parsed = entries
        .into_iter()
        .filter_map(|entry| {
            InputTransformation::deserialize(&entry)
                .inspect_err(
                    |e| warn!(error = %e, %entry, "skipping unparseable input transformation"),
                )
                .ok()
        })
        .collect();
    Ok(Some(parsed))
}

#[derive(Deserialize)]
struct MessagePayload {
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default, deserialize_with = "lenient_transformations")]
    input_transformations: Option<Vec<InputTransformation>>,
}

#[derive(Deserialize)]
struct MessageStartEvent {
    message: MessagePayload,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SseContentBlock {
    Text,
    Thinking,
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
    },
    /// A block this build does not model. It keeps its slot so later `index` values still
    /// land on the block they name.
    #[serde(other)]
    Unmodeled,
}

/// A slot per announced block, so a delta's `index` addresses its own block even when the
/// block itself is one this build cannot hold.
enum BlockSlot {
    Modeled(ContentBlock),
    Unmodeled,
}

#[derive(Deserialize)]
struct ContentBlockStartEvent {
    index: usize,
    content_block: SseContentBlock,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Delta {
    #[serde(rename = "text_delta")]
    Text { text: String },
    #[serde(rename = "thinking_delta")]
    Thinking { thinking: String },
    #[serde(rename = "signature_delta")]
    Signature { signature: String },
    #[serde(rename = "input_json_delta")]
    InputJson { partial_json: String },
}

#[derive(Deserialize)]
struct ContentBlockDeltaEvent {
    index: usize,
    delta: Delta,
}

#[derive(Deserialize)]
struct MessageDeltaPayload {
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct MessageDeltaEvent {
    #[serde(default)]
    delta: Option<MessageDeltaPayload>,
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default)]
    copilot_usage: Option<Value>,
    /// Only after a server-side fallback, with the serving model's entries.
    #[serde(default, deserialize_with = "lenient_transformations")]
    input_transformations: Option<Vec<InputTransformation>>,
}

#[derive(Serialize)]
pub(crate) struct SystemBlock<'a> {
    pub r#type: &'static str,
    pub text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
pub(crate) struct WireContentBlock<'a> {
    #[serde(flatten)]
    pub inner: WireBlock<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// Two blocks hold fields the API does not know. A tool result that loaded
/// tools turns its loads into `tool_reference` parts, and thinking goes out
/// without its `progress_update` flag.
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum WireBlock<'a> {
    Verbatim(&'a ContentBlock),
    Thinking {
        r#type: &'static str,
        thinking: &'a str,
        signature: Option<&'a str>,
    },
    Rebuilt(Value),
}

impl WireBlock<'_> {
    fn is_thinking(&self) -> bool {
        match self {
            Self::Verbatim(block) => block.is_thinking(),
            Self::Thinking { .. } => true,
            Self::Rebuilt(_) => false,
        }
    }
}

fn deferred_tool_names(tools: &Value) -> HashSet<&str> {
    tools
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| is_deferred_tool(t))
        .filter_map(|t| t["name"].as_str())
        .collect()
}

/// Only a name the request still defers may be referenced: the API rejects
/// a reference to a name it was not handed, so a load recorded while a
/// server was up degrades to text once that server is gone. And it refuses
/// a `tool_result` mixing references with anything else, so the text is
/// displaced to a sibling block. An errored result may hold only text, and
/// the retry needs the definition more than the flag, so the error rides
/// along as a prefix on the displaced text.
///
/// Each name is referenced once per request, by the first result that loaded
/// it. Every later call records the load again so compaction cannot drop the
/// only reference, but referencing it each time would pull every later
/// output out of its own result, leaving the model to pair them by order.
fn wire_block<'a>(
    block: &'a ContentBlock,
    unreferenced: &mut HashSet<&str>,
) -> (WireBlock<'a>, Option<Value>) {
    if let ContentBlock::Thinking {
        thinking,
        signature,
        ..
    } = block
    {
        let wire = WireBlock::Thinking {
            r#type: THINKING_TYPE,
            thinking,
            signature: signature.as_deref(),
        };
        return (wire, None);
    }
    let ContentBlock::ToolResult {
        tool_use_id,
        content,
        is_error,
        loaded_tools,
    } = block
    else {
        return (WireBlock::Verbatim(block), None);
    };
    if loaded_tools.is_empty() {
        return (WireBlock::Verbatim(block), None);
    }
    let text = if content.trim().is_empty() {
        EMPTY_RESPONSE_MARKER
    } else {
        content
    };
    let refs: Vec<Value> = loaded_tools
        .iter()
        .filter(|name| unreferenced.remove(name.as_str()))
        .map(|name| json!({"type": "tool_reference", "tool_name": name}))
        .collect();
    let mut result = json!({"type": "tool_result", "tool_use_id": tool_use_id});
    if refs.is_empty() {
        result["content"] = json!([text_block(text)]);
        if *is_error {
            result["is_error"] = json!(true);
        }
        return (WireBlock::Rebuilt(result), None);
    }
    result["content"] = Value::Array(refs);
    let displaced = if *is_error {
        text_block(&format!("{DISPLACED_ERROR_PREFIX}{text}"))
    } else {
        text_block(text)
    };
    (WireBlock::Rebuilt(result), Some(displaced))
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

#[derive(Serialize)]
pub(crate) struct WireMessage<'a> {
    pub role: &'a Role,
    pub content: Vec<WireContentBlock<'a>>,
}

/// The API rejects blank text blocks and thinking it did not sign (e.g. an
/// OpenAI reasoning summary from earlier in the session). A block this build
/// does not know is never sent.
fn is_replayable(block: &ContentBlock) -> bool {
    match block {
        ContentBlock::Text { text } => !text.trim().is_empty(),
        ContentBlock::Thinking { signature, .. } => signature.is_some(),
        ContentBlock::Unknown(_) => false,
        _ => true,
    }
}

/// A message left with no block at all is rejected too, so it falls back to
/// the marker. Displaced texts go after every result, since the API wants
/// all `tool_result` blocks first.
fn wire_content<'a>(
    msg: &'a Message,
    unreferenced: &mut HashSet<&str>,
) -> Vec<WireContentBlock<'a>> {
    let plain = |inner| WireContentBlock {
        inner,
        cache_control: None,
    };
    let mut displaced = Vec::new();
    let mut content: Vec<WireContentBlock<'a>> = msg
        .content
        .iter()
        .filter(|block| is_replayable(block))
        .map(|block| {
            let (inner, sibling) = wire_block(block, unreferenced);
            displaced.extend(sibling);
            plain(inner)
        })
        .collect();
    content.extend(
        displaced
            .into_iter()
            .map(|block| plain(WireBlock::Rebuilt(block))),
    );

    if content.is_empty() {
        content.push(plain(WireBlock::Verbatim(&EMPTY_CONTENT)));
    }
    content
}

/// The single Anthropic-protocol message encoder; every provider speaking
/// that protocol must go through it. `tools` must be the request's own
/// array: it decides which recorded loads may replay as references.
pub(crate) fn wire_messages<'a>(messages: &'a [Message], tools: &Value) -> Vec<WireMessage<'a>> {
    let mut unreferenced = deferred_tool_names(tools);
    messages
        .iter()
        .map(|msg| WireMessage {
            role: &msg.role,
            content: wire_content(msg, &mut unreferenced),
        })
        .collect()
}

pub(super) fn build_wire_messages<'a>(
    messages: &'a [Message],
    tools: &Value,
) -> Vec<WireMessage<'a>> {
    let mut wire = wire_messages(messages, tools);
    let first_cached = wire.len().saturating_sub(MESSAGE_CACHE_BREAKPOINTS);

    // The API rejects `cache_control` on thinking blocks, so walk back to
    // the last block that can carry it. All thinking means no breakpoint,
    // which beats a fatal one.
    for msg in &mut wire[first_cached..] {
        if let Some(block) = msg.content.iter_mut().rfind(|b| !b.inner.is_thinking()) {
            block.cache_control = Some(EPHEMERAL);
        }
    }
    wire
}

/// A deferred definition is not in the cached prefix and may not carry a
/// breakpoint, so it goes on the last one that is.
pub(super) fn build_wire_tools(tools: &Value) -> Value {
    let Some(arr) = tools.as_array() else {
        return tools.clone();
    };
    let mut out: Vec<Value> = arr.to_vec();
    if let Some(last) = out.iter_mut().rev().find(|t| !is_deferred_tool(t)) {
        last["cache_control"] = json!({"type": "ephemeral"});
    }
    Value::Array(out)
}

pub(super) fn has_deferred_tools(tools: &Value) -> bool {
    tools
        .as_array()
        .is_some_and(|arr| arr.iter().any(is_deferred_tool))
}

pub(crate) fn build_request_body_with_system(
    model: &Model,
    messages: &[Message],
    system_blocks: &[SystemBlock<'_>],
    tools: &Value,
    thinking: ThinkingConfig,
    display: ThinkingDisplay,
    top_p: Option<f64>,
) -> Value {
    let wire_messages = build_wire_messages(messages, tools);
    let wire_tools = build_wire_tools(tools);

    let mut body = json!({
        "max_tokens": model.output_tokens().unwrap_or(FALLBACK_MAX_TOKENS),
        "system": system_blocks,
        "messages": wire_messages,
        "tools": wire_tools,
    });
    if let Some(top_p) = top_p
        && !thinking.is_enabled()
        && !rejects_sampling(&model.id)
    {
        body["top_p"] = json!(top_p);
    }

    thinking.apply_to_body(&mut body, model, display);
    body
}

pub(super) struct EventParser {
    content_blocks: Vec<BlockSlot>,
    current_tool_json: String,
    current_block_idx: usize,
    usage: TokenUsage,
    stop_reason: Option<StopReason>,
    input_transformations: Vec<InputTransformation>,
    /// Under `display: "updates"` reasoning comes back empty, so any thinking
    /// text is a progress update.
    progress_updates: bool,
}

impl EventParser {
    pub fn new(display: ThinkingDisplay) -> Self {
        Self {
            content_blocks: Vec::new(),
            current_tool_json: String::new(),
            current_block_idx: 0,
            usage: TokenUsage::default(),
            stop_reason: None,
            input_transformations: Vec::new(),
            progress_updates: display == ThinkingDisplay::Updates,
        }
    }

    pub fn process(
        &mut self,
        event_type: &str,
        data: &str,
        event_tx: &UnboundedSender<ProviderEvent>,
    ) -> Result<ControlFlow<(), ()>, AgentError> {
        match event_type {
            "message_start" => {
                if let Ok(ev) = serde_json::from_str::<MessageStartEvent>(data) {
                    if let Some(u) = ev.message.usage {
                        self.usage = TokenUsage::from(u);
                    }
                    if let Some(t) = ev.message.input_transformations {
                        self.input_transformations = t;
                    }
                }
            }
            "content_block_start" => match serde_json::from_str::<ContentBlockStartEvent>(data) {
                Ok(ev) => {
                    self.current_block_idx = ev.index;
                    match ev.content_block {
                        SseContentBlock::Text => {
                            self.content_blocks
                                .push(BlockSlot::Modeled(ContentBlock::Text {
                                    text: String::new(),
                                }));
                        }
                        SseContentBlock::Thinking => {
                            self.content_blocks
                                .push(BlockSlot::Modeled(ContentBlock::Thinking {
                                    thinking: String::new(),
                                    signature: None,
                                    reasoning_id: None,
                                    reasoning_opaque: None,
                                    progress_update: false,
                                }));
                        }
                        SseContentBlock::RedactedThinking { data } => {
                            self.content_blocks
                                .push(BlockSlot::Modeled(ContentBlock::RedactedThinking { data }));
                        }
                        SseContentBlock::ToolUse { id, name } => {
                            self.current_tool_json.clear();
                            event_tx.send(ProviderEvent::ToolUseStart {
                                id: id.clone(),
                                name: name.clone(),
                            })?;
                            self.content_blocks
                                .push(BlockSlot::Modeled(ContentBlock::tool_use(
                                    id,
                                    name,
                                    Value::Null,
                                )));
                        }
                        SseContentBlock::Unmodeled => {
                            self.content_blocks.push(BlockSlot::Unmodeled)
                        }
                    }
                }
                Err(e) => warn!(error = %e, "failed to parse content_block_start"),
            },
            "content_block_delta" => match serde_json::from_str::<ContentBlockDeltaEvent>(data) {
                Ok(ev) => self.delta(ev, event_tx)?,
                Err(e) => warn!(error = %e, "failed to parse content_block_delta"),
            },
            "content_block_stop" => {
                if let Some(BlockSlot::Modeled(ContentBlock::Thinking {
                    thinking,
                    progress_update,
                    ..
                })) = self.content_blocks.get_mut(self.current_block_idx)
                    && self.progress_updates
                    && !thinking.is_empty()
                {
                    *progress_update = true;
                    event_tx.send(ProviderEvent::ProgressUpdate {
                        text: thinking.clone(),
                    })?;
                }
                self.finalize_tool_block();
            }
            "message_delta" => {
                if let Ok(ev) = serde_json::from_str::<MessageDeltaEvent>(data) {
                    if let Some(u) = ev.usage {
                        self.usage.output = u.output_tokens;
                        // Gateways like Bifrost send zeros in message_start and the real
                        // counts here. The first-party API often leaves these fields out, and
                        // serde turns a missing field into 0, so a zero must not wipe what
                        // message_start gave us.
                        for (dst, src) in [
                            (&mut self.usage.input, u.input_tokens),
                            (&mut self.usage.cache_read, u.cache_read_input_tokens),
                            (
                                &mut self.usage.cache_creation,
                                u.cache_creation_input_tokens,
                            ),
                        ] {
                            if src > 0 {
                                *dst = src;
                            }
                        }
                    }
                    if let Some(usd) = ev.copilot_usage.as_ref().and_then(copilot_usd) {
                        self.usage.cost = Some(usd);
                    }
                    if let Some(t) = ev.input_transformations {
                        self.input_transformations = t;
                    }
                    if let Some(d) = ev.delta {
                        self.stop_reason = d
                            .stop_reason
                            .map(|s| StopReason::from_anthropic(&s))
                            .or(self.stop_reason.take());
                    }
                }
            }
            "error" => {
                if let Ok(ev) = serde_json::from_str::<super::super::SseErrorPayload>(data) {
                    warn!(error_type = %ev.error.r#type, message = %ev.error.message, "SSE error event");
                    return Err(ev.into_agent_error());
                }
                warn!(raw = %data, "unparseable SSE error event");
                return Err(AgentError::api(400, data.to_string()));
            }
            "message_stop" => return Ok(ControlFlow::Break(())),
            _ => {}
        }

        Ok(ControlFlow::Continue(()))
    }

    /// Deltas for a block this build does not model are dropped, never applied elsewhere.
    fn delta(
        &mut self,
        ev: ContentBlockDeltaEvent,
        event_tx: &UnboundedSender<ProviderEvent>,
    ) -> Result<(), AgentError> {
        self.current_block_idx = ev.index;
        let Some(BlockSlot::Modeled(block)) = self.content_blocks.get_mut(ev.index) else {
            return Ok(());
        };
        match ev.delta {
            Delta::Text { text } => {
                if !text.is_empty() {
                    if let ContentBlock::Text { text: t } = block {
                        t.push_str(&text);
                    }
                    event_tx.send(ProviderEvent::TextDelta { text })?;
                }
            }
            Delta::Thinking { thinking } => {
                if !thinking.is_empty() {
                    if let ContentBlock::Thinking { thinking: t, .. } = block {
                        t.push_str(&thinking);
                    }
                    if !self.progress_updates {
                        event_tx.send(ProviderEvent::ThinkingDelta { text: thinking })?;
                    }
                }
            }
            Delta::Signature { signature } => {
                if let ContentBlock::Thinking { signature: sig, .. } = block {
                    sig.get_or_insert_default().push_str(&signature);
                }
            }
            Delta::InputJson { partial_json } => {
                self.current_tool_json.push_str(&partial_json);
            }
        }
        Ok(())
    }

    /// A tool block still holding [`Value::Null`] never got its stop event, so
    /// finish it here: leaving the null would fail every later request once the
    /// call is replayed.
    fn finalize_tool_block(&mut self) {
        let Some(BlockSlot::Modeled(ContentBlock::ToolUse {
            name,
            input,
            input_error,
            ..
        })) = self.content_blocks.get_mut(self.current_block_idx)
        else {
            return;
        };
        if input.is_object() {
            return;
        }
        match parse_tool_input(name, &self.current_tool_json) {
            Ok(v) => *input = v,
            Err(error) => {
                *input = Value::Object(Default::default());
                *input_error = Some(error);
            }
        }
        self.current_tool_json.clear();
    }

    pub fn finish(mut self) -> StreamResponse {
        self.finalize_tool_block();
        StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: self
                    .content_blocks
                    .into_iter()
                    .filter_map(|slot| match slot {
                        BlockSlot::Modeled(block) => Some(block),
                        BlockSlot::Unmodeled => None,
                    })
                    .collect(),
                ..Default::default()
            },
            usage: self.usage,
            stop_reason: self.stop_reason,
            input_transformations: self.input_transformations,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::iter;
    use std::sync::Arc;

    use maki_config::ThinkingDisplay;
    use serde_json::{Value, json};
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use super::{
        EventParser, LONG_CONTEXT_SUFFIX, LONG_CONTEXT_WINDOW, SystemBlock,
        build_request_body_with_system, direct_model_id, long_context_window, strip_long_context,
    };
    use crate::model::{FactSources, Model, ModelFamily, ModelPricing, ModelTier};
    use crate::providers::wire_fixture::{LOADED_TOOL, SYSTEM, deferred, tool_load_turn, tools};
    use crate::{ContentBlock, Effort, Message, ProviderEvent, StreamResponse, ThinkingConfig};

    const OBSERVATION_BODY: &str = "Background task find auth finished:\n\nok";
    const OBSERVATION_LINE: &str = "Background agent finished: find auth";
    const BLOCK_TEXT: &str = "Hello";
    const UNMODELED_BLOCK_START: &str = r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srvtoolu_1"}}"#;
    const UNMODELED_BLOCK_STOP: &str = r#"{"type":"content_block_stop","index":0}"#;
    const THINKING_BLOCK_START: &str = r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#;
    const THINKING_DELTA: &str = r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#;
    const FIRST_SIGNATURE_CHUNK: &str = "c2lnbmF0";
    const SECOND_SIGNATURE_CHUNK: &str = "dXJlLTE=";
    const EXPLICIT_THINKING: u32 = 2_048;

    fn parse_stream(steps: &[(&str, &str)]) -> (StreamResponse, Vec<ProviderEvent>) {
        let (tx, mut rx) = unbounded_channel();
        let mut parser = EventParser::new(ThinkingDisplay::Summarized);
        for (event, data) in steps {
            let _ = parser.process(event, data, &tx).unwrap();
        }
        (
            parser.finish(),
            iter::from_fn(|| rx.try_recv().ok()).collect(),
        )
    }

    fn text_block_start(index: usize) -> String {
        format!(
            r#"{{"type":"content_block_start","index":{index},"content_block":{{"type":"text","text":""}}}}"#
        )
    }

    fn text_delta(index: usize, text: &str) -> String {
        format!(
            r#"{{"type":"content_block_delta","index":{index},"delta":{{"type":"text_delta","text":"{text}"}}}}"#
        )
    }

    fn signature_delta(signature: &str) -> String {
        format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"signature_delta","signature":"{signature}"}}}}"#
        )
    }

    /// An unmodeled block still takes its slot: the block announced after it keeps the index
    /// its deltas address, instead of losing them to a shifted `content_blocks`.
    #[test]
    fn an_unmodeled_block_keeps_later_indices_aligned() {
        let (resp, events) = parse_stream(&[
            ("content_block_start", UNMODELED_BLOCK_START),
            ("content_block_stop", UNMODELED_BLOCK_STOP),
            ("content_block_start", &text_block_start(1)),
            ("content_block_delta", &text_delta(1, BLOCK_TEXT)),
        ]);

        assert!(
            matches!(&resp.message.content[..], [ContentBlock::Text { text }] if text == BLOCK_TEXT)
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::TextDelta { text } if text == BLOCK_TEXT)),
            "{events:?}"
        );
    }

    const TOOL_BLOCK_START: &str = r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"bash"}}"#;
    const TOOL_BLOCK_STOP: &str = r#"{"type":"content_block_stop","index":0}"#;

    fn tool_json_delta(partial_json: &str) -> String {
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {
                "type": "input_json_delta",
                "partial_json": partial_json
            }
        })
        .to_string()
    }

    /// A stream that ends inside a tool block leaves its input null unless
    /// finish closes it like `content_block_stop` would.
    #[test]
    fn tool_block_without_stop_is_finalized_on_finish() {
        let (resp, _) = parse_stream(&[
            ("content_block_start", TOOL_BLOCK_START),
            (
                "content_block_delta",
                &tool_json_delta(r#"{"command":"ls"}"#),
            ),
        ]);
        assert!(
            matches!(&resp.message.content[0], ContentBlock::ToolUse { input, input_error, .. }
                if input["command"] == "ls" && input_error.is_none()),
            "{:?}",
            resp.message.content
        );
    }

    #[test_case("null", "null" ; "null")]
    #[test_case("{broken", "line 1" ; "malformed")]
    fn tool_block_with_non_object_json_keeps_an_error(partial_json: &str, error_hint: &str) {
        let (resp, _) = parse_stream(&[
            ("content_block_start", TOOL_BLOCK_START),
            ("content_block_delta", &tool_json_delta(partial_json)),
            ("content_block_stop", TOOL_BLOCK_STOP),
        ]);
        assert!(
            matches!(&resp.message.content[0], ContentBlock::ToolUse { input, input_error, .. }
                if input.is_object() && input_error.as_deref().is_some_and(|e| e.contains(error_hint))),
            "{:?}",
            resp.message.content
        );
    }

    /// A signature arrives in chunks; keeping only the last one loses the rest of it.
    #[test]
    fn signature_deltas_append_across_chunks() {
        let (resp, _events) = parse_stream(&[
            ("content_block_start", THINKING_BLOCK_START),
            ("content_block_delta", THINKING_DELTA),
            (
                "content_block_delta",
                &signature_delta(FIRST_SIGNATURE_CHUNK),
            ),
            (
                "content_block_delta",
                &signature_delta(SECOND_SIGNATURE_CHUNK),
            ),
        ]);

        let expected = format!("{FIRST_SIGNATURE_CHUNK}{SECOND_SIGNATURE_CHUNK}");
        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { signature, .. }
                if signature.as_deref() == Some(expected.as_str())),
            "{:?}",
            resp.message.content
        );
    }

    #[test_case("claude-opus-4-8-1m", "claude-opus-4-8" ; "strips_suffix")]
    #[test_case("claude-opus-4-8", "claude-opus-4-8" ; "leaves_plain_id")]
    fn strip_long_context_removes_suffix(model_id: &str, expected: &str) {
        assert_eq!(strip_long_context(model_id), expected);
    }

    #[test_case("claude-opus-4-8-1m", Some(LONG_CONTEXT_WINDOW) ; "suffix_opts_in")]
    #[test_case("claude-opus-4-8", None ; "plain_id_keeps_base")]
    fn long_context_window_follows_suffix(model_id: &str, expected: Option<u32>) {
        assert_eq!(long_context_window(model_id), expected);
        assert!(LONG_CONTEXT_SUFFIX.ends_with("1m"));
    }

    #[test_case("us.anthropic.claude-sonnet-4-5-20250929-v1:0", "claude-sonnet-4-5-20250929" ; "bedrock_profile")]
    #[test_case("us.anthropic.claude-sonnet-4-5-20250929-v1:0-1m", "claude-sonnet-4-5-20250929" ; "bedrock_profile_long_context")]
    #[test_case("anthropic.claude-opus-5-5", "claude-opus-5-5" ; "bedrock_base_id")]
    #[test_case("claude-opus-4-8-1m", "claude-opus-4-8-1m" ; "direct_id_untouched")]
    fn direct_model_id_strips_bedrock_wrapping(model_id: &str, expected: &str) {
        assert_eq!(direct_model_id(model_id), expected);
    }

    fn test_model() -> Model {
        Model {
            id: "claude-test".into(),
            provider: Arc::<str>::from("anthropic"),
            tier: ModelTier::Medium,
            family: ModelFamily::Claude,
            supports_tool_examples_override: None,
            thinking_override: None,
            supports_vision_override: None,
            supports_fast_override: None,
            pricing: ModelPricing::default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: Some(8192),
            turn_output_tokens: None,
            sources: FactSources::default(),
            context_window: 200_000,
            thinking_fields: None,
        }
    }

    #[test_case("claude-test", ThinkingConfig::Off, true ; "off_sends_top_p")]
    #[test_case("claude-test", ThinkingConfig::Adaptive, false ; "thinking_omits_top_p")]
    #[test_case("claude-opus-4-7", ThinkingConfig::Off, false ; "adaptive_only_model_omits_top_p")]
    fn top_p_is_sent_unless_thinking_or_adaptive_only(
        model_id: &str,
        thinking: ThinkingConfig,
        sent: bool,
    ) {
        let model = Model {
            id: model_id.into(),
            ..test_model()
        };
        let body = build_request_body_with_system(
            &model,
            &[Message::user("hi".into())],
            &[SystemBlock {
                r#type: "text",
                text: "sys",
                cache_control: None,
            }],
            &json!([]),
            thinking,
            ThinkingDisplay::Summarized,
            Some(0.8),
        );
        assert_eq!(body.get("top_p") == Some(&json!(0.8)), sent);
    }

    fn strip_cache_control(value: &mut Value) {
        match value {
            Value::Object(map) => {
                map.remove("cache_control");
                map.values_mut().for_each(strip_cache_control);
            }
            Value::Array(items) => items.iter_mut().for_each(strip_cache_control),
            _ => {}
        }
    }

    fn encode(messages: &[Message], tools: &Value) -> Value {
        let mut body = build_request_body_with_system(
            &test_model(),
            messages,
            &[SystemBlock {
                r#type: "text",
                text: SYSTEM,
                cache_control: None,
            }],
            tools,
            ThinkingConfig::Adaptive,
            ThinkingDisplay::Summarized,
            None,
        );
        strip_cache_control(&mut body);
        body
    }

    /// The transcript line is the reader's, so the model sees one request
    /// with or without it.
    #[test]
    fn an_observation_line_never_reaches_the_wire() {
        let plain = Message::observation(OBSERVATION_BODY.into());
        let mut labelled = plain.clone();
        labelled.display_text = Some(OBSERVATION_LINE.into());

        assert_eq!(
            encode(&[labelled], &json!([])),
            encode(&[plain], &json!([]))
        );
    }

    /// Cache breakpoints move every turn and the cache ignores them. Everything
    /// else must come back unchanged at the front of the next request, signed
    /// thinking and replayed tool loads included, even after a late tool joined.
    #[test]
    fn encoded_request_is_a_prefix_of_the_next() {
        let tools = json!([{"name": "read"}, deferred(LOADED_TOOL)]);
        let mut messages = tool_load_turn();
        let before = encode(&messages, &tools);

        let mut grown_tools = tools.clone();
        grown_tools.as_array_mut().unwrap().push(deferred("late"));
        messages.push(Message::context_update("date".into(), Default::default()));
        messages.push(Message::user("more".into()));
        let after = encode(&messages, &grown_tools);

        assert_eq!(before["system"], after["system"]);
        for key in ["tools", "messages"] {
            let (before, after) = (
                before[key].as_array().unwrap(),
                after[key].as_array().unwrap(),
            );
            assert_eq!(&after[..before.len()], before.as_slice(), "{key}");
        }
    }

    /// Keys are sorted: `serde_json` keeps insertion order only when another
    /// crate in the build turns on `preserve_order`, so the order on the wire
    /// is not something one snapshot can hold for every test invocation.
    #[test]
    fn request_body_wire_format() {
        let body = build_request_body_with_system(
            &test_model(),
            &tool_load_turn(),
            &[SystemBlock {
                r#type: "text",
                text: SYSTEM,
                cache_control: None,
            }],
            &tools(),
            ThinkingConfig::Adaptive,
            ThinkingDisplay::Summarized,
            None,
        );
        insta::with_settings!({sort_maps => true}, {
            insta::assert_json_snapshot!(body);
        });
    }

    /// A keepalive ping only refreshes the entry a turn reads if it carries
    /// that turn's thinking, and the API refuses a `max_tokens` that leaves the
    /// budget no room. Sizing the ping at twice the budget is what keeps both
    /// true, since a dialect spends at most half its `max_tokens` on thinking.
    #[test_case(ThinkingConfig::Effort(Effort::High) ; "an_effort_level")]
    #[test_case(ThinkingConfig::Budget(EXPLICIT_THINKING) ; "an_explicit_budget")]
    fn a_ping_budget_keeps_the_thinking_a_turn_sends(thinking: ThinkingConfig) {
        let declared = test_model();
        let budget = thinking
            .reserved_thinking(&declared)
            .expect("a thinking budget is sent");

        let body = build_request_body_with_system(
            &declared.with_turn_output(budget * 2),
            &[Message::user("hi".into())],
            &[SystemBlock {
                r#type: "text",
                text: "sys",
                cache_control: None,
            }],
            &json!([]),
            thinking,
            ThinkingDisplay::Summarized,
            None,
        );

        assert_eq!(
            body["thinking"]["budget_tokens"],
            json!(budget),
            "a ping must send the thinking of the turn it refreshes"
        );
        assert!(
            body["max_tokens"].as_u64() > Some(u64::from(budget)),
            "{} is not above a {budget} token thinking budget",
            body["max_tokens"]
        );
    }
}
