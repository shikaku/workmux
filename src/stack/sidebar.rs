//! Which stack an agent's directory belongs to, for the sidebar's daemon.
//!
//! The daemon asks on every refresh, so the records and what git said about a
//! member are kept until the record's file or the repository's config changes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::record::{META_KEY, StackMemberRecord, StackRecord};
use crate::git;
use crate::util::canon_or_self;

/// Place of a worktree in its stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    pub stack: String,
    /// Handle of the main worktree.
    pub title: String,
    /// Name of the member, the project's for the main one.
    pub member: String,
    /// Position among the members, the main one first.
    pub rank: usize,
    /// The feature and the member's name, as `workmux list` shows them.
    pub place: String,
}

struct Kept {
    modified: Option<SystemTime>,
    record: Option<StackRecord>,
    /// By the member's position in the record.
    members: HashMap<usize, Checked>,
}

/// Whether a member's worktree still belongs to the stack.
struct Checked {
    worktree: PathBuf,
    git_config: Option<PathBuf>,
    modified: Option<SystemTime>,
    live: bool,
}

#[derive(Default)]
pub struct Index {
    records: HashMap<PathBuf, Kept>,
}

impl Index {
    /// Read the records that are new or were changed, forget those that are
    /// gone.
    pub fn refresh(&mut self) {
        if let Ok(state) = crate::xdg::state_dir() {
            self.refresh_from(&state.join("stacks"));
        }
    }

    fn refresh_from(&mut self, dir: &Path) {
        let mut seen = HashMap::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let modified = modified(&path);
            let kept = match self.records.remove(&path) {
                Some(kept) if kept.modified == modified => kept,
                _ => Kept {
                    modified,
                    record: std::fs::read(&path)
                        .ok()
                        .and_then(|json| serde_json::from_slice(&json).ok()),
                    members: HashMap::new(),
                },
            };
            seen.insert(path, kept);
        }
        self.records = seen;
    }

    /// The place of the worktree that holds `path`.
    pub fn seat(&mut self, path: &Path) -> Option<Seat> {
        if self.records.is_empty() {
            return None;
        }
        let path = canon_or_self(path);
        let mut found: Option<(usize, Seat)> = None;
        for kept in self.records.values_mut() {
            let Some(record) = &kept.record else {
                continue;
            };
            for (rank, member) in record.members.iter().enumerate() {
                let checked = kept
                    .members
                    .entry(rank)
                    .or_insert_with(|| Checked::new(&member.worktree));
                let depth = checked.worktree.components().count();
                if path.starts_with(&checked.worktree)
                    && found.as_ref().is_none_or(|(deepest, _)| depth > *deepest)
                    && checked.is_live(&record.id, member)
                {
                    found = Some((
                        depth,
                        Seat {
                            stack: record.id.clone(),
                            title: record.main_handle(member).to_string(),
                            member: member.name.clone(),
                            rank,
                            place: format!("{}:{}", record.feature, member.name),
                        },
                    ));
                }
            }
        }
        found.map(|(_, seat)| seat)
    }
}

impl Checked {
    fn new(worktree: &Path) -> Self {
        Self {
            worktree: canon_or_self(worktree),
            git_config: git_config(worktree),
            modified: None,
            live: false,
        }
    }

    fn is_live(&mut self, id: &str, member: &StackMemberRecord) -> bool {
        if self.git_config.is_none() {
            self.git_config = git_config(&member.worktree);
        }
        let Some(modified) = self.git_config.as_deref().and_then(modified) else {
            return false;
        };
        if self.modified != Some(modified) {
            self.modified = Some(modified);
            self.live = git::get_worktree_meta_in(&member.handle, META_KEY, Some(&member.worktree))
                .as_deref()
                == Some(id);
        }
        self.live
    }
}

