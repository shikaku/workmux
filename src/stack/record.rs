//! What a created stack consists of.
//!
//! The members are listed in a state file, and each worktree's git metadata
//! holds the stack's id. The metadata goes with the worktree however it is
//! removed, so a member counts only while its worktree points back here.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::journal::PendingRename;
use crate::git;

pub(super) const META_KEY: &str = "stack";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackMemberRecord {
    /// The member's name in the config; the project's for the main one.
    pub name: String,
    /// Whether this is the worktree the stack was created from.
    #[serde(default)]
    pub main: bool,
    pub handle: String,
    pub branch: String,
    /// Root of the worktree.
    pub worktree: PathBuf,
    /// Directory of the member's project inside the worktree.
    pub dir: PathBuf,
    /// What the member's handle and branch add to the main worktree's (the
    /// `suffix` of its config). `None` for the main worktree, and in a record
    /// written before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredStackRecord")]
pub struct StackRecord {
    pub id: String,
    /// Name of the project the stack was created from.
    pub project: String,
    /// The branch of the main worktree.
    pub feature: String,
    /// The main worktree first, then the members in the order of the config.
    pub members: Vec<StackMemberRecord>,
    /// A rename that is not finished: `workmux rename` goes on from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename: Option<PendingRename>,
}

/// A record as stored. One written before the main member was named after
/// the project calls it `main`, and has no `main` flag. Then a config could
/// still give another member the project's name; such a record keeps `main`
/// for the main member, so that no two members share a name.
#[derive(Deserialize)]
struct StoredStackRecord {
    id: String,
    project: String,
    feature: String,
    members: Vec<StackMemberRecord>,
    #[serde(default)]
    rename: Option<PendingRename>,
}

impl From<StoredStackRecord> for StackRecord {
    fn from(stored: StoredStackRecord) -> Self {
        let mut members = stored.members;
        if !members.iter().any(|member| member.main) {
            let taken = members.iter().any(|member| member.name == stored.project);
            for member in &mut members {
                if member.name == super::MAIN_MEMBER {
                    member.main = true;
                    if !taken {
                        member.name = stored.project.clone();
                    }
                }
            }
        }
        Self {
            id: stored.id,
            project: stored.project,
            feature: stored.feature,
            members,
            rename: stored.rename,
        }
    }
}

impl StackRecord {
    pub fn new(
        project: String,
        feature: String,
        main_handle: &str,
        members: Vec<StackMemberRecord>,
    ) -> Result<Self> {
        let mut bytes = [0_u8; 4];
        getrandom::fill(&mut bytes).context("Failed to generate a stack id")?;
        let nonce: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Self {
            id: format!("{main_handle}-{nonce}"),
            project,
            feature,
            members,
            rename: None,
        })
    }

    /// The stack of the worktree `handle` of the repository at `workdir`.
    /// Says that the record is gone when `warn` is set.
    pub fn of_worktree(handle: &str, workdir: &Path, warn: bool) -> Result<Option<Self>> {
        match git::get_worktree_meta_in(handle, META_KEY, Some(workdir)) {
            Some(id) => {
                let record = Self::load(&id)?;
                if record.is_none() && warn {
                    eprintln!(
                        "workmux: the record of the stack '{id}' is gone, so '{handle}' is \
                         treated as a worktree outside stacks"
                    );
                }
                Ok(record)
            }
            None => Ok(None),
        }
    }

    /// The members whose worktrees are still there and still in this stack.
    pub fn live_members(&self) -> impl Iterator<Item = &StackMemberRecord> {
        self.members
            .iter()
            .filter(|member| member.worktree.exists() && self.owns(member))
    }

    /// Whether the worktree's metadata names this stack. An unfinished rename
    /// may have left it under the member's other handle.
    fn owns(&self, member: &StackMemberRecord) -> bool {
        let points_here = |handle: &str| {
            git::get_worktree_meta_in(handle, META_KEY, Some(&member.worktree)).as_deref()
                == Some(self.id.as_str())
        };
        points_here(&member.handle)
            || self.pending(member).is_some_and(|entry| {
                points_here(&entry.old.handle) || points_here(&entry.new.handle)
            })
    }

    /// The members whose worktrees are not there and cannot be told to be
    /// gone either: the place their repository's worktrees are kept in is
    /// missing, as on a disk that is not mounted.
    pub(super) fn unreachable(&self) -> impl Iterator<Item = &StackMemberRecord> {
        self.members.iter().filter(|member| {
            !member.worktree.exists()
                && !member.worktree.ancestors().nth(2).is_some_and(Path::exists)
        })
    }

    /// Whether all the worktrees are gone. One on a disk that is not mounted
    /// is not.
    fn is_over(&self) -> bool {
        // A rename under way may have a worktree where the record does not
        // look for it yet.
        let renaming = self.rename.as_ref().is_some_and(|pending| {
            pending
                .members
                .iter()
                .any(|entry| entry.present().is_some())
        });
        !renaming
            && self.live_members().next().is_none()
            && self
                .members
                .iter()
                .all(|member| member.worktree.ancestors().nth(2).is_some_and(Path::exists))
    }

    /// The handle of the main worktree, or that of `member` without one.
    pub(super) fn main_handle<'a>(&'a self, member: &'a StackMemberRecord) -> &'a str {
        self.members
            .iter()
            .find(|member| member.is_main())
            .map_or(member.handle.as_str(), |main| main.handle.as_str())
    }

    /// Write the state file, then point the worktrees at it.
    pub fn save(&self) -> Result<()> {
        self.store()?;
        for member in &self.members {
            git::set_worktree_meta_in(&member.handle, META_KEY, &self.id, Some(&member.worktree))?;
        }
        if let Some(dir) = state_path(&self.id)?.parent() {
            prune(dir);
        }
        Ok(())
    }

    /// Write the state file of a stack whose worktrees point at it.
    pub(super) fn store(&self) -> Result<()> {
        let path = state_path(&self.id)?;
        let dir = path.parent().context("Stack state has no directory")?;
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create '{}'", dir.display()))?;
        let mut file = tempfile::NamedTempFile::new_in(dir)
            .with_context(|| format!("Failed to write to '{}'", dir.display()))?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.persist(&path)
            .with_context(|| format!("Failed to write '{}'", path.display()))?;
        Ok(())
    }

    /// The stacks that were recorded, over or not. A damaged file is skipped.
    pub fn load_all() -> Result<Vec<Self>> {
        let dir = crate::xdg::state_dir()?.join("stacks");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to read '{}'", dir.display()));
            }
        };
        Ok(entries
            .flatten()
            .filter_map(|entry| {
                serde_json::from_slice::<Self>(&std::fs::read(entry.path()).ok()?).ok()
            })
            .map(|mut record| {
                record.settle();
                record
            })
            .collect())
    }

    pub(super) fn load(id: &str) -> Result<Option<Self>> {
        let path = state_path(id)?;
        let json = match std::fs::read(&path) {
            Ok(json) => json,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to read '{}'", path.display()));
            }
        };
        let mut record: Self = serde_json::from_slice(&json)
            .with_context(|| format!("Failed to parse '{}'", path.display()))?;
        record.settle();
        Ok(Some(record))
    }
}

