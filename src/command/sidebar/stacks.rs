//! The agents of one stack stand together under a header.
//!
//! The daemon seats the agents and orders them; clients build the header rows
//! from the same seats.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::agent_display::{extract_project_name, extract_worktree_name};
use crate::config::SidebarGroupBy;
use crate::multiplexer::AgentPane;
use crate::stack::sidebar::Index;

use super::app::SidebarRow;

/// Indent of the rows under a stack's header, which puts their icons below the
/// header's label.
pub(super) const INDENT: &str = "   ";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Seat {
    stack: String,
    title: String,
    member: String,
    rank: usize,
    /// The project the whole stack is grouped under.
    project: String,
}

/// The seats of the agents that work in a stack, by pane id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Stacks(HashMap<String, Seat>);

impl Stacks {
    pub(super) fn seat(agents: &[AgentPane], index: &mut Index) -> Self {
        index.refresh();
        let mut first: HashMap<String, (usize, String)> = HashMap::new();
        let mut seats = HashMap::new();
        for agent in agents.iter().filter(|agent| agent.remote.is_none()) {
            let Some(seat) = index.seat(&agent.path) else {
                continue;
            };
            let project = extract_project_name(&agent.path);
            first
                .entry(seat.stack.clone())
                .and_modify(|first| *first = (seat.rank, project.clone()).min(first.clone()))
                .or_insert((seat.rank, project));
            seats.insert(agent.pane_id.clone(), seat);
        }
        Self(
            seats
                .into_iter()
                .map(|(pane, seat)| {
                    let project = first[&seat.stack].1.clone();
                    let seat = Seat {
                        stack: seat.stack,
                        title: seat.title,
                        member: seat.member,
                        rank: seat.rank,
                        project,
                    };
                    (pane, seat)
                })
                .collect(),
        )
    }

    fn of(&self, agent: &AgentPane) -> Option<&Seat> {
        self.0
            .get(&agent.pane_id)
            .filter(|_| agent.remote.is_none())
    }

    /// The group of an agent: that of its stack when grouped by project.
    pub fn group_label(&self, agent: &AgentPane, group_by: SidebarGroupBy) -> String {
        match (self.of(agent), group_by) {
            (Some(seat), SidebarGroupBy::Project) if !seat.project.trim().is_empty() => {
                seat.project.clone()
            }
            _ => super::snapshot::group_label(agent, group_by),
        }
    }

    /// The stack of an agent and the group it is in. Agents that share both
    /// stand together.
    fn key(&self, agent: &AgentPane, group_by: Option<SidebarGroupBy>) -> Option<(&str, String)> {
        let seat = self.of(agent)?;
        let group = group_by.map(|mode| self.group_label(agent, mode));
        Some((&seat.stack, group.unwrap_or_default()))
    }

    /// Which of the stale agents go to their group's stale tail, as pane ids.
    /// Those of a stack wait for the last of them.
    pub fn folded(
        &self,
        agents: &[AgentPane],
        group_by: Option<SidebarGroupBy>,
        is_stale: impl Fn(&AgentPane) -> bool,
    ) -> HashSet<String> {
        let live: HashSet<_> = agents
            .iter()
            .filter(|agent| !is_stale(agent))
            .filter_map(|agent| self.key(agent, group_by))
            .collect();
        agents
            .iter()
            .filter(|agent| {
                is_stale(agent)
                    && self
                        .key(agent, group_by)
                        .is_none_or(|key| !live.contains(&key))
            })
            .map(|agent| agent.pane_id.clone())
            .collect()
    }

