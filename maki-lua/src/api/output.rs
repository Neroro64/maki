use std::path::{Path, PathBuf};
use std::sync::Arc;

use maki_agent::output_store::{OutputQuery, query_outputs, store_linked_output, store_output};
use maki_config::{DEFAULT_SPILL_PREVIEW_BYTES, MIN_SPILL_PREVIEW_BYTES};
use maki_lua_macro::{lua_fn, lua_table};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::paths::{session_data_dir, session_outputs_dir};
use mlua::{Lua, Result as LuaResult, Table};
use tokio::task::spawn_blocking;

use crate::api::util::convert::{TableExt, reject_unknown_fields};
use crate::api::util::pair::{Pair, pair, try_pair};
use crate::plugin_permissions::PluginPermissions;
use crate::runtime::Lineage;

const SEARCH_CONTEXT: &str = "maki.output.search";
const SEARCH_FIELDS: &[&str] = &["session", "ref", "query", "regex", "offset", "limit"];
const STORE_CONTEXT: &str = "maki.output.store";
const STORE_FIELDS: &[&str] = &[
    "session",
    "text",
    "path",
    "tool",
    "call_id",
    "markdown",
    "preview_bytes",
];
const SESSION_REQUIRED_ERR: &str = "session is required";
const TEXT_OR_PATH_ERR: &str = "exactly one of text or path is required";
const PATH_OUTSIDE_SESSION_ERR: &str = "path must be a regular file inside the session data dir";

/// Searches the outputs a session stored to disk when a tool result was too
/// large to keep inline. Each output has an id such as `out_03`. With no `ref`
/// and no `query`, lists every output of the session. With `ref` alone, reads
/// lines from that output. With `query`, ranks chunks by BM25, or matches lines
/// with context when `regex` is true. Results are capped at 8 KiB, and the
/// search runs off the Lua thread.
///
/// @param opts table? Fields:
///   - session (string?): session id; defaults to the session of the calling task.
///   - ref (string?): output id to scope to, or "list" to list outputs.
///   - query (string?): keyword query, or a regex when `regex` is true.
///   - regex (boolean?): treat `query` as a regular expression, default false.
///   - offset (integer?): 1-based first line of a `ref` read.
///   - limit (integer?): max lines returned, default 80.
/// @return (string|nil, string|nil) Matching lines or listing, or nil and an error.
/// @example
/// local text, err = maki.output.search({ ref = "out_03", offset = 120, limit = 40 })
/// local hits, err2 = maki.output.search({ query = "timeout error", regex = false })
#[lua_fn(guard = SessionRead)]
async fn search(lua: Lua, opts: Option<Table>) -> LuaResult<Pair<String>> {
    let opts = opts.as_ref();
    if let Some(opts) = opts {
        reject_unknown_fields(opts, SEARCH_FIELDS, SEARCH_CONTEXT)?;
    }
    let session = match opts.opt::<String>("session")? {
        Some(raw) => raw.parse::<MakiId>().map_err(|e| e.to_string()),
        None => Lineage::current(&lua)
            .session
            .ok_or_else(|| SESSION_REQUIRED_ERR.to_owned()),
    };
    let session = try_pair!(session);
    let state_dir = match lua.app_data_ref::<StateDir>() {
        Some(dir) => Ok(dir.clone()),
        None => StateDir::resolve().map_err(|e| e.to_string()),
    };
    let state_dir = try_pair!(state_dir);
    let query = OutputQuery {
        target: opts.opt::<String>("ref")?,
        query: opts.opt::<String>("query")?,
        regex: opts.opt_bool("regex").unwrap_or(false),
        offset: opts.opt::<usize>("offset")?,
        limit: opts.opt::<usize>("limit")?,
    };
    let outputs_dir = session_outputs_dir(state_dir.path(), session);
    let answer = spawn_blocking(move || query_outputs(&outputs_dir, &query))
        .await
        .map_err(mlua::Error::external)?;
    Ok(pair(answer.map_err(|e| e.to_string())))
}

/// Resolves a linked file and rejects anything that is not a regular file
/// inside the session data dir, so symlinks and `..` cannot escape it.
fn contained_file(session_dir: &Path, raw_path: &str) -> Result<PathBuf, String> {
    let session_dir = session_dir.canonicalize().map_err(|e| {
        format!(
            "session data dir {} is unavailable: {e}",
            session_dir.display()
        )
    })?;
    let file = Path::new(raw_path)
        .canonicalize()
        .map_err(|e| format!("cannot resolve path {raw_path}: {e}"))?;
    if file.starts_with(&session_dir) && file.is_file() {
        Ok(file)
    } else {
        Err(PATH_OUTSIDE_SESSION_ERR.to_owned())
    }
}

