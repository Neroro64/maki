use color_eyre::Result;
use color_eyre::eyre::{Context, Report, eyre};
use maki_providers::{ContextBreakdown, TokenUsage};
use maki_storage::StateDir;
use maki_storage::sessions::SessionClaim;
use maki_ui::AppSession;
use serde::Serialize;
use serde_json::Value;

use super::{LIVE_SESSION_NOTICE, NOT_FOUND, parse_id};

#[derive(Serialize)]
struct SessionStats {
    session_id: String,
    model: String,
    context_gauge: u32,
    provider_usage: TokenUsage,
    last_prefix_change: Option<String>,
    tool_definitions_scope: &'static str,
    breakdown: ContextBreakdown,
}

fn collect(session: &AppSession) -> SessionStats {
    let frame = session.frame();
    let tools = frame.map(|frame| Value::Array(frame.mcp_tools.clone()));
    let mut breakdown = ContextBreakdown::new(
        session.messages(),
        frame.and_then(|frame| frame.prefix()),
        tools.as_ref(),
    );
    if let Some(frame) = frame {
        breakdown.add_base_tool_bytes(&frame.base_tool_bytes);
    }
    SessionStats {
        session_id: session.id.to_string(),
        model: session.model.clone(),
        context_gauge: session.meta.context_size,
        provider_usage: session.token_usage,
        last_prefix_change: frame.and_then(|f| f.last_prefix_change.clone()),
        tool_definitions_scope: if frame.is_none() {
            "unavailable"
        } else if frame.is_some_and(|frame| frame.base_tool_bytes.is_empty()) {
            "stored additional definitions only; base definitions unavailable or empty"
        } else {
            "stored additional definitions and base definition sizes"
        },
        breakdown,
    }
}

pub(crate) fn stats(session_id: &str, json: bool, storage: &StateDir) -> Result<()> {
    let id = parse_id(session_id)?;
    let session = AppSession::read_only(id, storage).map_err(|error| {
        if error.is_not_found() {
            eyre!("session {id} {NOT_FOUND}")
        } else {
            Report::new(error).wrap_err("read session")
        }
    })?;
    if SessionClaim::is_held(id, storage) {
        eprintln!("{LIVE_SESSION_NOTICE}");
    }
    let stats = collect(&session);
    if json {
        println!(
            "{}",
            serde_json::to_string(&stats).context("serialize session statistics")?
        );
    } else {
        println!(
            "Session {} ({})\nContext gauge: {} (measured plus estimates)\n{}\nTool definitions: {}\nSession provider usage: input {} | output {}\nCache read {} | write {}",
            stats.session_id,
            stats.model,
            stats.context_gauge,
            stats.breakdown.summary(),
            stats.tool_definitions_scope,
            stats.provider_usage.input,
            stats.provider_usage.output,
            stats.provider_usage.cache_read,
            stats.provider_usage.cache_creation
        );
        for definition in &stats.breakdown.tool_definitions {
            println!(
                "  {}: {} estimated tokens{}",
                definition.name,
                definition.estimated_tokens,
                if definition.deferred {
                    " (deferred; excluded)"
                } else {
                    ""
                }
            );
        }
        if let Some(reason) = &stats.last_prefix_change {
            println!("Last prefix change: {reason}");
        }
        if let Some(plugin) = &stats.breakdown.last_compaction_plugin {
            println!("Last recorded compaction plugin: {plugin}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use maki_providers::Message;
    use maki_storage::frame::StoredFrame;
    use std::sync::Arc;

    use super::collect;
    use maki_ui::AppSession;

    #[test]
    fn stats_without_frame_preserve_transcript_and_usage() {
        let mut session = AppSession::new("provider/model", ".");
        session.replace_messages(vec![Message::user("message text".into())]);
        session.token_usage.cache_read = 25;
        let stats = collect(&session);
        assert_eq!(stats.tool_definitions_scope, "unavailable");
        assert_eq!(stats.breakdown.system_tokens, None);
        assert_eq!(stats.breakdown.message_tokens, 3);
        assert_eq!(stats.provider_usage.cache_read, 25);
    }

    #[test]
    fn stats_include_stored_base_and_mcp_sizes() {
        let mut session = AppSession::new("provider/model", ".");
        let mut frame = StoredFrame::new(
            "system".into(),
            "hash".into(),
            None,
            vec![serde_json::json!({"name":"server__tool"})],
        );
        frame.base_tool_bytes.insert("read".into(), 400);
        session.set_frame(Some(Arc::new(frame)));
        let stats = collect(&session);
        assert!(
            stats
                .breakdown
                .tool_definitions
                .iter()
                .any(|tool| tool.name == "read" && tool.estimated_tokens == 100)
        );
        assert!(
            stats
                .breakdown
                .tool_definitions
                .iter()
                .any(|tool| tool.name == "server__tool")
        );
    }
}