    /// Bring the agents of each stack together at the topmost of them.
    pub(super) fn gather(&self, agents: &mut [AgentPane], group_by: Option<SidebarGroupBy>) {
        if self.0.is_empty() {
            return;
        }
        let mut firsts = HashMap::new();
        let mut keyed: Vec<_> = agents
            .iter()
            .enumerate()
            .map(|(idx, agent)| {
                let place = match self.key(agent, group_by) {
                    Some(key) => *firsts.entry(key).or_insert(idx),
                    None => idx,
                };
                let rank = self.of(agent).map_or(0, |seat| seat.rank);
                (place, rank, idx)
            })
            .collect();
        keyed.sort_unstable();
        let sorted: Vec<AgentPane> = keyed
            .into_iter()
            .map(|(_, _, idx)| agents[idx].clone())
            .collect();
        agents.clone_from_slice(&sorted);
    }

    /// Rows of a run of agents, with a header above each stack that has more
    /// than one member in it.
    pub(super) fn rows(
        &self,
        agents: &[AgentPane],
        run: impl IntoIterator<Item = usize>,
        window_prefix: &str,
    ) -> Vec<SidebarRow> {
        let run: Vec<usize> = run.into_iter().collect();
        let stack = |idx: &usize| self.of(&agents[*idx]).map(|seat| seat.stack.as_str());
        let mut rows = Vec::with_capacity(run.len());
        for mates in run.chunk_by(|a, b| stack(a).is_some() && stack(a) == stack(b)) {
            if let Some(label) = self.header(agents, mates, window_prefix) {
                rows.push(SidebarRow::Stack {
                    label,
                    agents: mates.to_vec(),
                });
            }
            rows.extend(mates.iter().copied().map(SidebarRow::Agent));
        }
        rows
    }

    /// Label of the header above `mates`: the main worktree's window name.
    fn header(&self, agents: &[AgentPane], mates: &[usize], prefix: &str) -> Option<String> {
        let seated = |idx: &usize| Some((&agents[*idx], self.of(&agents[*idx])?));
        let (top, seat) = seated(mates.first()?)?;
        if mates
            .iter()
            .filter_map(seated)
            .all(|(_, other)| other.rank == seat.rank)
        {
            return None;
        }
        Some(if seat.rank == 0 {
            extract_worktree_name(&top.session, &top.window_name, prefix, &top.path).0
        } else {
            seat.title.clone()
        })
    }

    /// What a row under a stack's header calls its agent.
    pub(super) fn member(&self, agent: &AgentPane) -> Option<&str> {
        Some(self.of(agent)?.member.as_str())
    }

