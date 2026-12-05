use std::path::Path;
use std::sync::Arc;

use maki_agent::AgentSeed;
use maki_agent::tools::{FileKey, MAIN_TASK_ID};
use maki_lua_macro::lua_fn;
use mlua::{Lua, LuaString, Result as LuaResult, Table, UserDataRef};
use tokio::task::spawn_blocking;

use super::dispatch_ctx;
use crate::api::session::{not_live, required_session};
use crate::api::util::ctx::LuaCtx;
use crate::api::util::pair::{Pair, err_pair, pair, try_pair};
use crate::runtime::CANCELLED_MSG;

/// Claim qualified declaration names before committing a targeted edit.
/// Claims remain held until the subagent session closes, cancels, or rewinds.
/// The main agent checks subagent claims without retaining its own.
///
/// @param ctx LuaCtx Agent context.
/// @param path string File path.
/// @param symbols string[] Qualified symbol names, or `"<file>"` for the whole file.
/// @return (boolean?, string?) `(true, nil)` or `(nil, err)` on conflict.
#[lua_fn(guard = FsWrite)]
async fn lock_symbols(
    _lua: Lua,
    ctx: UserDataRef<LuaCtx>,
    path: String,
    symbols: Vec<String>,
) -> LuaResult<Pair<bool>> {
    let agent = try_pair!(dispatch_ctx(&ctx, "lock_symbols"));
    let access = Arc::clone(&agent.file_access);
    let holder = agent.task_id.clone();
    let cancel = agent.cancel.clone();
    drop(ctx);
    Ok(pair(
        spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(CANCELLED_MSG.to_owned());
            }
            access
                .claim_symbols(
                    &FileKey::new(Path::new(&path)),
                    holder.as_deref().unwrap_or(MAIN_TASK_ID),
                    &symbols,
                )
                .map(|()| true)
        })
        .await
        .unwrap(),
    ))
}

/// Return a task's cached read source only when the file changed since that read.
/// Main-agent reads and uncached files return `(nil, nil)`.
///
/// @param ctx LuaCtx Agent context.
/// @param path string File path.
/// @return (string?, string?) Cached source, or `(nil, err)` on failure.
#[lua_fn(guard = FsRead)]
async fn edit_snapshot(
    lua: Lua,
    ctx: UserDataRef<LuaCtx>,
    path: String,
) -> LuaResult<Pair<LuaString>> {
    let agent = try_pair!(dispatch_ctx(&ctx, "edit_snapshot"));
    let access = Arc::clone(&agent.file_access);
    let cancel = agent.cancel.clone();
    drop(ctx);
    let result = spawn_blocking(move || {
        if cancel.is_cancelled() {
            return Err(CANCELLED_MSG.to_owned());
        }
        access.edit_snapshot(&FileKey::new(Path::new(&path)))
    })
    .await
    .unwrap();
    Ok(match result {
        Ok(Some(source)) => (Some(lua.create_string(source.as_bytes())?), None),
        Ok(None) => (None, None),
        Err(error) => err_pair(error),
    })
}

/// Read the latest compact discarded trajectory of a live chat session.
/// Rewind publishes it before the chat changes. Session end clears it.
/// Contains no thinking or images and is bounded to 12 KiB.
///
/// @param opts table `session` (string) Live chat session id.
/// @return (string?, string?) Latest trajectory, nil if none, or nil plus an error.
/// @example
/// local failed, err = maki.agent.rewind_trajectory({ session = sid })
#[lua_fn(guard = SessionRead)]
fn rewind_trajectory(lua: &Lua, opts: Table) -> LuaResult<Pair<LuaString>> {
    let session = try_pair!(required_session(Some(&opts))?);
    let seed = try_pair!(AgentSeed::live(session).ok_or_else(|| not_live(session)));
    Ok(match seed.file_access.rewind_trajectory() {
        Some(text) => (Some(lua.create_string(text.as_bytes())?), None),
        None => (None, None),
    })
}
