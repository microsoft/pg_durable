// Copyright (c) Microsoft Corporation.
// Licensed under the PostgreSQL License.

//! Which node-status writes ride on others in `NodeStatusVersion::Folded` graphs.
//!
//! ⚠️ Deterministic code: the orchestration copies these lists into recorded
//! activity inputs, so every collection here is ordered.
//!
//! A THEN node runs its left child, then its right child, and returns the right
//! child's result. Following left children through THEN nodes reaches the node
//! that starts when the THEN starts (its *first step*), and following right
//! children reaches the node whose success completes it with the same result (its
//! *last step*). Nothing is decided in between. When that step is a SQL node, the
//! THEN's `running` is written by the SQL activity and its `completed` by the SQL
//! node's completion write, so the THEN needs no status activities of its own on
//! the success path.
//!
//! The walk stops at every other node type, which includes everything that moves
//! work to another orchestration (JOIN/RACE branches and non-root loops), so a
//! THEN and its first and last steps always run in the same orchestration.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::types::{FunctionGraph, FunctionNode, NodeStatusVersion};

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct FoldPlan {
    /// SQL node id → THEN node ids whose first step it is, in id order.
    starts_with: BTreeMap<String, Vec<String>>,
    /// SQL node id → THEN node ids whose last step it is, in id order.
    finishes_with: BTreeMap<String, Vec<String>>,
    /// THEN node ids whose first step is a SQL node.
    start_folded: BTreeSet<String>,
    /// THEN node ids whose last step is a SQL node.
    finish_folded: BTreeSet<String>,
}

impl FoldPlan {
    /// The plan for a graph recorded as `Folded`; `None` keeps legacy status writes.
    pub(crate) fn for_graph(graph: &FunctionGraph) -> Option<Arc<Self>> {
        (graph.node_status_version == NodeStatusVersion::Folded).then(|| Arc::new(Self::new(graph)))
    }

    fn new(graph: &FunctionGraph) -> Self {
        let mut plan = Self::default();
        let mut first_steps = BTreeMap::new();
        let mut last_steps = BTreeMap::new();
        for (id, node) in &graph.nodes {
            if !is_type(node, "then") {
                continue;
            }
            let first = spine_end(graph, id, |n| n.left_node.as_deref(), &mut first_steps);
            if let Some(step) = first.filter(|step| is_sql(graph, step)) {
                plan.starts_with
                    .entry(step.to_string())
                    .or_default()
                    .push(id.clone());
                plan.start_folded.insert(id.clone());
            }
            let last = spine_end(graph, id, |n| n.right_node.as_deref(), &mut last_steps);
            if let Some(step) = last.filter(|step| is_sql(graph, step)) {
                plan.finishes_with
                    .entry(step.to_string())
                    .or_default()
                    .push(id.clone());
                plan.finish_folded.insert(id.clone());
            }
        }
        plan
    }

    /// THEN nodes that a SQL node's activity marks running along with itself.
    pub(crate) fn starts_with(&self, sql_node: &str) -> &[String] {
        self.starts_with.get(sql_node).map_or(&[], Vec::as_slice)
    }

    /// THEN nodes that complete, with the same result, when a SQL node succeeds.
    pub(crate) fn finishes_with(&self, sql_node: &str) -> &[String] {
        self.finishes_with.get(sql_node).map_or(&[], Vec::as_slice)
    }

    /// Whether a THEN node's `running` is written by its first SQL step.
    pub(crate) fn start_folded(&self, then_node: &str) -> bool {
        self.start_folded.contains(then_node)
    }

    /// Whether a THEN node's successful completion is written by its last SQL step.
    pub(crate) fn finish_folded(&self, then_node: &str) -> bool {
        self.finish_folded.contains(then_node)
    }
}

fn is_type(node: &FunctionNode, node_type: &str) -> bool {
    node.node_type.eq_ignore_ascii_case(node_type)
}

fn is_sql(graph: &FunctionGraph, id: &str) -> bool {
    graph.nodes.get(id).is_some_and(|node| is_type(node, "sql"))
}

