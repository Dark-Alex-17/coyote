use super::types::Graph;
use super::validator::flow_edges;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};

/// Fewest and most hops to each reached node.
pub(super) type HopRanges = HashMap<String, (usize, usize)>;

/// Reachability over declared main-flow edges only (`next`, `fallback`,
/// approval `routes` and `on_other`); a script's run-time `_next` is not
/// followed. An edge is dropped when both ends share a strongly connected
/// component and it does not lead to a node more hops from `start` than
/// its source, by breadth-first count (nodes `start` cannot reach count
/// from zero again, in id order). The rule depends on the graph's shape,
/// not on node names, and every cycle has such an edge, so what remains is
/// acyclic: no node reaches itself and any non-empty set of nodes has one
/// that no other member reaches.
pub(super) struct ForwardReach {
    successors: HashMap<String, Vec<String>>,
    topo_order: Vec<String>,
    reach: HashMap<String, HashSet<String>>,
}

impl ForwardReach {
    pub(super) fn new(graph: &Graph) -> Self {
        let mut ids = graph.node_ids();
        ids.sort_unstable();
        let declared: HashMap<String, Vec<String>> = ids
            .iter()
            .map(|&id| {
                let mut targets = graph.get_node(id).map(flow_edges).unwrap_or_default();
                targets.retain(|t| graph.has_node(t));
                targets.sort();
                targets.dedup();
                (id.to_string(), targets)
            })
            .collect();
        let roots: Vec<&str> = std::iter::once(graph.start.as_str())
            .chain(ids.iter().copied())
            .filter(|id| graph.has_node(id))
            .collect();

        let depth = hop_depths(&declared, &roots);
        let component = Components::of(&declared, &roots);
        let successors: HashMap<String, Vec<String>> = declared
            .iter()
            .map(|(id, targets)| {
                let kept = targets
                    .iter()
                    .filter(|t| component[*t] != component[id] || depth[*t] > depth[id])
                    .cloned()
                    .collect();
                (id.clone(), kept)
            })
            .collect();

        // Tarjan numbers a component after every component it reaches, and
        // kept edges inside a component lead deeper, so this order puts each
        // kept edge's source before its target.
        let mut topo_order: Vec<String> = declared.keys().cloned().collect();
        topo_order.sort_by_key(|id| (Reverse(component[id]), depth[id]));

        let mut reach: HashMap<String, HashSet<String>> = HashMap::new();
        for id in topo_order.iter().rev() {
            let mut reached = HashSet::new();
            for next in &successors[id] {
                reached.insert(next.clone());
                reached.extend(reach[next].iter().cloned());
            }
            reach.insert(id.clone(), reached);
        }
        Self {
            successors,
            topo_order,
            reach,
        }
    }

    pub(super) fn reaches(&self, from: &str, to: &str) -> bool {
        self.reach.get(from).is_some_and(|r| r.contains(to))
    }

    /// Splits `pending` into the nodes that may run now and the nodes held
    /// back because another pending node can still route to them.
    pub(super) fn hold_back(&self, pending: HashSet<String>) -> (HashSet<String>, HashSet<String>) {
        let (held, runnable): (HashSet<String>, HashSet<String>) = pending
            .iter()
            .cloned()
            .partition(|id| pending.iter().any(|other| self.reaches(other, id)));
        (runnable, held)
    }

    /// Hops from `from` to each node it reaches, `from` itself included at
    /// zero.
    pub(super) fn hop_ranges(&self, from: &str) -> HopRanges {
        let mut ranges = HashMap::from([(from.to_string(), (0, 0))]);
        for id in &self.topo_order {
            let Some(&(fewest, most)) = ranges.get(id) else {
                continue;
            };
            for next in &self.successors[id] {
                let range = ranges.entry(next.clone()).or_insert((fewest + 1, most + 1));
                range.0 = range.0.min(fewest + 1);
                range.1 = range.1.max(most + 1);
            }
        }
        ranges
    }
}

