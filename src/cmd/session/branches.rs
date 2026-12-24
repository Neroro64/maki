use std::collections::{BTreeMap, HashSet};

use color_eyre::Result;
use color_eyre::eyre::Context;
use maki_providers::Message;
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::sessions::{ForkProvenance, compress_archives};
use maki_ui::AppSession;
use serde::Serialize;

use super::parse_id;

#[derive(Serialize)]
struct Branch {
    id: MakiId,
    title: String,
    cwd: String,
    fork: Option<ForkProvenance>,
}

fn order_branches(mut branches: Vec<Branch>) -> Vec<(usize, Branch)> {
    branches.sort_unstable_by_key(|branch| branch.id);
    let positions: BTreeMap<MakiId, usize> = branches
        .iter()
        .enumerate()
        .map(|(index, branch)| (branch.id, index))
        .collect();
    let mut children = vec![Vec::new(); branches.len()];
    let mut roots = Vec::new();
    for (index, branch) in branches.iter().enumerate() {
        let parent = branch
            .fork
            .as_ref()
            .and_then(|fork| positions.get(&fork.parent_id));
        if let Some(&parent) = parent {
            children[parent].push(index);
        } else {
            roots.push(index);
        }
    }
    let mut ordered = Vec::with_capacity(branches.len());
    let mut visited = HashSet::new();
    let mut stack: Vec<(usize, usize)> = roots.into_iter().rev().map(|index| (index, 0)).collect();
    let mut remaining = 0;
    loop {
        if let Some((index, depth)) = stack.pop() {
            if !visited.insert(index) {
                continue;
            }
            ordered.push((depth, index));
            stack.extend(
                children[index]
                    .iter()
                    .rev()
                    .map(|&child| (child, depth + 1)),
            );
        } else {
            while remaining < branches.len() && visited.contains(&remaining) {
                remaining += 1;
            }
            if remaining == branches.len() {
                break;
            }
            stack.push((remaining, 0));
        }
    }
    let mut branches: Vec<Option<Branch>> = branches.into_iter().map(Some).collect();
    ordered
        .into_iter()
        .filter_map(|(depth, index)| branches[index].take().map(|branch| (depth, branch)))
        .collect()
}

pub(crate) fn tree(json: bool, storage: &StateDir) -> Result<()> {
    let summaries = AppSession::list_all(storage).context("list sessions")?;
    let mut branches = Vec::with_capacity(summaries.len());
    for summary in summaries {
        let session = AppSession::read_only(summary.id, storage)
            .with_context(|| format!("read session {}", summary.id))?;
        branches.push(Branch {
            id: session.id,
            title: session.title.clone(),
            cwd: session.cwd.clone(),
            fork: session.fork_provenance().cloned(),
        });
    }
    let ordered = order_branches(branches);
    if json {
        let branches: Vec<&Branch> = ordered.iter().map(|(_, branch)| branch).collect();
        println!(
            "{}",
            serde_json::to_string(&branches).context("serialize session tree")?
        );
    } else {
        for (depth, branch) in ordered {
            let indent = "  ".repeat(depth);
            let parent = branch
                .fork
                .map(|fork| {
                    format!(
                        " (parent {}, inherited {} messages)",
                        fork.parent_id, fork.inherited_messages
                    )
                })
                .unwrap_or_default();
            println!("{indent}{}  {}{parent}", branch.id, branch.title);
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct SessionDiff<'a> {
    left: MakiId,
    right: MakiId,
    common_prefix: usize,
    left_messages: &'a [Message],
    right_messages: &'a [Message],
}

fn compare<'a>(left: &'a AppSession, right: &'a AppSession) -> SessionDiff<'a> {
    let common_prefix = left
        .messages()
        .iter()
        .zip(right.messages())
        .take_while(|(a, b)| a == b)
        .count();
    SessionDiff {
        left: left.id,
        right: right.id,
        common_prefix,
        left_messages: &left.messages()[common_prefix..],
        right_messages: &right.messages()[common_prefix..],
    }
}

pub(crate) fn diff(left: &str, right: &str, json: bool, storage: &StateDir) -> Result<()> {
    let left = AppSession::read_only(parse_id(left)?, storage).context("read left session")?;
    let right = AppSession::read_only(parse_id(right)?, storage).context("read right session")?;
    let diff = compare(&left, &right);
    if json {
        println!(
            "{}",
            serde_json::to_string(&diff).context("serialize session diff")?
        );
    } else {
        println!("Common prefix: {} messages", diff.common_prefix);
        for (label, messages) in [("-", diff.left_messages), ("+", diff.right_messages)] {
            for message in messages {
                println!(
                    "{label} {}",
                    serde_json::to_string(message).context("serialize message")?
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn compress(session_id: &str, storage: &StateDir) -> Result<()> {
    let id = parse_id(session_id)?;
    let count = compress_archives(id, storage).context("compress session archives")?;
    println!("Compressed {count} archive windows for {id}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Branch, compare, order_branches};
    use maki_providers::Message;
    use maki_storage::id::MakiId;
    use maki_storage::sessions::ForkProvenance;
    use maki_ui::AppSession;

    fn branch(id: MakiId, parent: Option<MakiId>) -> Branch {
        Branch {
            id,
            title: String::new(),
            cwd: String::new(),
            fork: parent.map(|parent_id| ForkProvenance {
                parent_id,
                inherited_messages: 1,
            }),
        }
    }

    #[test]
    fn tree_groups_children_and_preserves_orphans_and_cycles() {
        let root = MakiId::generate();
        let child = MakiId::generate();
        let orphan = MakiId::generate();
        let cycle = MakiId::generate();
        let ordered = order_branches(vec![
            branch(child, Some(root)),
            branch(cycle, Some(cycle)),
            branch(root, None),
            branch(orphan, Some(MakiId::generate())),
        ]);
        assert_eq!(ordered.len(), 4);
        let parent = ordered
            .iter()
            .position(|(_, branch)| branch.id == root)
            .unwrap();
        assert_eq!(ordered[parent + 1].1.id, child);
        assert_eq!(ordered[parent + 1].0, 1);
        assert_eq!(
            ordered
                .iter()
                .find(|(_, branch)| branch.id == orphan)
                .unwrap()
                .0,
            0
        );
        assert_eq!(
            ordered
                .iter()
                .find(|(_, branch)| branch.id == cycle)
                .unwrap()
                .0,
            0
        );
    }

    #[test]
    fn diff_reports_divergent_suffixes_after_common_prefix() {
        let mut left = AppSession::new("model", "cwd");
        let mut right = AppSession::new("model", "cwd");
        left.push_message(Message::user("shared".into()));
        right.push_message(Message::user("shared".into()));
        left.push_message(Message::user("left".into()));
        right.push_message(Message::user("right".into()));
        let diff = compare(&left, &right);
        assert_eq!(diff.common_prefix, 1);
        assert_eq!(diff.left_messages, &left.messages()[1..]);
        assert_eq!(diff.right_messages, &right.messages()[1..]);
    }
}