/// Follows `next` from `start` through THEN nodes and returns the first non-THEN
/// node reached, or `None` for a malformed spine. Ends are memoized for every THEN
/// visited, so the whole graph costs O(n); orchestration code reruns on every
/// replayed turn, so a per-THEN walk would make long chains quadratic.
fn spine_end<'g>(
    graph: &'g FunctionGraph,
    start: &'g str,
    next: fn(&FunctionNode) -> Option<&str>,
    memo: &mut BTreeMap<&'g str, Option<&'g str>>,
) -> Option<&'g str> {
    let mut path = Vec::new();
    let mut current = start;
    let end = loop {
        if let Some(&known) = memo.get(current) {
            break known;
        }
        let Some((id, node)) = graph.nodes.get_key_value(current) else {
            break None;
        };
        if !is_type(node, "then") {
            break Some(id.as_str());
        }
        // A spine longer than the graph has a cycle; leave it unfolded.
        if path.len() > graph.nodes.len() {
            break None;
        }
        path.push(id.as_str());
        match next(node) {
            Some(child) => current = child,
            None => break None,
        }
    };
    for then_id in path {
        memo.insert(then_id, end);
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SqlQuotingVersion;

    fn node(id: &str, node_type: &str, left: Option<&str>, right: Option<&str>) -> FunctionNode {
        FunctionNode {
            id: id.to_string(),
            node_type: node_type.to_string(),
            query: None,
            result_name: None,
            left_node: left.map(str::to_string),
            right_node: right.map(str::to_string),
            submitted_by: "alice".to_string(),
            database: None,
        }
    }

    fn graph(root: &str, nodes: Vec<FunctionNode>) -> FunctionGraph {
        FunctionGraph {
            instance_id: "inst".to_string(),
            root_node_id: root.to_string(),
            nodes: nodes.into_iter().map(|n| (n.id.clone(), n)).collect(),
            sql_quoting_version: SqlQuotingVersion::V1,
            node_status_version: NodeStatusVersion::Folded,
        }
    }

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn two_step_chain_folds_into_both_steps() {
        let plan = FoldPlan::new(&graph(
            "t",
            vec![
                node("t", "THEN", Some("a"), Some("b")),
                node("a", "SQL", None, None),
                node("b", "SQL", None, None),
            ],
        ));
        assert_eq!(plan.starts_with("a"), ids(&["t"]));
        assert_eq!(plan.finishes_with("b"), ids(&["t"]));
        assert!(plan.starts_with("b").is_empty());
        assert!(plan.finishes_with("a").is_empty());
        assert!(plan.start_folded("t") && plan.finish_folded("t"));
    }

    #[test]
    fn left_nested_chain_starts_every_then_with_the_first_statement() {
        // ('a' ~> 'b') ~> 'c'
        let plan = FoldPlan::new(&graph(
            "t2",
            vec![
                node("t2", "THEN", Some("t1"), Some("c")),
                node("t1", "THEN", Some("a"), Some("b")),
                node("a", "SQL", None, None),
                node("b", "SQL", None, None),
                node("c", "SQL", None, None),
            ],
        ));
        assert_eq!(plan.starts_with("a"), ids(&["t1", "t2"]));
        assert_eq!(plan.finishes_with("b"), ids(&["t1"]));
        assert_eq!(plan.finishes_with("c"), ids(&["t2"]));
    }

    #[test]
    fn right_nested_chain_finishes_every_then_with_the_last_statement() {
        // 'a' ~> ('b' ~> 'c')
        let plan = FoldPlan::new(&graph(
            "t1",
            vec![
                node("t1", "THEN", Some("a"), Some("t2")),
                node("t2", "THEN", Some("b"), Some("c")),
                node("a", "SQL", None, None),
                node("b", "SQL", None, None),
                node("c", "SQL", None, None),
            ],
        ));
        assert_eq!(plan.starts_with("a"), ids(&["t1"]));
        assert_eq!(plan.starts_with("b"), ids(&["t2"]));
        assert_eq!(plan.finishes_with("c"), ids(&["t1", "t2"]));
    }

    #[test]
    fn non_sql_steps_keep_their_then_unfolded() {
        // df.sleep(1) ~> df.if(...), and a JOIN on the left of another THEN.
        let plan = FoldPlan::new(&graph(
            "t1",
            vec![
                node("t1", "THEN", Some("s"), Some("i")),
                node("s", "SLEEP", None, None),
                node("i", "IF", Some("c"), Some("x")),
                node("c", "SQL", None, None),
                node("x", "SQL", None, None),
                node("t2", "THEN", Some("j"), Some("z")),
                node("j", "JOIN", Some("c"), Some("x")),
                node("z", "SQL", None, None),
            ],
        ));
        assert!(!plan.start_folded("t1") && !plan.finish_folded("t1"));
        assert!(!plan.start_folded("t2"));
        assert!(plan.finish_folded("t2"));
        assert_eq!(plan.finishes_with("z"), ids(&["t2"]));
        assert!(plan.starts_with("c").is_empty());
    }

    #[test]
    fn malformed_spines_stay_unfolded() {
        let plan = FoldPlan::new(&graph(
            "t1",
            vec![
                node("t1", "THEN", Some("t2"), Some("missing")),
                node("t2", "THEN", Some("t1"), Some("a")),
                node("a", "SQL", None, None),
            ],
        ));
        assert!(!plan.start_folded("t1") && !plan.start_folded("t2"));
        assert!(!plan.finish_folded("t1"));
        assert_eq!(plan.finishes_with("a"), ids(&["t2"]));
    }

    #[test]
    fn plan_ignores_node_insertion_order() {
        let forward = vec![
            node("t2", "THEN", Some("t1"), Some("c")),
            node("t1", "THEN", Some("a"), Some("b")),
            node("a", "SQL", None, None),
            node("b", "SQL", None, None),
            node("c", "SQL", None, None),
        ];
        let mut reversed: Vec<FunctionNode> = forward.clone();
        reversed.reverse();
        assert_eq!(
            FoldPlan::new(&graph("t2", forward)),
            FoldPlan::new(&graph("t2", reversed))
        );
    }

    #[test]
    fn legacy_graphs_have_no_plan() {
        let mut legacy = graph("a", vec![node("a", "SQL", None, None)]);
        legacy.node_status_version = NodeStatusVersion::Legacy;
        assert!(FoldPlan::for_graph(&legacy).is_none());
        legacy.node_status_version = NodeStatusVersion::Folded;
        assert!(FoldPlan::for_graph(&legacy).is_some());
    }
}
