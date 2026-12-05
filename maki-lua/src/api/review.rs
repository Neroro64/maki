use std::path::PathBuf;

use maki_lua_macro::{lua_fn, lua_table};
use mlua::{Lua, Result as LuaResult, Table};

use crate::api::fs::expand_tilde;
use crate::api::session::headless_cwd;
use crate::api::util::convert::{TableExt, reject_unknown_fields};
use crate::api::util::pair::{Pair, err_pair, try_pair};
use crate::plugin_permissions::PluginPermissions;

const COMPACT_FIELDS: &[&str] = &["path", "base", "head", "tests"];

/// Compact plain-text review of a git change, built by logidiff: tree-sitter
/// symbols, call/contract graphs at both revisions, and the change ordered the
/// way it executes. The report has a summary line, a `# review tree` of entry
/// points with callees indented (`~` changed, `+` added, `-` removed, `>`
/// moved, `=` unchanged context), then `# diffs` with one `## ` section per
/// changed symbol and `@@ -base,len +head,len @@` hunks in file line numbers.
/// Edits outside every symbol appear under their file. Runs off the Lua thread;
/// analyses are cached per revision pair under the repository's git directory.
///
/// @param opts table? Fields:
///   - path (string?): directory inside the repository; defaults to the session cwd.
///   - base (string?): base revision, default `HEAD`.
///   - head (string?): head revision or `worktree` (default), which includes non-ignored untracked files.
///   - tests (boolean?): include test symbols, default true.
/// @return (string?, string?) Report text, or nil plus an error.
/// @example
/// local report, err = maki.review.compact({ base = "main" })
/// if not report then error(err) end
/// local path = maki.fn.retain_output(report)
#[lua_fn(guard = [FsRead, Run])]
async fn compact(lua: Lua, opts: Option<Table>) -> LuaResult<Pair<String>> {
    let opts = opts.as_ref();
    if let Some(opts) = opts {
        reject_unknown_fields(opts, COMPACT_FIELDS, "maki.review.compact")?;
    }
    let path = match opts.opt::<String>("path")? {
        Some(path) => expand_tilde(&path),
        None => PathBuf::from(try_pair!(headless_cwd(&lua))),
    };
    let base = opts.opt::<String>("base")?;
    let head = opts.opt::<String>("head")?;
    let tests = opts.opt_bool("tests").unwrap_or(true);
    let report = tokio::task::spawn_blocking(move || {
        logidiff::compact_review(&path, base.as_deref(), head.as_deref(), tests)
            .map_err(|error| format!("{error:#}"))
    })
    .await;
    match report {
        Ok(report) => Ok((Some(try_pair!(report)), None)),
        Err(error) => Ok(err_pair(format!("logidiff analysis panicked: {error}"))),
    }
}

lua_table! {
    /// Code review primitives backed by logidiff.
    "maki.review" => pub(crate) fn create_review_table(perms: &PluginPermissions), DOCS [
        compact(perms),
    ]
}