fn hop_depths(successors: &HashMap<String, Vec<String>>, roots: &[&str]) -> HashMap<String, usize> {
    let mut depth: HashMap<String, usize> = HashMap::new();
    for &root in roots {
        if depth.contains_key(root) {
            continue;
        }
        depth.insert(root.to_string(), 0);
        let mut queue = VecDeque::from([root.to_string()]);
        while let Some(id) = queue.pop_front() {
            let next_depth = depth[&id] + 1;
            for next in &successors[&id] {
                if !depth.contains_key(next) {
                    depth.insert(next.clone(), next_depth);
                    queue.push_back(next.clone());
                }
            }
        }
    }
    depth
}

/// Tarjan's strongly connected components.
struct Components<'a> {
    successors: &'a HashMap<String, Vec<String>>,
    index: HashMap<String, usize>,
    low: HashMap<String, usize>,
    stack: Vec<String>,
    on_stack: HashSet<String>,
    component: HashMap<String, usize>,
    count: usize,
}

impl<'a> Components<'a> {
    fn of(successors: &'a HashMap<String, Vec<String>>, roots: &[&str]) -> HashMap<String, usize> {
        let mut walk = Self {
            successors,
            index: HashMap::new(),
            low: HashMap::new(),
            stack: Vec::new(),
            on_stack: HashSet::new(),
            component: HashMap::new(),
            count: 0,
        };
        for &root in roots {
            if !walk.index.contains_key(root) {
                walk.visit(root);
            }
        }
        walk.component
    }