/// The config of the repository of the linked worktree at `worktree`, which
/// holds the worktrees' metadata.
fn git_config(worktree: &Path) -> Option<PathBuf> {
    let pointer = std::fs::read_to_string(worktree.join(".git")).ok()?;
    let admin = worktree.join(pointer.strip_prefix("gitdir: ")?.trim());
    // <common dir>/worktrees/<name>
    Some(admin.ancestors().nth(2)?.join("config"))
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{init_repo, run_git};

    struct Fixture {
        _temp: tempfile::TempDir,
        stacks: PathBuf,
        repo: PathBuf,
        worktree: PathBuf,
    }

    /// A repository with one linked worktree, recorded as the main member of
    /// a stack whose other member is not there.
    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (repo, worktree) = (root.join("shop"), root.join("shop__worktrees/feat-x"));
        std::fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        run_git(&repo, &["commit", "--allow-empty", "-m", "init"]);
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feat/x",
                worktree.to_str().unwrap(),
            ],
        );
        let stacks = root.join("stacks");
        std::fs::create_dir_all(&stacks).unwrap();
        // Written as before the main member was named after the project.
        let member = |name: &str, worktree: &Path| StackMemberRecord {
            name: name.to_string(),
            main: false,
            handle: "feat-x".to_string(),
            branch: "feat/x".to_string(),
            worktree: worktree.to_path_buf(),
            dir: worktree.to_path_buf(),
            suffix: None,
        };
        let record = StackRecord {
            id: "feat-x-1".to_string(),
            project: "cms".to_string(),
            feature: "feat/x".to_string(),
            members: vec![
                member("main", &worktree),
                member("portal", &root.join("portal__worktrees/feat-x")),
            ],
            rename: None,
        };
        std::fs::write(
            stacks.join("feat-x-1.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        Fixture {
            _temp: temp,
            stacks,
            repo,
            worktree,
        }
    }

    impl Fixture {
        fn index(&self) -> Index {
            let mut index = Index::default();
            index.refresh_from(&self.stacks);
            index
        }

        fn mark(&self, id: &str) {
            run_git(&self.repo, &["config", "workmux.worktree.feat-x.stack", id]);
        }
    }

    #[test]
    fn a_directory_inside_a_member_is_seated() {
        let fixture = fixture();
        fixture.mark("feat-x-1");
        let package = fixture.worktree.join("packages/cms");
        std::fs::create_dir_all(&package).unwrap();

        assert_eq!(
            fixture.index().seat(&package),
            Some(Seat {
                stack: "feat-x-1".to_string(),
                title: "feat-x".to_string(),
                member: "cms".to_string(),
                rank: 0,
                place: "feat/x:cms".to_string(),
            })
        );
        assert_eq!(fixture.index().seat(&fixture.repo), None);
    }

    /// `save` writes the record before it marks the worktrees, and a refresh
    /// can come in between.
    #[test]
    fn a_change_of_the_mark_is_noticed() {
        let fixture = fixture();
        let mut index = fixture.index();
        assert_eq!(index.seat(&fixture.worktree), None);

        fixture.mark("feat-x-1");
        index.refresh_from(&fixture.stacks);
        assert!(index.seat(&fixture.worktree).is_some());

        // Another stack has the worktree now.
        fixture.mark("feat-x-2");
        index.refresh_from(&fixture.stacks);
        assert_eq!(index.seat(&fixture.worktree), None);
    }

    #[test]
    fn a_deleted_or_damaged_record_is_left_out() {
        let fixture = fixture();
        fixture.mark("feat-x-1");
        let mut index = fixture.index();
        assert!(index.seat(&fixture.worktree).is_some());

        std::fs::write(fixture.stacks.join("broken.json"), "{").unwrap();
        index.refresh_from(&fixture.stacks);
        assert!(index.seat(&fixture.worktree).is_some());

        std::fs::remove_file(fixture.stacks.join("feat-x-1.json")).unwrap();
        index.refresh_from(&fixture.stacks);
        assert_eq!(index.seat(&fixture.worktree), None);
    }
}
