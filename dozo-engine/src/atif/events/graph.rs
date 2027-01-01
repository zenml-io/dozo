//! Predecessor links for one trajectory. Only execution events participate
//! in a branch. Metadata patches always describe the trunk.

use std::collections::{HashMap, HashSet};

use atif_json::{Value, json};

use super::turns::{Turns, ids};
use super::{Budget, Result, array, invalid, string};

type Link = Option<usize>;

#[derive(Default)]
struct Graph<'a> {
    nodes: Vec<(&'a Value, Link)>,
    head: Link,
    named: HashMap<&'a str, Link>,
    displaced: Vec<(usize, Option<&'a str>)>,
    declarations: HashMap<&'a str, usize>,
}

pub(super) struct Path {
    pub id: String,
    pub lineage: Value,
    pub steps: Vec<Value>,
    pub prefix: usize,
}

// A small stream with many jumps can otherwise expand a long, shared
// prefix quadratically. Bound replay work as well as serialized output.
const MAX_WALK: usize = 4_000_000;

fn charge(budget: &mut usize) -> Result<()> {
    *budget = budget
        .checked_sub(1)
        .ok_or_else(|| invalid("branch replay exceeds work limit"))?;
    Ok(())
}

impl<'a> Graph<'a> {
    fn contains(&self, mut tip: Link, node: usize, work: &mut usize) -> Result<bool> {
        while let Some(i) = tip {
            charge(work)?;
            if i <= node {
                return Ok(i == node);
            }
            tip = self.nodes[i].1;
        }
        Ok(false)
    }

    fn push(&mut self, event: &'a Value, work: &mut usize) -> Result<()> {
        let id = string(&event["event_id"])?;
        let branch = &event["branch"];
        if !branch.is_null() && event["action"].is_null() {
            let target = match branch["after_event_id"].as_str() {
                Some(name) => self.named.get(name).copied(),
                None => Some(None),
            };
            // Unknown branch targets fall back to linear chaining.
            if let Some(target) = target {
                if let Some(old) = self.head
                    && target != self.head
                {
                    self.displaced.push((old, branch["reason"].as_str()));
                }
                self.head = target;
            }
            if event["step"].is_null() {
                self.named.insert(id, self.head);
                return Ok(());
            }
        }
        let index = self.nodes.len();
        if !event["action"].is_null() {
            let action = string(&event["action"]["action_id"])?;
            let declared = *self.declarations.entry(action).or_insert(index);
            // An observation from a cancelled turn must never enter the
            // replacement turn merely because it arrived after the rewind.
            if declared != index
                && !self.displaced.is_empty()
                && !self.contains(self.head, declared, work)?
            {
                for (j, &(tip, _)) in self.displaced.iter().enumerate().rev() {
                    if self.contains(Some(tip), declared, work)? {
                        self.nodes.push((event, Some(tip)));
                        self.displaced[j].0 = index;
                        self.named.insert(id, Some(index));
                        return Ok(());
                    }
                }
            }
        }
        for action in array(&event["step"]["actions"])? {
            self.declarations
                .entry(string(&action["action_id"])?)
                .or_insert(index);
        }
        self.nodes.push((event, self.head));
        self.head = Some(index);
        self.named.insert(id, self.head);
        Ok(())
    }

    fn paths(
        &self,
        id: &str,
        taken: &mut HashSet<String>,
        work: &mut usize,
        bytes: &mut Budget,
    ) -> Result<Vec<Path>> {
        let mut paths: Vec<Path> = Vec::new();
        let mut owner = vec![None; self.nodes.len()];
        let tips = std::iter::once((self.head, None))
            .chain(self.displaced.iter().map(|&(i, reason)| (Some(i), reason)));
        for (mut tip, reason) in tips {
            if tip.is_some_and(|i| owner[i].is_some()) {
                continue;
            }
            let mut chain = Vec::new();
            let mut fork = None;
            while let Some(i) = tip {
                charge(work)?;
                if owner[i].is_some() && fork.is_none() {
                    fork = Some(i);
                }
                owner[i].get_or_insert(paths.len());
                chain.push(self.nodes[i].0);
                tip = self.nodes[i].1;
            }
            chain.reverse();
            if !paths.is_empty() {
                bytes.charge(&chain)?;
            }
            let mut steps = Turns::fold(&chain)?;
            if paths.is_empty() {
                paths.push(Path {
                    id: id.into(),
                    lineage: json!({}),
                    steps,
                    prefix: 0,
                });
                continue;
            }
            let parent = &paths[fork.and_then(|i| owner[i]).unwrap_or(0)];
            let prefix = steps
                .iter()
                .zip(&parent.steps)
                .take_while(|(a, b)| a == b)
                .count();
            let retry = steps.len() == prefix + 1 && steps[prefix]["source"] == "agent";
            let reason = reason.unwrap_or(if retry { "retry" } else { "rewind" });
            let mut k = paths.len();
            let child = loop {
                charge(work)?;
                let name = format!("{id}#{reason}-{k}");
                if name.len() > 4096 {
                    return Err(invalid("generated branch id exceeds 4096 bytes"));
                }
                if taken.insert(name.clone()) {
                    break name;
                }
                k += 1;
            };
            let mut lineage = json!({"parent_trajectory_id": parent.id, "parent_reason": reason});
            if let Some(fork) = fork {
                let event_id = string(&self.nodes[fork].0["event_id"])?;
                lineage["parent_event_id"] = json!(event_id);
                if let Some(i) = parent
                    .steps
                    .iter()
                    .position(|s| ids(s).any(|e| e == event_id))
                {
                    lineage["parent_step_id"] = json!(i + 1);
                }
                lineage["parent_steps_excluded"] = json!(true);
                // Delta mode still serializes a shared step that changed
                // after the fork. Its pre-fork usage is not a second call.
                for step in steps.iter_mut().skip(prefix) {
                    let first = string(&step["event_ids"][0])?;
                    if self
                        .named
                        .get(first)
                        .copied()
                        .flatten()
                        .is_some_and(|i| i <= fork)
                    {
                        step["original_trajectory_id"] = json!(parent.id);
                        step["original_trajectory_reason"] = json!(reason);
                    }
                }
            }
            paths.push(Path {
                id: child,
                lineage,
                steps,
                prefix,
            });
        }
        Ok(paths)
    }
}

pub(super) fn histories(
    id: &str,
    events: &[&Value],
    taken: &mut HashSet<String>,
    bytes: &mut Budget,
) -> Result<Vec<Path>> {
    let mut work = MAX_WALK;
    let mut graph = Graph::default();
    for &event in events {
        if event["trajectory"].is_null() {
            graph.push(event, &mut work)?;
        }
    }
    graph.paths(id, taken, &mut work, bytes)
}
