//! JSON summary of a scanned tree for the command line.

use crate::scan::{CoverageIssue, IssueKind};
use crate::tree::Tree;
use serde_json::{Value, json};
use std::path::Path;

const LARGEST_CHILDREN: usize = 10;

fn kind_name(kind: IssueKind) -> &'static str {
    match kind {
        IssueKind::Reparse => "reparse",
        IssueKind::AccessDenied => "access_denied",
        IssueKind::NotFound => "not_found",
        IssueKind::UnknownSize => "unknown_size",
        IssueKind::NodeLimit => "node_limit",
        IssueKind::Mft => "mft",
        IssueKind::Io => "directory_io",
    }
}

pub(crate) fn summary(tree: &Tree, issues: &[CoverageIssue], path: &Path) -> Value {
    let total = tree.total(tree.root());
    let mut largest = Vec::with_capacity(LARGEST_CHILDREN + 1);
    for child in tree.children(tree.root()) {
        let bytes = tree.total(child).known_bytes;
        let position = largest.partition_point(|&(previous, previous_bytes)| {
            previous_bytes > bytes
                || (previous_bytes == bytes && tree.name(previous) <= tree.name(child))
        });
        if position < LARGEST_CHILDREN {
            largest.insert(position, (child, bytes));
            largest.truncate(LARGEST_CHILDREN);
        }
    }
    let children: Vec<_> = largest
        .into_iter()
        .map(|(id, _)| {
            let total = tree.total(id);
            let known_bytes = total
                .known_bytes
                .filter(|bytes| !total.incomplete || *bytes != 0);
            json!({
                "name": String::from_utf16_lossy(tree.name(id)),
                "path": tree.path(id, path).to_string_lossy(),
                "directory": tree.is_dir(id),
                "known_bytes": known_bytes,
                "incomplete": total.incomplete,
                "overflow": total.overflow,
            })
        })
        .collect();
    let coverage_issues: Vec<_> = issues
        .iter()
        .map(|issue| {
            json!({
                "path": tree.path(issue.node, path).to_string_lossy(),
                "kind": kind_name(issue.kind),
                "os_code": issue.os_code,
            })
        })
        .collect();
    json!({
        "entries_including_root": tree.len(),
        "known_bytes": total.known_bytes,
        "incomplete": total.incomplete,
        "overflow": total.overflow,
        "largest_children": children,
        "coverage_issues": coverage_issues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_lists_the_largest_children_and_names_issues() {
        let mut tree = Tree::new();
        let root = tree.root();
        for index in 0..12_u16 {
            tree.add_file(root, &[97 + index], Some(u64::from(index % 6) * 10));
        }
        let gap = tree.add_dir(root, &[122]);
        tree.seal_dir(root);
        tree.finalize();
        let issues = [CoverageIssue {
            node: gap,
            kind: IssueKind::AccessDenied,
            os_code: Some(5),
        }];
        let value = summary(&tree, &issues, Path::new(r"C:\x"));
        let names: Vec<_> = value["largest_children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|child| child["name"].as_str().unwrap().to_owned())
            .collect();
        // Larger first, equal sizes by name.
        assert_eq!(names, ["f", "l", "e", "k", "d", "j", "c", "i", "b", "h"]);
        assert_eq!(value["entries_including_root"], json!(14));
        assert_eq!(value["known_bytes"], json!(300));
        assert_eq!(value["incomplete"], json!(true));
        assert_eq!(value["coverage_issues"][0]["kind"], json!("access_denied"));
        assert_eq!(value["coverage_issues"][0]["path"], json!(r"C:\x\z"));
        assert_eq!(value["coverage_issues"][0]["os_code"], json!(5));
    }
}
