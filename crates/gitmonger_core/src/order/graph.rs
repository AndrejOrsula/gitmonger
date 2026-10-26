use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::limits::{MAX_ORDER_GRAPH_EDGES, MAX_ORDER_GRAPH_NODES};

const NO_COMPONENT: usize = usize::MAX;

struct Adjacency {
    forward: Vec<Vec<usize>>,
    reverse: Vec<Vec<usize>>,
}

struct Components {
    component_of: Vec<usize>,
    members: Vec<usize>,
    starts: Vec<usize>,
}

struct ComponentMetadata {
    minimum: Vec<usize>,
    self_loops: Vec<bool>,
}

struct Condensation {
    outgoing: Vec<Vec<usize>>,
    incoming: Vec<usize>,
}

struct DfsFrame {
    node: usize,
    next_neighbor: usize,
}

/// A stable ordering of graph nodes and the strongly connected components that
/// make the ordering cyclic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Sorted {
    pub order: Vec<usize>,
    pub cycles: Vec<Vec<usize>>,
}

/// Sort prerequisite-to-consumer edges by a stable topological order.
///
/// Cyclic nodes are kept together in their strongly connected component. The
/// input node index is the tie-breaker for independent components, and is also
/// the order used inside a component and in each reported cycle.
pub(super) fn sort(nodes: usize, edges: &[(usize, usize)]) -> Result<Sorted, String> {
    validate_size(nodes, edges.len())?;
    validate_edges(nodes, edges)?;
    let adjacency = build_adjacency(nodes, edges)?;
    let finish = finishing_order(&adjacency.forward, nodes)?;
    let mut components = components(&adjacency.reverse, &finish, nodes)?;
    let metadata = component_metadata(&mut components, edges)?;
    let mut condensation =
        build_condensation(edges, &components.component_of, components.starts.len())?;
    let component_order = stable_component_order(
        &condensation.outgoing,
        &mut condensation.incoming,
        &metadata.minimum,
        components.starts.len(),
    )?;
    assemble_sorted(nodes, &components, &metadata.self_loops, &component_order)
}

fn build_adjacency(nodes: usize, edges: &[(usize, usize)]) -> Result<Adjacency, String> {
    let mut outgoing_counts = vec_with_value(nodes, 0_usize, "outgoing degree")?;
    let mut incoming_counts = vec_with_value(nodes, 0_usize, "incoming degree")?;
    for &(from, to) in edges {
        let Some(outgoing) = outgoing_counts.get_mut(from) else {
            return Err(internal_error("validated source node is missing"));
        };
        *outgoing = outgoing
            .checked_add(1)
            .ok_or_else(|| internal_error("outgoing degree overflow"))?;
        let Some(incoming) = incoming_counts.get_mut(to) else {
            return Err(internal_error("validated target node is missing"));
        };
        *incoming = incoming
            .checked_add(1)
            .ok_or_else(|| internal_error("incoming degree overflow"))?;
    }
    let mut forward = empty_adjacency(nodes, "forward adjacency")?;
    let mut reverse = empty_adjacency(nodes, "reverse adjacency")?;
    reserve_adjacency(&mut forward, &outgoing_counts, "forward adjacency")?;
    reserve_adjacency(&mut reverse, &incoming_counts, "reverse adjacency")?;
    for &(from, to) in edges {
        let Some(neighbors) = forward.get_mut(from) else {
            return Err(internal_error("validated source node is missing"));
        };
        neighbors.push(to);
        let Some(predecessors) = reverse.get_mut(to) else {
            return Err(internal_error("validated target node is missing"));
        };
        predecessors.push(from);
    }
    Ok(Adjacency { forward, reverse })
}

fn component_metadata(
    components: &mut Components,
    edges: &[(usize, usize)],
) -> Result<ComponentMetadata, String> {
    let component_count = components.starts.len();
    for component in 0..component_count {
        let (start, end) = component_bounds(&components.members, &components.starts, component)?;
        let Some(component_members) = components.members.get_mut(start..end) else {
            return Err(internal_error("component member range is missing"));
        };
        component_members.sort_unstable();
    }

    let mut minimum = Vec::new();
    reserve_exact(&mut minimum, component_count, "component minimums")?;
    for component in 0..component_count {
        let (start, end) = component_bounds(&components.members, &components.starts, component)?;
        let Some(first) = components
            .members
            .get(start..end)
            .and_then(|slice| slice.first())
        else {
            return Err(internal_error("component has no members"));
        };
        minimum.push(*first);
    }

    let mut self_loops = vec_with_value(component_count, false, "self-loop markers")?;
    for &(from, to) in edges {
        if from != to {
            continue;
        }
        let Some(&component) = components.component_of.get(from) else {
            return Err(internal_error("validated source has no component"));
        };
        let Some(marker) = self_loops.get_mut(component) else {
            return Err(internal_error("self-loop component is missing"));
        };
        *marker = true;
    }
    Ok(ComponentMetadata {
        minimum,
        self_loops,
    })
}