/// Delete the state files of stacks that have no worktrees left.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        let record = std::fs::read(&path)
            .ok()
            .and_then(|json| serde_json::from_slice::<StackRecord>(&json).ok());
        if record.is_some_and(|record| record.is_over()) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn state_path(id: &str) -> Result<PathBuf> {
    Ok(crate::xdg::state_dir()?
        .join("stacks")
        .join(format!("{id}.json")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_record_names_its_main_member_after_the_project() {
        let json = r#"{"id":"feat-x-1","project":"portal-cms","feature":"feat/x","members":[
            {"name":"main","handle":"feat-x","branch":"feat/x","worktree":"/w/a","dir":"/w/a"},
            {"name":"portal","handle":"feat-x-portal","branch":"feat/x","worktree":"/w/b","dir":"/w/b"}
        ]}"#;
        let record: StackRecord = serde_json::from_str(json).unwrap();
        let names: Vec<(&str, bool)> = record
            .members
            .iter()
            .map(|member| (member.name.as_str(), member.main))
            .collect();
        assert_eq!(names, [("portal-cms", true), ("portal", false)]);
    }

    #[test]
    fn an_old_record_whose_member_has_the_projects_name_keeps_main() {
        let json = r#"{"id":"feat-x-1","project":"cms","feature":"feat/x","members":[
            {"name":"main","handle":"feat-x","branch":"feat/x","worktree":"/w/a","dir":"/w/a"},
            {"name":"cms","handle":"feat-x-cms","branch":"feat/x","worktree":"/w/b","dir":"/w/b"}
        ]}"#;
        let record: StackRecord = serde_json::from_str(json).unwrap();
        let names: Vec<(&str, bool)> = record
            .members
            .iter()
            .map(|member| (member.name.as_str(), member.main))
            .collect();
        assert_eq!(names, [("main", true), ("cms", false)]);
    }

    #[test]
    fn a_new_record_keeps_its_names() {
        let member = |name: &str, main: bool| StackMemberRecord {
            name: name.to_string(),
            main,
            handle: "feat-x".to_string(),
            branch: "feat/x".to_string(),
            worktree: PathBuf::from("/w/a"),
            dir: PathBuf::from("/w/a"),
            suffix: (!main).then(|| "-api".to_string()),
        };
        let record = StackRecord {
            id: "feat-x-1".to_string(),
            project: "cms".to_string(),
            feature: "feat/x".to_string(),
            members: vec![member("cms", true), member("main-api", false)],
            rename: None,
        };
        let json = serde_json::to_string(&record).unwrap();
        assert!(!json.contains("rename"), "no rename, no key: {json}");
        assert_eq!(serde_json::from_str::<StackRecord>(&json).unwrap(), record);
    }

    /// The record is read through `StoredStackRecord`, which must not drop
    /// the unfinished rename.
    #[test]
    fn an_unfinished_rename_survives_the_file() {
        use crate::stack::journal::{PendingMember, PendingNames, PendingRename};

        let names = |handle: &str| PendingNames {
            handle: handle.to_string(),
            worktree: PathBuf::from("/w").join(handle),
            dir: PathBuf::from("/w").join(handle).join("packages/cms"),
            branch: Some("feat/x".to_string()),
            target: handle.to_string(),
        };
        let record = StackRecord {
            id: "feat-x-1".to_string(),
            project: "cms".to_string(),
            feature: "feat/x".to_string(),
            members: vec![StackMemberRecord {
                name: "cms".to_string(),
                main: true,
                handle: "feat-x".to_string(),
                branch: "feat/x".to_string(),
                worktree: PathBuf::from("/w/feat-x"),
                dir: PathBuf::from("/w/feat-x/packages/cms"),
                suffix: None,
            }],
            rename: Some(PendingRename {
                new_name: "feat-y".to_string(),
                rename_branch: true,
                new_branch: Some("feat/y".to_string()),
                members: vec![PendingMember {
                    name: "cms".to_string(),
                    old: names("feat-x"),
                    new: names("feat-y"),
                    hooks_done: true,
                    suffix: None,
                }],
            }),
        };
        let json = serde_json::to_string(&record).unwrap();
        assert_eq!(serde_json::from_str::<StackRecord>(&json).unwrap(), record);
    }

    #[test]
    fn a_record_without_suffixes_or_a_rename_is_read() {
        let json = r#"{"id":"feat-x-1","project":"cms","feature":"feat-x","members":[
            {"name":"cms","main":true,"handle":"feat-x","branch":"feat-x","worktree":"/w/a","dir":"/w/a"}
        ]}"#;
        let record: StackRecord = serde_json::from_str(json).unwrap();
        assert_eq!(record.rename, None);
        assert_eq!(record.members[0].suffix, None);
    }
}