/// Stores a tool's output for a session, so the model can read it later with
/// `maki.output.search`. Pass `text` to write new output into the session, or
/// `path` to register a file already inside the session data dir without
/// copying it. Returns the id such as `out_03`, the absolute path on disk, a
/// short stub for the model, and the size. Synchronous, so it also works from
/// non-yielding `maki.async.on_cancel` hooks.
///
/// @param opts table Fields:
///   - session (string?): session id; defaults to the session of the calling task.
///   - text (string?): full output to store. Pass exactly one of `text` or `path`.
///   - path (string?): existing regular file inside the session data dir, linked in place.
///   - tool (string?): tool name recorded with the output, default the plugin name.
///   - call_id (string?): tool call id recorded with the output, default "".
///   - markdown (boolean?): store as markdown, default false.
///   - preview_bytes (integer?): size of the stub preview, default the configured spill preview.
/// @return (table|nil, string|nil) `{ id, path, stub, bytes, lines, annotation }`, or nil and an error.
/// @example
/// local stored, err = maki.output.store({ text = raw, tool = "pwsh", call_id = ctx:tool_use_id() })
/// local linked, err2 = maki.output.store({ path = log_path, tool = "bash" })
#[lua_fn]
fn store(lua: &Lua, #[ctx] plugin: Arc<str>, opts: Table) -> LuaResult<Pair<Table>> {
    reject_unknown_fields(&opts, STORE_FIELDS, STORE_CONTEXT)?;
    let session = match opts.opt::<String>("session")? {
        Some(raw) => raw.parse::<MakiId>().map_err(|e| e.to_string()),
        None => Lineage::current(lua)
            .session
            .ok_or_else(|| SESSION_REQUIRED_ERR.to_owned()),
    };
    let session = try_pair!(session);
    let state_dir = match lua.app_data_ref::<StateDir>() {
        Some(dir) => Ok(dir.clone()),
        None => StateDir::resolve().map_err(|e| e.to_string()),
    };
    let state_dir = try_pair!(state_dir);
    let text = opts.opt::<String>("text")?;
    let raw_path = opts.opt::<String>("path")?;
    let tool = opts
        .opt::<String>("tool")?
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| plugin.to_string());
    let call_id = opts.opt::<String>("call_id")?.unwrap_or_default();
    let markdown = opts.opt_bool("markdown").unwrap_or(false);
    let preview_bytes = opts
        .opt::<usize>("preview_bytes")?
        .unwrap_or(DEFAULT_SPILL_PREVIEW_BYTES)
        .max(MIN_SPILL_PREVIEW_BYTES);
    let outputs_dir = session_outputs_dir(state_dir.path(), session);
    let stored = match (text, raw_path) {
        (Some(text), None) => store_output(
            &outputs_dir,
            &tool,
            &call_id,
            &text,
            markdown,
            preview_bytes,
        )
        .map_err(|e| e.to_string()),
        (None, Some(raw_path)) => {
            let session_dir = session_data_dir(state_dir.path(), session);
            contained_file(&session_dir, &raw_path).and_then(|file| {
                store_linked_output(
                    &outputs_dir,
                    &tool,
                    &call_id,
                    &file,
                    markdown,
                    preview_bytes,
                )
                .map_err(|e| e.to_string())
            })
        }
        _ => Err(TEXT_OR_PATH_ERR.to_owned()),
    };
    let stored = try_pair!(stored);
    let result = lua.create_table()?;
    result.set("id", stored.id)?;
    result.set("path", stored.path.to_string_lossy().into_owned())?;
    result.set("stub", stored.stub)?;
    result.set("bytes", stored.bytes)?;
    result.set("lines", stored.lines)?;
    result.set("annotation", stored.annotation)?;
    Ok((Some(result), None))
}

