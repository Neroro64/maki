use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::{ToolAudience, ToolContext, ToolRegistry};
use maki_agent::{AgentMode, ToolOutput};
use maki_config::PluginsConfig;
use maki_lua::PluginHost;
use maki_lua::test_support::runtime;
use serde_json::{Value, json};
use tempfile::TempDir;

const TOOL: &str = "review_diff";
const ERROR_PREFIX: &str = "review_diff error: ";
const NOT_A_REPO: &str = "not a git repository";
const REPORT_PREFIX: &str = "Report: ";
const REPORT_SUFFIX: &str = " (";
const DIFFS_HEADING: &str = "# diffs";
const SOURCE: &str = "fn main() {\n    step();\n}\n\nfn step() {\n    let value = 1;\n}\n";
const EDITED: &str = "fn main() {\n    step();\n}\n\nfn step() {\n    let value = 2;\n}\n";

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn edited_repository() -> TempDir {
    let directory = TempDir::new().expect("fixture directory");
    let repo = directory.path();
    git(repo, &["init", "--quiet"]);
    git(repo, &["config", "core.autocrlf", "false"]);
    git(repo, &["config", "core.hooksPath", ".git/no-hooks"]);
    git(repo, &["config", "user.name", "Review Diff Tests"]);
    git(
        repo,
        &["config", "user.email", "review-diff@example.invalid"],
    );
    fs::write(repo.join("main.rs"), SOURCE).expect("fixture source");
    git(repo, &["add", "."]);
    git(
        repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );
    fs::write(repo.join("main.rs"), EDITED).expect("edited source");
    directory
}

fn execute(input: Value) -> Result<String, String> {
    let registry = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&registry)).expect("create Lua host");
    host.load_builtins(&PluginsConfig {
        enabled: true,
        names: vec![TOOL.to_owned()],
        packages: Vec::new(),
        opts: HashMap::new(),
    })
    .expect("load real builtin and its permission manifest");
    let mut ctx: ToolContext = stub_ctx(&AgentMode::Build);
    ctx.registry = Arc::clone(&registry);
    ctx.audience = ToolAudience::MAIN;
    let tool = registry.get(TOOL).expect("builtin tool registered");
    let invocation = tool.tool.parse(&input).expect("valid tool input");
    runtime()
        .block_on(invocation.execute(&ctx))
        .output
        .map(|output| match output {
            ToolOutput::Plain(text) | ToolOutput::Markdown(text) => text.text,
            other => panic!("unexpected output: {other:?}"),
        })
}

#[test]
fn report_goes_to_a_file_and_only_its_index_is_returned() {
    let directory = edited_repository();
    let output = execute(json!({ "path": directory.path().to_str().expect("UTF-8 path") }))
        .expect("review succeeds");
    let report_path = output
        .lines()
        .find_map(|line| line.strip_prefix(REPORT_PREFIX))
        .and_then(|rest| rest.rsplit_once(REPORT_SUFFIX))
        .map(|(path, _)| path)
        .unwrap_or_else(|| panic!("no report path in {output}"));
    let report = fs::read_to_string(report_path).expect("report file is readable");
    fs::remove_file(report_path).expect("remove report");
    assert!(output.contains(DIFFS_HEADING), "{output}");
    assert!(!output.contains("let value"), "{output}");
    assert!(
        report.contains("-    let value = 1;\n+    let value = 2;"),
        "{report}"
    );
}

#[test]
fn outside_a_repository_is_an_error() {
    let directory = TempDir::new().expect("fixture directory");
    let error = execute(json!({ "path": directory.path().to_str().expect("UTF-8 path") }))
        .expect_err("a non-repository must fail");
    assert!(error.starts_with(ERROR_PREFIX), "{error}");
    assert!(error.contains(NOT_A_REPO), "{error}");
}