    #[cfg(test)]
    pub(super) fn of_panes(seats: &[(&str, &str, &str, usize, &str)]) -> Self {
        Self(
            seats
                .iter()
                .map(|(pane, stack, member, rank, project)| {
                    let seat = Seat {
                        stack: stack.to_string(),
                        title: stack.to_string(),
                        member: member.to_string(),
                        rank: *rank,
                        project: project.to_string(),
                    };
                    (pane.to_string(), seat)
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// An agent of the repository `project` in the window `wm-<name>`.
    fn agent(pane: &str, project: &str, session: &str, name: &str) -> AgentPane {
        serde_json::from_value(serde_json::json!({
            "session": session,
            "window_name": format!("wm-{name}"),
            "pane_id": pane,
            "path": PathBuf::from(format!("/tmp/{project}__worktrees/{name}")),
            "pane_title": null,
            "status": null,
            "status_ts": null,
        }))
        .unwrap()
    }

    /// The stack `x` of a cms and a portal, and an agent outside it.
    fn agents() -> Vec<AgentPane> {
        vec![
            agent("%1", "portal", "s", "x-portal"),
            agent("%2", "shop", "s", "lone"),
            agent("%3", "shop", "s", "x"),
        ]
    }

    fn stacks() -> Stacks {
        Stacks::of_panes(&[
            ("%1", "x", "portal", 1, "shop"),
            ("%3", "x", "cms", 0, "shop"),
        ])
    }

    fn panes(agents: &[AgentPane]) -> Vec<&str> {
        agents.iter().map(|agent| agent.pane_id.as_str()).collect()
    }

    #[test]
    fn a_stack_gathers_at_its_topmost_agent_with_the_main_one_first() {
        let mut agents = agents();
        stacks().gather(&mut agents, None);
        assert_eq!(panes(&agents), ["%3", "%1", "%2"]);
    }

    #[test]
    fn a_stack_of_two_sessions_gathers_in_each() {
        let mut agents = agents();
        agents[2].session = "other".to_string();
        stacks().gather(&mut agents, Some(SidebarGroupBy::Session));
        assert_eq!(panes(&agents), ["%1", "%2", "%3"]);
    }

    #[test]
    fn a_stack_is_grouped_under_one_project_but_stays_in_its_sessions() {
        let agents = agents();
        let label = |mode| stacks().group_label(&agents[0], mode);
        assert_eq!(label(SidebarGroupBy::Project), "shop");
        assert_eq!(label(SidebarGroupBy::Session), "s");
    }

    #[test]
    fn a_stale_agent_waits_for_the_rest_of_its_stack() {
        let agents = agents();
        let folded = |stale: &[&str]| {
            let mut folded: Vec<String> = stacks()
                .folded(&agents, None, |agent| {
                    stale.contains(&agent.pane_id.as_str())
                })
                .into_iter()
                .collect();
            folded.sort();
            folded
        };
        assert_eq!(folded(&["%1", "%2"]), ["%2"]);
        assert_eq!(folded(&["%1", "%3"]), ["%1", "%3"]);
    }

    #[test]
    fn a_header_stands_above_the_members_and_takes_the_main_window_name() {
        let mut agents = agents();
        agents[2].window_name = "wm-renamed".to_string();
        stacks().gather(&mut agents, None);
        assert_eq!(
            stacks().rows(&agents, 0..3, "wm-"),
            [
                SidebarRow::Stack {
                    label: "renamed".to_string(),
                    agents: vec![0, 1],
                },
                SidebarRow::Agent(0),
                SidebarRow::Agent(1),
                SidebarRow::Agent(2),
            ]
        );
    }

    #[test]
    fn a_single_member_has_no_header() {
        let mut agents = agents();
        agents.truncate(2);
        // A second agent of the same member makes no second member.
        let mut second = agents[0].clone();
        second.pane_id = "%4".to_string();
        agents.insert(1, second);
        let mut stacks = stacks();
        let seat = stacks.0["%1"].clone();
        stacks.0.insert("%4".to_string(), seat);
        assert_eq!(
            stacks.rows(&agents, 0..3, "wm-"),
            [
                SidebarRow::Agent(0),
                SidebarRow::Agent(1),
                SidebarRow::Agent(2),
            ]
        );
    }

    #[test]
    fn neighboring_stacks_have_a_header_each() {
        let agents = vec![
            agent("%1", "shop", "s", "x"),
            agent("%2", "portal", "s", "x-portal"),
            agent("%3", "portal", "s", "y-portal"),
            agent("%4", "ui", "s", "y-ui"),
        ];
        let stacks = Stacks::of_panes(&[
            ("%1", "x", "cms", 0, "shop"),
            ("%2", "x", "portal", 1, "shop"),
            // The main worktree of this one has no agent.
            ("%3", "y", "portal", 1, "portal"),
            ("%4", "y", "ui", 2, "portal"),
        ]);
        let labels: Vec<String> = stacks
            .rows(&agents, 0..4, "wm-")
            .into_iter()
            .filter_map(|row| match row {
                SidebarRow::Stack { label, .. } => Some(label),
                _ => None,
            })
            .collect();
        assert_eq!(labels, ["x", "y"]);
    }

    /// The pane id of a remote agent is its own server's.
    #[test]
    fn a_remote_agent_is_in_no_stack() {
        let mut agent = agent("%3", "shop", "s", "x");
        assert!(stacks().of(&agent).is_some());
        agent.remote = serde_json::from_value(serde_json::json!({
            "remote": "box",
            "ws_id": "ws",
            "ex_id": "ex",
            "pane": 0,
        }))
        .unwrap();
        assert!(agent.remote.is_some());
        assert!(stacks().of(&agent).is_none());
    }
}
