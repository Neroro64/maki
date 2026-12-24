use std::fs::{File, read_link, symlink_metadata};
use std::io::Read;
use std::path::Path;
use std::process::Command;

use maki_agent::agent::live_header;
use maki_agent::cancel::CancelToken;
use maki_agent::session::StoredSession;
use maki_lua_macro::lua_fn;
use maki_storage::StateDir;
use mlua::{Lua, Result as LuaResult, UserDataRef};
use sha2::{Digest, Sha256};
use tokio::task::spawn_blocking;

use super::dispatch_ctx;
use crate::api::util::command::{NO_UI_ERR, UiAction, ui_roundtrip};
use crate::api::util::ctx::LuaCtx;
use crate::api::util::pair::{Pair, pair, try_pair};
use crate::runtime::{CANCELLED_MSG, host_ui};

const MAX_WORKSPACE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_WORKSPACE_FILES: usize = 20_000;
const WORKSPACE_LIMIT: &str = "workspace is too large to fingerprint";

fn fingerprint(root: &Path, cancel: &CancelToken) -> Result<String, String> {
    let git = |args: &[&str]| -> Result<Vec<u8>, String> {
        let output = Command::new("git")
            .current_dir(root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .output()
            .map_err(|error| format!("cannot inspect workspace: {error}"))?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(format!(
                "cannot inspect workspace: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    };
    let root = root.canonicalize().map_err(|error| error.to_string())?;
    let head = git(&["rev-parse", "--verify", "HEAD"])?;
    let index = git(&["ls-files", "--stage", "-z"])?;
    let files = git(&[
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ])?;
    let mut names: Vec<_> = files
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .collect();
    names.sort_unstable();
    names.dedup();
    if names.len() > MAX_WORKSPACE_FILES {
        return Err(WORKSPACE_LIMIT.to_owned());
    }
    let mut digest = Sha256::new();
    digest.update(root.to_string_lossy().as_bytes());
    digest.update(head);
    digest.update(index);
    let mut total = 0u64;
    let mut buffer = [0u8; 8192];
    for name in names {
        if cancel.is_cancelled() {
            return Err(CANCELLED_MSG.to_owned());
        }
        let name = std::str::from_utf8(name).map_err(|_| "non-UTF-8 workspace path")?;
        let path = root.join(name);
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name.as_bytes());
        let metadata = match symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                digest.update(b"missing");
                continue;
            }
            Err(error) => return Err(format!("cannot inspect {name}: {error}")),
        };
        if metadata.file_type().is_symlink() {
            digest.update(b"link");
            let target = read_link(&path).map_err(|error| error.to_string())?;
            let target = target.to_str().ok_or("non-UTF-8 symlink target")?;
            digest.update((target.len() as u64).to_le_bytes());
            digest.update(target.as_bytes());
        } else if metadata.is_file() {
            digest.update(b"file");
            total = total.checked_add(metadata.len()).ok_or(WORKSPACE_LIMIT)?;
            if total > MAX_WORKSPACE_BYTES {
                return Err(WORKSPACE_LIMIT.to_owned());
            }
            digest.update(metadata.len().to_le_bytes());
            let mut file =
                File::open(&path).map_err(|error| format!("cannot read {name}: {error}"))?;
            loop {
                if cancel.is_cancelled() {
                    return Err(CANCELLED_MSG.to_owned());
                }
                let size = file
                    .read(&mut buffer)
                    .map_err(|error| format!("cannot read {name}: {error}"))?;
                if size == 0 {
                    break;
                }
                digest.update(&buffer[..size]);
            }
        } else {
            return Err(format!("unsupported workspace entry: {name}"));
        }
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Fingerprint the current Git workspace, including tracked and non-ignored untracked files.
/// Returns an error if it cannot be checked within the fixed size limit.
/// @param ctx LuaCtx Agent context.
/// @return (string?, string?) Fingerprint or an error.
#[lua_fn(guard = FsRead)]
async fn workspace_fingerprint(lua: Lua, ctx: UserDataRef<LuaCtx>) -> LuaResult<Pair<String>> {
    let agent = try_pair!(dispatch_ctx(&ctx, "workspace_fingerprint"));
    let cancel = agent.cancel.clone();
    let state_dir = agent.state_dir.clone();
    let Some(session) = agent.session_id.as_ref().map(|session| session.id()) else {
        return Ok(crate::api::util::pair::err_pair("a session is required"));
    };
    drop(ctx);
    let ui = host_ui(&lua);
    let root = match ui_roundtrip(ui.as_ref(), |reply_tx| UiAction::ExportSession {
        id: session,
        reply_tx,
    })
    .await
    {
        Ok(result) => try_pair!(result).header.cwd,
        Err(error) if error == NO_UI_ERR => {
            if let Some(header) = live_header(session) {
                header.cwd.clone()
            } else {
                let state = match state_dir {
                    Some(state) => state,
                    None => try_pair!(StateDir::resolve()),
                };
                try_pair!(
                    spawn_blocking(move || StoredSession::read_only(session, &state)
                        .map(|stored| stored.cwd)
                        .map_err(|error| error.to_string()))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result)
                )
            }
        }
        Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
    };
    Ok(pair(
        spawn_blocking(move || fingerprint(Path::new(&root), &cancel))
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result),
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use maki_agent::cancel::CancelToken;
    use tempfile::tempdir;

    use super::fingerprint;

    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const TRACKED: &str = "tracked.txt";
    const UNTRACKED: &str = "new.txt";

    #[test_case::test_case(TRACKED ; "tracked")]
    #[test_case::test_case(UNTRACKED ; "untracked")]
    fn changed_workspace_is_detected(path: &str) {
        let dir = tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init"]);
        git(&["config", "user.name", "test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        fs::write(dir.path().join(TRACKED), FIRST).unwrap();
        git(&["add", TRACKED]);
        git(&["commit", "-m", FIRST]);
        let cancel = CancelToken::none();
        let first = fingerprint(dir.path(), &cancel).unwrap();
        fs::write(dir.path().join(path), SECOND).unwrap();
        assert_ne!(first, fingerprint(dir.path(), &cancel).unwrap());
    }
}