lua_table! {
    /// Reads, searches and stores outputs that were kept on disk instead of inline.
    "maki.output" => pub(crate) fn create_output_table(perms: &PluginPermissions, plugin: Arc<str>),
    DOCS [
        search(perms),
        store(plugin),
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        PATH_OUTSIDE_SESSION_ERR, SEARCH_CONTEXT, SESSION_REQUIRED_ERR, STORE_CONTEXT,
        TEXT_OR_PATH_ERR, create_output_table,
    };
    use maki_agent::output_store::store_output;
    use maki_storage::StateDir;
    use maki_storage::id::MakiId;
    use maki_storage::paths::{session_data_dir, session_outputs_dir};
    use mlua::{Lua, Table, Value};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tempfile::TempDir;
    use test_case::test_case;

    use crate::plugin_permissions::PluginPermissions;

    const PREVIEW_BYTES: usize = 1536;
    const PLAIN_TOOL: &str = "bash";
    const PLAIN_TEXT: &str = "alpha\nneedle here\ngamma\ndelta";
    const OTHER_TEXT: &str = "one\ntwo\nthree";
    const FIRST_REF: &str = "out_01";
    const SECOND_REF: &str = "out_02";
    const CALL_ID: &str = "call";
    const PLUGIN_NAME: &str = "test-plugin";
    const STORED_TEXT: &str = "first line\nneedle in stored text";
    const LINKED_FILE: &str = "pwsh.log";
    const LINKED_TEXT: &str = "raw log\nneedle in linked log";
    const SECRET_FILE: &str = "secret.log";
    const MANIFEST_FILE: &str = "manifest.jsonl";
    const TRAVERSAL: &str = "../../../";

    fn lua_with(dir: &TempDir, grants: &PluginPermissions) -> Lua {
        let lua = Lua::new();
        lua.set_app_data(StateDir::from_path(dir.path().to_path_buf()));
        lua.globals()
            .set(
                "output",
                create_output_table(&lua, grants, Arc::from(PLUGIN_NAME)).unwrap(),
            )
            .unwrap();
        lua
    }

    fn spill_two(dir: &TempDir, id: MakiId) {
        let outputs = session_outputs_dir(dir.path(), id);
        store_output(
            &outputs,
            PLAIN_TOOL,
            CALL_ID,
            PLAIN_TEXT,
            false,
            PREVIEW_BYTES,
        )
        .unwrap();
        store_output(
            &outputs,
            PLAIN_TOOL,
            CALL_ID,
            OTHER_TEXT,
            false,
            PREVIEW_BYTES,
        )
        .unwrap();
    }

    async fn call(lua: &Lua, code: &str) -> (Option<String>, Option<String>) {
        lua.load(code).eval_async().await.unwrap()
    }

    #[test_case("{ session = SESSION }", FIRST_REF ; "list_names_first_output")]
    #[test_case("{ session = SESSION, ref = 'list' }", SECOND_REF ; "list_ref_names_second_output")]
    #[test_case("{ session = SESSION, ref = 'out_01', offset = 2, limit = 1 }", "2: needle here" ; "windowed_read_numbers_lines")]
    #[test_case("{ session = SESSION, query = 'needle' }", "needle here" ; "keyword_search_finds_line")]
    #[test_case("{ session = SESSION, query = 'ne+dle', regex = true }", "needle here" ; "regex_search_finds_line")]
    #[tokio::test]
    async fn search_answers_each_mode(opts: &str, expected: &str) {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        spill_two(&dir, id);
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        let code = format!(
            "return output.search({})",
            opts.replace("SESSION", &format!("'{id}'"))
        );
        let (text, err) = call(&lua, &code).await;
        assert_eq!(err, None);
        assert!(text.is_some_and(|text| text.contains(expected)));
    }

    #[tokio::test]
    async fn missing_session_without_lineage_is_an_error_pair() {
        let dir = TempDir::new().unwrap();
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        let (text, err) = call(&lua, "return output.search({})").await;
        assert_eq!(text, None);
        assert_eq!(err.as_deref(), Some(SESSION_REQUIRED_ERR));
    }

    #[tokio::test]
    async fn unknown_fields_are_rejected() {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        let result: mlua::Result<(Value, Value)> = lua
            .load(format!(
                "return output.search({{ session = '{id}', bogus = 1 }})"
            ))
            .eval_async()
            .await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains(SEARCH_CONTEXT), "{message}");
    }

    #[tokio::test]
    async fn search_requires_session_read() {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        let lua = lua_with(&dir, &PluginPermissions::denied());
        let result: mlua::Result<(Value, Value)> = lua
            .load(format!("return output.search({{ session = '{id}' }})"))
            .eval_async()
            .await;
        assert!(result.is_err());
    }

    async fn store_call(lua: &Lua, opts: &str) -> (Option<Table>, Option<String>) {
        lua.load(format!("return output.store({opts})"))
            .eval_async()
            .await
            .unwrap()
    }

    fn write_linked_log(dir: &TempDir, id: MakiId) -> PathBuf {
        let log = session_data_dir(dir.path(), id).join(LINKED_FILE);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, LINKED_TEXT).unwrap();
        log
    }

    #[tokio::test]
    async fn store_text_round_trips_through_search() {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        lua.globals().set("body", STORED_TEXT).unwrap();
        let (stored, err) = store_call(
            &lua,
            &format!("{{ session = '{id}', text = body, call_id = '{CALL_ID}' }}"),
        )
        .await;
        assert_eq!(err, None);
        let stored = stored.unwrap();
        assert_eq!(stored.get::<String>("id").unwrap(), FIRST_REF);
        assert!(Path::new(&stored.get::<String>("path").unwrap()).is_file());
        assert!(!stored.get::<String>("stub").unwrap().is_empty());
        assert!(!stored.get::<String>("annotation").unwrap().is_empty());
        let (hits, err) = call(
            &lua,
            &format!("return output.search({{ session = '{id}', query = 'needle' }})"),
        )
        .await;
        assert_eq!(err, None);
        assert!(hits.is_some_and(|hits| hits.contains("needle in stored text")));
    }

    #[tokio::test]
    async fn store_defaults_tool_to_plugin_name() {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        let (_, err) = store_call(&lua, &format!("{{ session = '{id}', text = 'x' }}")).await;
        assert_eq!(err, None);
        let manifest =
            fs::read_to_string(session_outputs_dir(dir.path(), id).join(MANIFEST_FILE)).unwrap();
        assert!(manifest.contains(&format!("\"tool\":\"{PLUGIN_NAME}\"")));
    }

    #[tokio::test]
    async fn store_path_links_session_file_without_copying() {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        let log = write_linked_log(&dir, id);
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        lua.globals()
            .set("raw", log.to_string_lossy().into_owned())
            .unwrap();
        let (stored, err) = store_call(&lua, &format!("{{ session = '{id}', path = raw }}")).await;
        assert_eq!(err, None);
        let stored = stored.unwrap();
        assert_eq!(stored.get::<String>("id").unwrap(), FIRST_REF);
        assert!(
            !session_outputs_dir(dir.path(), id)
                .join("out_01.txt")
                .exists()
        );
        let (hits, err) = call(
            &lua,
            &format!("return output.search({{ session = '{id}', query = 'needle' }})"),
        )
        .await;
        assert_eq!(err, None);
        assert!(hits.is_some_and(|hits| hits.contains("needle in linked log")));
    }

    #[tokio::test]
    async fn store_path_outside_session_is_rejected() {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        let outside = TempDir::new().unwrap();
        let file = outside.path().join(SECRET_FILE);
        fs::write(&file, LINKED_TEXT).unwrap();
        fs::create_dir_all(session_data_dir(dir.path(), id)).unwrap();
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        lua.globals()
            .set("raw", file.to_string_lossy().into_owned())
            .unwrap();
        let (stored, err) = store_call(&lua, &format!("{{ session = '{id}', path = raw }}")).await;
        assert!(stored.is_none());
        assert_eq!(err.as_deref(), Some(PATH_OUTSIDE_SESSION_ERR));
    }

    #[tokio::test]
    async fn store_path_traversal_out_of_session_is_rejected() {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        fs::write(dir.path().join(SECRET_FILE), LINKED_TEXT).unwrap();
        let session_dir = session_data_dir(dir.path(), id);
        fs::create_dir_all(&session_dir).unwrap();
        let escape = session_dir.join(format!("{TRAVERSAL}{SECRET_FILE}"));
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        lua.globals()
            .set("raw", escape.to_string_lossy().into_owned())
            .unwrap();
        let (stored, err) = store_call(&lua, &format!("{{ session = '{id}', path = raw }}")).await;
        assert!(stored.is_none());
        assert_eq!(err.as_deref(), Some(PATH_OUTSIDE_SESSION_ERR));
    }

    #[test_case("{ session = SESSION }" ; "neither_text_nor_path")]
    #[test_case("{ session = SESSION, text = 'x', path = 'y' }" ; "both_text_and_path")]
    #[tokio::test]
    async fn store_requires_exactly_one_source(opts: &str) {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        let (stored, err) = store_call(&lua, &opts.replace("SESSION", &format!("'{id}'"))).await;
        assert!(stored.is_none());
        assert_eq!(err.as_deref(), Some(TEXT_OR_PATH_ERR));
    }

    #[tokio::test]
    async fn store_without_session_is_an_error_pair() {
        let dir = TempDir::new().unwrap();
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        let (stored, err) = store_call(&lua, "{ text = 'x' }").await;
        assert!(stored.is_none());
        assert_eq!(err.as_deref(), Some(SESSION_REQUIRED_ERR));
    }

    #[tokio::test]
    async fn store_unknown_fields_are_rejected() {
        let dir = TempDir::new().unwrap();
        let id = MakiId::generate();
        let lua = lua_with(&dir, &PluginPermissions::trusted());
        let result: mlua::Result<(Value, Value)> = lua
            .load(format!(
                "return output.store({{ session = '{id}', text = 'x', bogus = 1 }})"
            ))
            .eval_async()
            .await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains(STORE_CONTEXT), "{message}");
    }
}