    fn visit(&mut self, id: &str) {
        let index = self.index.len();
        self.index.insert(id.to_string(), index);
        self.low.insert(id.to_string(), index);
        self.stack.push(id.to_string());
        self.on_stack.insert(id.to_string());

        let successors = self.successors;
        for next in &successors[id] {
            let reached = if !self.index.contains_key(next) {
                self.visit(next);
                self.low[next]
            } else if self.on_stack.contains(next) {
                self.index[next]
            } else {
                continue;
            };
            let low = self.low.get_mut(id).expect("visited node has a low link");
            *low = (*low).min(reached);
        }

        if self.low[id] == index {
            while let Some(member) = self.stack.pop() {
                self.on_stack.remove(&member);
                let done = member == id;
                self.component.insert(member, self.count);
                if done {
                    break;
                }
            }
            self.count += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(yaml: &str) -> Graph {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    const UNEVEN: &str = r#"
name: t
start: fork
nodes:
  fork:
    type: script
    script: s.sh
    next: [a, b]
  a:
    type: script
    script: s.sh
    next: join
  b:
    type: script
    script: s.sh
    fallback: b_fault
    next: join
  b_fault:
    type: script
    script: s.sh
    next: join
  join:
    type: end
    output: x
"#;

    #[test]
    fn a_node_that_another_pending_node_reaches_is_held() {
        let reach = ForwardReach::new(&graph(UNEVEN));
        let (runnable, held) = reach.hold_back(set(&["join", "b_fault"]));
        assert_eq!(runnable, set(&["b_fault"]));
        assert_eq!(held, set(&["join"]));
    }

    #[test]
    fn unrelated_pending_nodes_all_run() {
        let reach = ForwardReach::new(&graph(UNEVEN));
        let (runnable, held) = reach.hold_back(set(&["a", "b"]));
        assert_eq!(runnable, set(&["a", "b"]));
        assert!(held.is_empty());
    }

    #[test]
    fn hop_ranges_cover_the_fallback_detour() {
        let reach = ForwardReach::new(&graph(UNEVEN));
        assert_eq!(reach.hop_ranges("b").get("join"), Some(&(1, 2)));
        assert_eq!(reach.hop_ranges("a").get("join"), Some(&(1, 1)));
    }

    #[test]
    fn a_back_edge_is_dropped_so_no_node_reaches_itself() {
        let reach = ForwardReach::new(&graph(
            r#"
name: t
start: x
nodes:
  x:
    type: script
    script: s.sh
    next: y
  y:
    type: script
    script: s.sh
    fallback: x
    next: done
  done:
    type: end
    output: x
"#,
        ));
        assert!(reach.reaches("x", "y"));
        assert!(!reach.reaches("y", "x"));
        assert!(!reach.reaches("x", "x"));
        let (runnable, held) = reach.hold_back(set(&["x", "y"]));
        assert_eq!(runnable, set(&["x"]));
        assert_eq!(held, set(&["y"]));
    }

    #[test]
    fn a_self_loop_is_dropped_and_still_holds_the_join() {
        let reach = ForwardReach::new(&graph(
            r#"
name: t
start: fork
nodes:
  fork:
    type: script
    script: s.sh
    next: [a, b]
  a:
    type: script
    script: s.sh
    next: join
  b:
    type: script
    script: s.sh
    fallback: b
    next: join
  join:
    type: end
    output: x
"#,
        ));
        assert!(!reach.reaches("b", "b"));
        assert!(reach.reaches("b", "join"));
        let (runnable, held) = reach.hold_back(set(&["b", "join"]));
        assert_eq!(runnable, set(&["b"]));
        assert_eq!(held, set(&["join"]));
    }

    fn loop_back_graph(left: &str, right: &str, join: &str) -> Graph {
        graph(&format!(
            r#"
name: t
start: fork
nodes:
  fork:
    type: script
    script: s.sh
    next: [{left}, {right}]
  {left}:
    type: script
    script: s.sh
    next: {join}
  {right}:
    type: script
    script: s.sh
    next: {join}
  {join}:
    type: script
    script: s.sh
    fallback: {right}
    next: done
  done:
    type: end
    output: x
"#
        ))
    }

    #[test]
    fn the_edge_closing_a_loop_back_to_a_branch_is_the_one_dropped() {
        let reach = ForwardReach::new(&loop_back_graph("x", "y", "join"));
        assert!(reach.reaches("y", "join"));
        assert!(!reach.reaches("join", "y"));
        assert!(!reach.reaches("x", "y"));
        let (runnable, held) = reach.hold_back(set(&["x", "y"]));
        assert_eq!(runnable, set(&["x", "y"]));
        assert!(held.is_empty());
        let (runnable, held) = reach.hold_back(set(&["join", "y"]));
        assert_eq!(runnable, set(&["y"]));
        assert_eq!(held, set(&["join"]));
    }

    #[test]
    fn renaming_nodes_does_not_change_which_edge_is_dropped() {
        for (left, right, join) in [("x", "y", "join"), ("a", "b", "z"), ("q", "a", "m")] {
            let reach = ForwardReach::new(&loop_back_graph(left, right, join));
            let names = format!("{left}/{right}/{join}");
            assert!(reach.reaches(left, join), "{names}");
            assert!(reach.reaches(right, join), "{names}");
            assert!(!reach.reaches(join, right), "{names}");
            assert!(!reach.reaches(left, right), "{names}");
            assert_eq!(reach.hop_ranges("fork").get(join), Some(&(2, 2)), "{names}");
            let (runnable, held) = reach.hold_back(set(&[left, right]));
            assert_eq!(runnable, set(&[left, right]), "{names}");
            assert!(held.is_empty(), "{names}");
        }
    }

    #[test]
    fn a_join_reached_only_through_an_approval_route_is_held() {
        let reach = ForwardReach::new(&graph(
            r#"
name: t
start: fork
nodes:
  fork:
    type: script
    script: s.sh
    next: [a, gate]
  a:
    type: script
    script: s.sh
    next: join
  gate:
    type: approval
    question: ok?
    options: [yes, no]
    routes:
      yes: join
      no: stop
    on_other: stop
  join:
    type: end
    output: x
  stop:
    type: end
    output: stopped
"#,
        ));
        let (runnable, held) = reach.hold_back(set(&["gate", "join"]));
        assert_eq!(runnable, set(&["gate"]));
        assert_eq!(held, set(&["join"]));
    }

    #[test]
    fn a_target_only_a_run_time_next_could_reach_is_not_held() {
        let reach = ForwardReach::new(&graph(
            r#"
name: t
start: fork
nodes:
  fork:
    type: script
    script: s.sh
    next: [a, b]
  a:
    type: script
    script: s.sh
    next: join
  b:
    type: script
    script: s.sh
    next: side
  side:
    type: end
    output: side
  join:
    type: end
    output: x
"#,
        ));
        let (runnable, held) = reach.hold_back(set(&["b", "join"]));
        assert_eq!(runnable, set(&["b", "join"]));
        assert!(held.is_empty());
    }
}