fn build_condensation(
    edges: &[(usize, usize)],
    component_of: &[usize],
    component_count: usize,
) -> Result<Condensation, String> {
    let mut outgoing_counts =
        vec_with_value(component_count, 0_usize, "condensation outgoing degree")?;
    let mut incoming = vec_with_value(component_count, 0_usize, "condensation incoming degree")?;
    for &(from, to) in edges {
        let Some(&from_component) = component_of.get(from) else {
            return Err(internal_error("validated source has no component"));
        };
        let Some(&to_component) = component_of.get(to) else {
            return Err(internal_error("validated target has no component"));
        };
        if from_component == to_component {
            continue;
        }
        let Some(outgoing) = outgoing_counts.get_mut(from_component) else {
            return Err(internal_error("condensation source is missing"));
        };
        *outgoing = outgoing
            .checked_add(1)
            .ok_or_else(|| internal_error("condensation outgoing degree overflow"))?;
        let Some(degree) = incoming.get_mut(to_component) else {
            return Err(internal_error("condensation target is missing"));
        };
        *degree = degree
            .checked_add(1)
            .ok_or_else(|| internal_error("condensation incoming degree overflow"))?;
    }

    let mut outgoing = empty_adjacency(component_count, "condensation graph")?;
    reserve_adjacency(&mut outgoing, &outgoing_counts, "condensation graph")?;
    for &(from, to) in edges {
        let Some(&from_component) = component_of.get(from) else {
            return Err(internal_error("validated source has no component"));
        };
        let Some(&to_component) = component_of.get(to) else {
            return Err(internal_error("validated target has no component"));
        };
        if from_component == to_component {
            continue;
        }
        let Some(neighbors) = outgoing.get_mut(from_component) else {
            return Err(internal_error("condensation source is missing"));
        };
        neighbors.push(to_component);
    }
    Ok(Condensation { outgoing, incoming })
}

fn assemble_sorted(
    nodes: usize,
    components: &Components,
    self_loops: &[bool],
    component_order: &[usize],
) -> Result<Sorted, String> {
    let mut order = Vec::new();
    reserve_exact(&mut order, nodes, "sorted order")?;
    let mut cycles = Vec::new();
    reserve_exact(&mut cycles, components.starts.len(), "cycle list")?;
    for &component in component_order {
        let (start, end) = component_bounds(&components.members, &components.starts, component)?;
        let Some(component_members) = components.members.get(start..end) else {
            return Err(internal_error("component member range is missing"));
        };
        order.extend_from_slice(component_members);
        let Some(&has_self_loop) = self_loops.get(component) else {
            return Err(internal_error("self-loop component is missing"));
        };
        if component_members.len() > 1 || has_self_loop {
            let mut cycle = Vec::new();
            reserve_exact(&mut cycle, component_members.len(), "cycle members")?;
            cycle.extend_from_slice(component_members);
            cycles.push(cycle);
        }
    }
    if order.len() != nodes {
        return Err(internal_error("sorted order does not cover every node"));
    }
    Ok(Sorted { order, cycles })
}

fn validate_size(nodes: usize, edge_count: usize) -> Result<(), String> {
    if nodes > MAX_ORDER_GRAPH_NODES {
        return Err(format!(
            "graph has {nodes} nodes; maximum supported is {MAX_ORDER_GRAPH_NODES}"
        ));
    }
    if edge_count > MAX_ORDER_GRAPH_EDGES {
        return Err(format!(
            "graph has {edge_count} edges; maximum supported is {MAX_ORDER_GRAPH_EDGES}"
        ));
    }
    Ok(())
}

fn validate_edges(nodes: usize, edges: &[(usize, usize)]) -> Result<(), String> {
    for (index, &(from, to)) in edges.iter().enumerate() {
        if from >= nodes || to >= nodes {
            return Err(format!(
                "edge {index} ({from}, {to}) references a node outside 0..{nodes}"
            ));
        }
    }
    Ok(())
}

fn vec_with_value<T: Clone>(len: usize, value: T, label: &str) -> Result<Vec<T>, String> {
    let mut values = Vec::new();
    reserve_exact(&mut values, len, label)?;
    values.resize(len, value);
    Ok(values)
}

