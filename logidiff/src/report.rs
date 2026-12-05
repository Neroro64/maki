//! Compact plain-text review for agents: a summary line, the review tree in
//! execution order, then one diff per changed symbol with file line numbers.

use crate::analysis::{self, Analysis, Node, Span, Status, TreeRow};
use crate::syntax::SymbolKind;
use similar::{ChangeTag, TextDiff};
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write};

const CONTEXT_LINES: usize = 2;
const INDENT: &str = "  ";
const UNCHANGED_GLYPH: &str = "=";
const REPEAT_NOTE: &str = " [repeat]";
pub const TREE_HEADING: &str = "# review tree";
pub const UNREACHED_HEADING: &str = "# changes outside the review tree";
pub const DIFFS_HEADING: &str = "# diffs";
const LEGEND: &str = "glyphs: ~ changed, + added, - removed, > moved, = unchanged context. \
Spans and hunk headers are 1-based file lines (base side for removed).";

/// Render the analysis. Unchanged symbols only appear in the tree as flow
/// context; every changed symbol gets exactly one diff, in review order, and
/// changes the tree does not reach are listed and diffed after it.
pub fn render(
    a: &Analysis,
    roots: &[String],
    base: &str,
    head: &str,
) -> Result<String, fmt::Error> {
    let mut out = String::new();
    let (added, removed, changed, moved) = a.summary;
    let files: HashSet<&str> = a
        .nodes
        .values()
        .filter(|node| node.status.is_change())
        .map(|node| node.file.as_str())
        .collect();
    writeln!(
        out,
        "logidiff {base} → {head}  files {}  symbols +{added} -{removed} ~{changed} >{moved}",
        files.len()
    )?;
    writeln!(out, "{LEGEND}")?;

    let mut order: Vec<&Node> = Vec::new();
    let mut seen = HashSet::new();
    writeln!(out, "\n{TREE_HEADING}")?;
    for row in expanded_rows(a, roots) {
        let Some(node) = a.nodes.get(&row.key) else {
            continue;
        };
        let repeat = if row.is_repeat { REPEAT_NOTE } else { "" };
        writeln!(
            out,
            "{}{} {}{repeat}",
            INDENT.repeat(row.depth),
            glyph(node.status),
            location(node)
        )?;
        if node.status.is_change() && seen.insert(node.key.clone()) {
            order.push(node);
        }
    }

    let mut unreached: Vec<&Node> = a
        .nodes
        .values()
        .filter(|node| node.status.is_change() && !seen.contains(&node.key))
        .collect();
    unreached.sort_by(|left, right| left.key.cmp(&right.key));
    if !unreached.is_empty() {
        writeln!(out, "\n{UNREACHED_HEADING}")?;
        for node in &unreached {
            writeln!(out, "{} {}", glyph(node.status), location(node))?;
        }
    }
    order.extend(unreached);

    writeln!(out, "\n{DIFFS_HEADING}")?;
    for node in order {
        write_diff(&mut out, a, node)?;
    }
    Ok(out)
}

fn expanded_rows(a: &Analysis, roots: &[String]) -> Vec<TreeRow> {
    let mut expanded = HashSet::new();
    loop {
        let rows = analysis::build_rows(a, roots, &expanded, true);
        let before = expanded.len();
        expanded.extend(
            rows.iter()
                .filter(|row| row.has_children)
                .map(|row| row.expand_key.clone()),
        );
        if expanded.len() == before {
            return rows;
        }
    }
}

fn glyph(status: Status) -> &'static str {
    match status {
        Status::Unchanged => UNCHANGED_GLYPH,
        _ => status.glyph(),
    }
}

fn span_label(span: &Span) -> String {
    format!("{}:{}-{}", span.file, span.start_row + 1, span.end_row)
}

fn location(node: &Node) -> String {
    let span = node.head.as_ref().or(node.base.as_ref());
    let mut text = match span {
        Some(span) => format!("{}  {}", node.name, span_label(span)),
        None => node.name.clone(),
    };
    if let Some(from) = &node.moved_from {
        text.push_str(&format!(" (from {from})"));
    }
    text
}

fn write_diff(out: &mut String, a: &Analysis, node: &Node) -> fmt::Result {
    writeln!(out, "\n## {} {}", glyph(node.status), location(node))?;
    if node.status == Status::Moved {
        return Ok(());
    }
    if node.kind == SymbolKind::File {
        return write_file_diff(out, a, node);
    }
    match (a.base_body(node), a.head_body(node)) {
        (Some(base), Some(head)) => {
            let base_start = node.base.as_ref().map_or(0, |span| span.start_row);
            let head_start = node.head.as_ref().map_or(0, |span| span.start_row);
            write_hunks(out, &base, &head, (base_start, head_start), |_, _| true)
        }
        (None, Some(body)) => write_whole(out, '+', &body),
        (Some(body), None) => write_whole(out, '-', &body),
        (None, None) => Ok(()),
    }
}

