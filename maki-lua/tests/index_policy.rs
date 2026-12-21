//! File eligibility is checked before reading or parsing source contents, and
//! the overview the model sees stays inside the agent output limits.

use std::path::Path;
use std::sync::Arc;

use maki_agent::AgentMode;
use maki_agent::tools::ToolRegistry;
use maki_agent::tools::test_support::stub_ctx;
use maki_config::PluginsConfig;
use maki_lua::PluginHost;
use serde_json::json;
use test_case::test_case;

const INDEX: &str = "index";
const DECLARATION: &str = "supported()";
const SOURCE: &str = "pub fn supported() { println!(\"body is not the overview\"); }\n";
const UNSUPPORTED: &str = "Unsupported file type:";
const GREP_GUIDANCE: &str = "use grep to locate relevant lines";
const CUT_NOTE: &str = "[output cut:";
const FILE_HINT: &str = "index has no depth or symbol filter";
const FILE_ALTERNATIVE: &str = "read with offset/limit";
const DIR_HINT: &str = "use glob with a pattern";
const CUT_LINES: usize = 8;
const CUT_BYTES: usize = 400;
const UNCUT_LINES: usize = 2000;
const UNCUT_BYTES: usize = 50_000;
/// The head/marker/tail block `cut_middle` joins, plus the blank line and the
/// note the tool appends after it.
const CUT_OVERHEAD_LINES: usize = 5;
/// Room for `[truncated N lines, M bytes]`, the marker `cut_middle` inserts
/// between the ends; six line digits and seven byte digits cover any indexed file.
const CUT_MARKER_BYTES: usize = "[truncated 999999 lines, 9999999 bytes]".len();
const DECLARATIONS: usize = 100;
const DIR_ENTRIES: usize = 60;

fn declarations(count: usize) -> String {
    (1..=count)
        .map(|i| format!("pub fn f{i}() {{}}\n"))
        .collect()
}

fn index_at(path: &Path, limits: Option<(usize, usize)>) -> Result<String, String> {
    let reg = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_builtins(&PluginsConfig {
        enabled: true,
        names: vec![INDEX.into()],
        ..PluginsConfig::default()
    })
    .unwrap();
    let mut ctx = stub_ctx(&AgentMode::Build);
    ctx.registry = Arc::clone(&reg);
    if let Some((lines, bytes)) = limits {
        ctx.config.max_output_lines = lines;
        ctx.config.max_output_bytes = bytes;
    }
    let entry = reg.get(INDEX).expect("index registered");
    let invocation = entry.tool.parse(&json!({ "path": path })).unwrap();
    maki_lua::test_support::runtime()
        .block_on(invocation.execute(&ctx))
        .output
        .map(|out| match out {
            maki_agent::ToolOutput::Plain(s) => s.text,
            other => panic!("unexpected output: {other:?}"),
        })
}

fn index_file(
    name: &str,
    content: &[u8],
    limits: Option<(usize, usize)>,
) -> Result<String, String> {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    index_at(&path, limits)
}

fn assert_cut_keeps_ends(
    out: &str,
    hint: &str,
    max_lines: usize,
    first: &str,
    middle: &str,
    last: &str,
) {
    assert!(out.contains(CUT_NOTE), "no cut note: {out}");
    assert!(
        out.contains(hint),
        "the hint must name how to narrow: {out}"
    );
    assert!(
        out.lines().count() <= max_lines + CUT_OVERHEAD_LINES,
        "over the line limit: {out}"
    );
    assert!(out.contains(first), "head dropped: {out}");
    assert!(out.contains(last), "tail dropped: {out}");
    assert!(!out.contains(middle), "middle kept: {out}");
}

#[test]
fn small_file_output_is_exact() {
    let out = index_file("main.rs", SOURCE.as_bytes(), None).expect("Rust is supported");
    assert_eq!(out, "fns:\n  pub supported() [1]");
}

#[test]
fn line_limit_keeps_head_and_tail_with_hint() {
    let out = index_file(
        "main.rs",
        declarations(DECLARATIONS).as_bytes(),
        Some((CUT_LINES, UNCUT_BYTES)),
    )
    .expect("Rust is supported");
    assert_cut_keeps_ends(
        &out,
        FILE_HINT,
        CUT_LINES,
        "f1()",
        &format!("f{}()", DECLARATIONS / 2),
        &format!("f{DECLARATIONS}()"),
    );
}

#[test]
fn byte_limit_keeps_head_and_tail_with_hint() {
    let out = index_file(
        "main.rs",
        declarations(DECLARATIONS).as_bytes(),
        Some((UNCUT_LINES, CUT_BYTES)),
    )
    .expect("Rust is supported");
    assert!(
        out.len() <= CUT_BYTES + CUT_MARKER_BYTES,
        "over the byte limit: {out}"
    );
    assert!(
        out.contains(FILE_ALTERNATIVE),
        "the way around must be named: {out}"
    );
    assert_cut_keeps_ends(
        &out,
        FILE_HINT,
        UNCUT_LINES,
        "f1()",
        &format!("f{}()", DECLARATIONS / 2),
        &format!("f{DECLARATIONS}()"),
    );
}

#[test]
fn directory_listing_is_capped_with_hint() {
    let dir = tempfile::TempDir::new().unwrap();
    for i in 0..DIR_ENTRIES {
        std::fs::write(dir.path().join(format!("entry-{i:02}.txt")), "").unwrap();
    }
    let out =
        index_at(dir.path(), Some((CUT_LINES, UNCUT_BYTES))).expect("directories are supported");
    assert_cut_keeps_ends(
        &out,
        DIR_HINT,
        CUT_LINES,
        "entry-00.txt",
        &format!("entry-{:02}.txt", DIR_ENTRIES / 2),
        &format!("entry-{:02}.txt", DIR_ENTRIES - 1),
    );
}

#[test]
fn supported_source_returns_declarations_instead_of_full_contents() {
    let out = index_file("main.rs", SOURCE.as_bytes(), None).expect("Rust is supported");
    assert!(out.contains(DECLARATION), "got: {out}");
    assert!(!out.contains("body is not the overview"), "got: {out}");
}

#[test_case("build.ps1" ; "powershell_script")]
#[test_case("module.psm1" ; "powershell_module")]
#[test_case("data.psd1" ; "powershell_data")]
#[test_case("notes.txt" ; "plain_text")]
#[test_case("LICENSE" ; "unmapped_filename")]
fn unsupported_files_are_rejected_without_reading_their_contents(name: &str) {
    let err = index_file(name, &[0xff], None).expect_err("unsupported file must be rejected");
    assert!(err.contains(UNSUPPORTED), "got: {err}");
    assert!(err.contains(GREP_GUIDANCE), "got: {err}");
}