fn reserve_exact<T>(values: &mut Vec<T>, additional: usize, label: &str) -> Result<(), String> {
    values
        .try_reserve_exact(additional)
        .map_err(|error| format!("{label} allocation failed: {error}"))
}

fn empty_adjacency(nodes: usize, label: &str) -> Result<Vec<Vec<usize>>, String> {
    let mut adjacency = Vec::new();
    reserve_exact(&mut adjacency, nodes, label)?;
    for _ in 0..nodes {
        adjacency.push(Vec::new());
    }
    Ok(adjacency)
}

fn reserve_adjacency(
    adjacency: &mut [Vec<usize>],
    counts: &[usize],
    label: &str,
) -> Result<(), String> {
    if adjacency.len() != counts.len() {
        return Err(internal_error("adjacency and degree lengths differ"));
    }
    for (neighbors, &count) in adjacency.iter_mut().zip(counts) {
        reserve_exact(neighbors, count, label)?;
    }
    Ok(())
}

fn finishing_order(adjacency: &[Vec<usize>], nodes: usize) -> Result<Vec<usize>, String> {
    let mut visited = vec_with_value(nodes, false, "visited markers")?;
    let mut finish = Vec::new();
    reserve_exact(&mut finish, nodes, "finishing order")?;
    let mut stack = Vec::new();
    reserve_exact(&mut stack, nodes, "DFS stack")?;

    for start in 0..nodes {
        let Some(seen) = visited.get_mut(start) else {
            return Err(internal_error("DFS start node is missing"));
        };
        if *seen {
            continue;
        }
        *seen = true;
        stack.push(DfsFrame {
            node: start,
            next_neighbor: 0,
        });
        while !stack.is_empty() {
            let next = match stack.last_mut() {
                Some(frame) => {
                    let Some(neighbors) = adjacency.get(frame.node) else {
                        return Err(internal_error("DFS node is missing"));
                    };
                    let neighbor = neighbors.get(frame.next_neighbor).copied();
                    if neighbor.is_some() {
                        frame.next_neighbor += 1;
                    }
                    neighbor
                }
                None => return Err(internal_error("DFS stack unexpectedly empty")),
            };
            if let Some(neighbor) = next {
                let Some(seen) = visited.get_mut(neighbor) else {
                    return Err(internal_error("DFS neighbor is missing"));
                };
                if !*seen {
                    *seen = true;
                    stack.push(DfsFrame {
                        node: neighbor,
                        next_neighbor: 0,
                    });
                }
            } else if let Some(frame) = stack.pop() {
                finish.push(frame.node);
            } else {
                return Err(internal_error("DFS stack unexpectedly empty"));
            }
        }
    }
    Ok(finish)
}

fn components(
    reverse: &[Vec<usize>],
    finish: &[usize],
    nodes: usize,
) -> Result<Components, String> {
    let mut component_of = vec_with_value(nodes, NO_COMPONENT, "component markers")?;
    let mut members = Vec::new();
    reserve_exact(&mut members, nodes, "component members")?;
    let mut starts = Vec::new();
    reserve_exact(&mut starts, nodes, "component starts")?;
    let mut stack = Vec::new();
    reserve_exact(&mut stack, nodes, "component DFS stack")?;

    for &root in finish.iter().rev() {
        let Some(&marker) = component_of.get(root) else {
            return Err(internal_error("component root is missing"));
        };
        if marker != NO_COMPONENT {
            continue;
        }
        let component = starts.len();
        starts.push(members.len());
        let Some(root_marker) = component_of.get_mut(root) else {
            return Err(internal_error("component root is missing"));
        };
        *root_marker = component;
        stack.push(root);
        while let Some(node) = stack.pop() {
            members.push(node);
            let Some(predecessors) = reverse.get(node) else {
                return Err(internal_error("component node is missing"));
            };
            for &neighbor in predecessors {
                let Some(marker) = component_of.get_mut(neighbor) else {
                    return Err(internal_error("component neighbor is missing"));
                };
                if *marker == NO_COMPONENT {
                    *marker = component;
                    stack.push(neighbor);
                }
            }
        }
    }
    Ok(Components {
        component_of,
        members,
        starts,
    })
}

fn component_bounds(
    members: &[usize],
    starts: &[usize],
    component: usize,
) -> Result<(usize, usize), String> {
    let Some(&start) = starts.get(component) else {
        return Err(internal_error("component start is missing"));
    };
    let end = starts
        .get(component.saturating_add(1))
        .copied()
        .unwrap_or(members.len());
    if start > end || end > members.len() {
        return Err(internal_error("component member bounds are invalid"));
    }
    Ok((start, end))
}