/// File nodes stand for edits outside every symbol; their spans can stretch
/// across whole files, so diff the full sources and keep only hunks with a
/// change no symbol span covers (those get their own diff).
fn write_file_diff(out: &mut String, a: &Analysis, node: &Node) -> fmt::Result {
    let source = |sources: &HashMap<String, String>, span: Option<&Span>| {
        span.and_then(|span| sources.get(&span.file))
            .map(|source| source.replace('\r', ""))
            .unwrap_or_default()
    };
    let base = source(&a.base_srcs, node.base.as_ref());
    let head = source(&a.head_srcs, node.head.as_ref());
    let base_file = node.base.as_ref().map(|span| span.file.as_str());
    let head_file = node.head.as_ref().map(|span| span.file.as_str());
    let symbols: Vec<&Node> = a
        .nodes
        .values()
        .filter(|other| other.kind != SymbolKind::File)
        .collect();
    let uncovered = |tag: ChangeTag, line: usize| {
        let (file, head_side) = match tag {
            ChangeTag::Insert => (head_file, true),
            _ => (base_file, false),
        };
        !symbols.iter().any(|symbol| {
            let span = if head_side {
                &symbol.head
            } else {
                &symbol.base
            };
            span.as_ref().is_some_and(|span| {
                Some(span.file.as_str()) == file && (span.start_row..span.end_row).contains(&line)
            })
        })
    };
    write_hunks(out, &base, &head, (0, 0), uncovered)
}

fn write_whole(out: &mut String, sign: char, body: &str) -> fmt::Result {
    for line in body.lines() {
        writeln!(out, "{sign}{line}")?;
    }
    Ok(())
}

/// `starts` are the 0-based file rows of the bodies; `keep` sees each edit's
/// tag and 0-based body line, and a hunk prints when it keeps any edit.
fn write_hunks(
    out: &mut String,
    base: &str,
    head: &str,
    (base_start, head_start): (usize, usize),
    keep: impl Fn(ChangeTag, usize) -> bool,
) -> fmt::Result {
    let diff = TextDiff::from_lines(base, head);
    for group in diff.grouped_ops(CONTEXT_LINES) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let kept = group
            .iter()
            .flat_map(|op| diff.iter_changes(op))
            .any(|change| {
                let line = match change.tag() {
                    ChangeTag::Equal => None,
                    ChangeTag::Delete => change.old_index(),
                    ChangeTag::Insert => change.new_index(),
                };
                line.is_some_and(|line| keep(change.tag(), line))
            });
        if !kept {
            continue;
        }
        let old = first.old_range().start..last.old_range().end;
        let new = first.new_range().start..last.new_range().end;
        writeln!(
            out,
            "@@ -{},{} +{},{} @@",
            base_start + old.start + 1,
            old.len(),
            head_start + new.start + 1,
            new.len()
        )?;
        for op in &group {
            for change in diff.iter_changes(op) {
                let sign = match change.tag() {
                    ChangeTag::Equal => ' ',
                    ChangeTag::Delete => '-',
                    ChangeTag::Insert => '+',
                };
                writeln!(out, "{sign}{}", change.value().trim_end_matches('\n'))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{DIFFS_HEADING, TREE_HEADING, render};
    use crate::analysis::{Inputs, analyze};
    use test_case::test_case;

    const PATH: &str = "src/lib.rs";

    fn report(base: &str, head: &str) -> String {
        let analysis = analyze(&Inputs {
            files: vec![(
                PATH.to_owned(),
                Some(base.to_owned()),
                Some(head.to_owned()),
            )],
            extra_head: Vec::new(),
            include_tests: true,
        });
        let roots: Vec<String> = analysis
            .entry_points
            .iter()
            .filter(|key| analysis.nodes[*key].relevant)
            .cloned()
            .collect();
        render(&analysis, &roots, "HEAD", "worktree").unwrap()
    }

    #[test]
    fn changed_callee_is_diffed_once_with_file_line_numbers() {
        let base = "fn run() {\n    step();\n}\n\nfn step() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n";
        let head = "fn run() {\n    step();\n}\n\nfn step() {\n    let a = 1;\n    let b = 20;\n    let c = 3;\n}\n";
        let text = report(base, head);
        let diffs = text.split_once(DIFFS_HEADING).unwrap().1;
        assert!(text.contains(TREE_HEADING), "{text}");
        assert_eq!(diffs.matches("## ~ step").count(), 1, "{text}");
        assert!(diffs.contains("@@ -5,5 +5,5 @@"), "{text}");
        assert!(
            diffs.contains("-    let b = 2;\n+    let b = 20;"),
            "{text}"
        );
        assert!(!diffs.contains("## = run"), "{text}");
    }

    #[test_case("", "fn added() {}\n", "## + added", "+fn added() {}"; "added_symbol")]
    #[test_case("fn removed() {}\n", "", "## - removed", "-fn removed() {}"; "removed_symbol")]
    fn whole_symbol_changes_list_every_line(base: &str, head: &str, heading: &str, line: &str) {
        let text = report(base, head);
        assert!(text.contains(heading), "{text}");
        assert!(text.contains(line), "{text}");
    }

    #[test]
    fn outside_symbol_edits_skip_hunks_symbols_already_diff() {
        let filler = "//\n".repeat(6);
        let base = format!("#![allow(dead_code)]\n{filler}fn f() {{\n    old();\n}}\n");
        let head = format!("#![allow(unused)]\n{filler}fn f() {{\n    new();\n}}\n");
        let text = report(&base, &head);
        let diffs = text.split_once(DIFFS_HEADING).unwrap().1;
        assert!(
            diffs.contains("-#![allow(dead_code)]\n+#![allow(unused)]"),
            "{text}"
        );
        assert_eq!(diffs.matches("+    new();").count(), 1, "{text}");
    }
}
