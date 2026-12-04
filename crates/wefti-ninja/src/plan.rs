// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use wefti_host::Host;

use crate::dirty::{Inputs, Logs, Scan, discover};
use crate::graph::{EdgeId, Manifest, NodeId};
use crate::{NinjaError, invalid};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Done {
    Success,
    Failed,
}

pub(crate) struct Task {
    pub(crate) remaining: usize,
    pub(crate) dependents: Vec<EdgeId>,
    pub(crate) blocked: bool,
    pub(crate) inputs: Inputs,
    pub(crate) deps: Vec<EdgeId>,
    pub(crate) predecessors: Vec<EdgeId>,
    pub(crate) dyndep: Option<NodeId>,
}

#[derive(Default)]
pub(crate) struct Plan {
    pub(crate) tasks: BTreeMap<EdgeId, Task>,
    pub(crate) ready: VecDeque<EdgeId>,
    pub(crate) ordered: Vec<EdgeId>,
    pub(crate) validations: Vec<NodeId>,
}

struct Frame {
    id: EdgeId,
    next: usize,
}

impl Plan {
    pub(crate) fn create(
        host: &dyn Host,
        graph: &Manifest,
        roots: &[NodeId],
        logs: &Logs,
        scan: &mut Scan,
        done: &HashMap<EdgeId, Done>,
        loaded: &HashSet<NodeId>,
    ) -> Result<Self, NinjaError> {
        let mut plan = Self::default();
        let mut roots = VecDeque::from(roots.to_vec());
        let mut visits = HashSet::new();
        let mut discovered_size = 0usize;
        while let Some(node) = roots.pop_front() {
            let Some(id) = graph.producer(node) else {
                let path = graph.path(node);
                if scan.time(host, graph, path)?.is_none() {
                    return Err(invalid(format!(
                        "'{path}' is missing and no rule can build it"
                    )));
                }
                continue;
            };
            if done.contains_key(&id) || plan.tasks.contains_key(&id) {
                continue;
            }
            let mut stack = Vec::new();
            let mut push = |plan: &mut Plan,
                            stack: &mut Vec<Frame>,
                            roots: &mut VecDeque<NodeId>,
                            id: EdgeId| {
                let edge = graph
                    .edges
                    .get(id)
                    .ok_or_else(|| invalid("Unknown scheduled edge"))?;
                roots.extend(&edge.validations);
                plan.validations.extend(&edge.validations);
                let dyndep = edge.dyndep.filter(|node| !loaded.contains(node));
                let mut deps = Vec::new();
                let mut inputs = Inputs {
                    discovered: Vec::new(),
                    incomplete: false,
                };
                if let Some(file) = dyndep {
                    deps.extend(graph.producer(file));
                } else {
                    if edge.rule.is_some() {
                        inputs = discover(host, graph, edge, logs, scan)?;
                        for input in &inputs.discovered {
                            discovered_size = discovered_size
                                .saturating_add(input.len() + std::mem::size_of::<String>());
                        }
                        if discovered_size > 64 * 1024 * 1024 {
                            return Err(invalid(
                                "Discovered Ninja dependencies exceed the size limit",
                            ));
                        }
                    }
                    deps.extend(
                        edge.inputs()
                            .chain(edge.order_only.iter().copied())
                            .filter_map(|node| graph.producer(node)),
                    );
                    deps.extend(inputs.discovered.iter().filter_map(|path| {
                        graph.lookup(path).and_then(|node| graph.producer(node))
                    }));
                }
                deps.sort_unstable();
                deps.dedup();
                let blocked = deps.iter().any(|dep| done.get(dep) == Some(&Done::Failed));
                let predecessors = deps.clone();
                deps.retain(|dep| !done.contains_key(dep));
                plan.tasks.insert(
                    id,
                    Task {
                        remaining: deps.len(),
                        deps,
                        predecessors,
                        blocked,
                        inputs,
                        dyndep,
                        dependents: Vec::new(),
                    },
                );
                stack.push(Frame { id, next: 0 });
                Ok::<(), NinjaError>(())
            };
            push(&mut plan, &mut stack, &mut roots, id)?;
            visits.insert(id);
            while let Some(frame) = stack.last_mut() {
                let task = plan
                    .tasks
                    .get(&frame.id)
                    .ok_or_else(|| invalid("Unknown scheduled task"))?;
                if let Some(&dep) = task.deps.get(frame.next) {
                    frame.next += 1;
                    if visits.contains(&dep) {
                        let from = graph
                            .edges
                            .get(frame.id)
                            .and_then(|edge| edge.outputs().next())
                            .map_or("", |id| graph.path(id));
                        let to = graph
                            .edges
                            .get(dep)
                            .and_then(|edge| edge.outputs().next())
                            .map_or("", |id| graph.path(id));
                        return Err(invalid(format!("Dependency cycle from '{from}' to '{to}'")));
                    }
                    if let Some(dependency) = plan.tasks.get_mut(&dep) {
                        dependency.dependents.push(frame.id);
                    } else {
                        let parent = frame.id;
                        push(&mut plan, &mut stack, &mut roots, dep)?;
                        visits.insert(dep);
                        if let Some(dependency) = plan.tasks.get_mut(&dep) {
                            dependency.dependents.push(parent);
                        }
                    }
                } else {
                    let id = frame.id;
                    if task.remaining == 0 {
                        plan.ready.push_back(id);
                    }
                    visits.remove(&id);
                    plan.ordered.push(id);
                    stack.pop();
                }
            }
        }
        Ok(plan)
    }

    pub(crate) fn finish(&mut self, id: EdgeId, result: Done) {
        let dependents = self
            .tasks
            .get_mut(&id)
            .map(|task| std::mem::take(&mut task.dependents))
            .unwrap_or_default();
        for dependent in dependents {
            if let Some(task) = self.tasks.get_mut(&dependent) {
                task.blocked |= result == Done::Failed;
                task.remaining -= 1;
                if task.remaining == 0 {
                    self.ready.push_back(dependent);
                }
            }
        }
    }
}