fn stable_component_order(
    condensation: &[Vec<usize>],
    incoming: &mut [usize],
    minimum: &[usize],
    component_count: usize,
) -> Result<Vec<usize>, String> {
    if condensation.len() != component_count
        || incoming.len() != component_count
        || minimum.len() != component_count
    {
        return Err(internal_error("condensation lengths differ"));
    }
    let mut ready = BinaryHeap::new();
    ready
        .try_reserve(component_count)
        .map_err(|error| format!("ready queue allocation failed: {error}"))?;
    for component in 0..component_count {
        let Some(&degree) = incoming.get(component) else {
            return Err(internal_error("condensation degree is missing"));
        };
        if degree == 0 {
            let Some(&minimum_node) = minimum.get(component) else {
                return Err(internal_error("component minimum is missing"));
            };
            ready.push(Reverse((minimum_node, component)));
        }
    }

    let mut order = Vec::new();
    reserve_exact(&mut order, component_count, "component order")?;
    while let Some(Reverse((_, component))) = ready.pop() {
        order.push(component);
        let Some(neighbors) = condensation.get(component) else {
            return Err(internal_error("condensation source is missing"));
        };
        for &neighbor in neighbors {
            let Some(degree) = incoming.get_mut(neighbor) else {
                return Err(internal_error("condensation target is missing"));
            };
            if *degree == 0 {
                return Err(internal_error("condensation degree underflow"));
            }
            *degree -= 1;
            if *degree == 0 {
                let Some(&minimum_node) = minimum.get(neighbor) else {
                    return Err(internal_error("component minimum is missing"));
                };
                ready.push(Reverse((minimum_node, neighbor)));
            }
        }
    }
    if order.len() != component_count {
        return Err(internal_error(
            "condensation graph contains an unprocessed component",
        ));
    }
    Ok(order)
}

fn internal_error(message: &str) -> String {
    format!("graph ordering invariant failed: {message}")
}

#[cfg(test)]
mod tests {
    use super::sort;

    #[test]
    fn reports_cycle_and_keeps_downstream_nodes_after_it() {
        let result = sort(5, &[(0, 1), (1, 0), (1, 2), (2, 3), (4, 3)]);
        assert!(result.is_ok(), "{result:?}");
        let Ok(result) = result else { return };
        assert_eq!(result.order, vec![0, 1, 2, 4, 3]);
        assert_eq!(result.cycles, vec![vec![0, 1]]);
    }

    #[test]
    fn chooses_smallest_original_index_for_each_ready_component() {
        let first = sort(6, &[(2, 4), (1, 3), (0, 3)]);
        let second = sort(6, &[(0, 3), (2, 4), (1, 3)]);
        assert!(first.is_ok(), "{first:?}");
        assert!(second.is_ok(), "{second:?}");
        let (Ok(first), Ok(second)) = (first, second) else {
            return;
        };
        assert_eq!(first, second);
        assert_eq!(first.order, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(first.cycles, [] as [Vec<usize>; 0]);
    }

    #[test]
    fn duplicate_edges_do_not_change_order_or_create_cycles() {
        let result = sort(3, &[(0, 1), (0, 1), (1, 2), (1, 2)]);
        assert!(result.is_ok(), "{result:?}");
        let Ok(result) = result else { return };
        assert_eq!(result.order, vec![0, 1, 2]);
        assert_eq!(result.cycles, [] as [Vec<usize>; 0]);
    }

    #[test]
    fn reports_a_self_loop_as_a_single_node_cycle() {
        let result = sort(2, &[(0, 0)]);
        assert!(result.is_ok(), "{result:?}");
        let Ok(result) = result else { return };
        assert_eq!(result.order, vec![0, 1]);
        assert_eq!(result.cycles, vec![vec![0]]);
    }

    #[test]
    fn reports_invalid_edge_indices() {
        let result = sort(2, &[(0, 2)]);
        assert!(result.is_err(), "{result:?}");
        let result = sort(2, &[(2, 0)]);
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn handles_a_deep_chain_without_recursion() {
        let nodes = 20_000;
        let edges: Vec<_> = (0..nodes - 1).map(|node| (node, node + 1)).collect();
        let result = sort(nodes, &edges);
        assert!(result.is_ok(), "{result:?}");
        let Ok(result) = result else { return };
        assert_eq!(result.order.len(), nodes);
        assert_eq!(result.order, (0..nodes).collect::<Vec<_>>());
        assert_eq!(result.cycles, [] as [Vec<usize>; 0]);
    }
}
