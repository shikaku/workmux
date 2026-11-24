//! The `stack` section of a project's `.workmux.yaml`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::MAIN_MEMBER;

/// A project whose worktrees come along with the worktrees of another one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackMember {
    pub name: String,
    /// Directory of the member's project, as written in the config.
    pub path: String,
    /// Appended to the branch name. Lets a member share a repository with
    /// another one, as git checks a branch out in one worktree only.
    pub suffix: Option<String>,
}

impl StackMember {
    /// The member's project directory. Relative paths start at `base`.
    pub fn resolve_path(&self, base: &Path) -> PathBuf {
        let path = crate::util::expand_tilde(&self.path);
        if path.is_absolute() {
            path
        } else {
            base.join(path)
        }
    }

    pub fn suffix(&self) -> &str {
        self.suffix.as_deref().unwrap_or_default()
    }

    /// The variable that tells the main project's hooks where the member is.
    pub fn env_key(&self) -> String {
        env_key(&self.name)
    }
}

pub(super) fn env_key(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect();
    format!("WM_STACK_DIR_{name}")
}

/// The members of a project's stack, in the order of the config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackConfig(Vec<StackMember>);

impl StackConfig {
    pub fn members(&self) -> &[StackMember] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn validate(members: &[StackMember]) -> Result<(), String> {
        let mut keys: Vec<(String, &str)> = Vec::new();
        for member in members {
            let name = member.name.as_str();
            if !is_valid_name(name) {
                return Err(format!(
                    "stack member name '{name}' must start with a letter or a digit and contain \
                     only letters, digits, '-' and '_'"
                ));
            }
            if name == MAIN_MEMBER {
                return Err(format!(
                    "stack member name '{MAIN_MEMBER}' is taken by the project itself"
                ));
            }
            if member.path.trim().is_empty() {
                return Err(format!("stack member '{name}' has an empty path"));
            }
            if member.suffix.as_deref() == Some("") {
                return Err(format!("stack member '{name}' has an empty suffix"));
            }
            let key = member.env_key();
            if let Some((_, other)) = keys.iter().find(|(existing, _)| *existing == key) {
                return Err(format!(
                    "stack members '{other}' and '{name}' would share the variable {key}"
                ));
            }
            keys.push((key, name));
        }
        Ok(())
    }
}

fn is_valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MemberValue {
    Path(String),
    Full(BTreeMap<String, String>),
}

impl MemberValue {
    /// The path and the suffix, `None` for an unknown or a missing key.
    fn split(self) -> Option<(String, Option<String>)> {
        match self {
            Self::Path(path) => Some((path, None)),
            Self::Full(mut fields) => {
                let path = fields.remove("path")?;
                let suffix = fields.remove("suffix");
                fields.is_empty().then_some((path, suffix))
            }
        }
    }
}

#[derive(Serialize)]
struct FullMember<'a> {
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    suffix: Option<&'a str>,
}

impl<'de> Deserialize<'de> for StackConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MembersVisitor;

        impl<'de> Visitor<'de> for MembersVisitor {
            type Value = StackConfig;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a map of stack member names to paths")
            }

            fn visit_unit<E: de::Error>(self) -> Result<StackConfig, E> {
                Ok(StackConfig::default())
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<StackConfig, A::Error> {
                let mut members: Vec<StackMember> = Vec::new();
                while let Some(name) = map.next_key::<String>()? {
                    let value = map.next_value::<MemberValue>().ok();
                    let Some((path, suffix)) = value.and_then(MemberValue::split) else {
                        return Err(de::Error::custom(format!(
                            "stack member '{name}' must be a path or a map of 'path' and 'suffix'"
                        )));
                    };
                    members.push(StackMember { name, path, suffix });
                }
                StackConfig::validate(&members).map_err(de::Error::custom)?;
                Ok(StackConfig(members))
            }
        }

        deserializer.deserialize_any(MembersVisitor)
    }
}

impl Serialize for StackConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for member in &self.0 {
            map.serialize_entry(
                &member.name,
                &FullMember {
                    path: &member.path,
                    suffix: member.suffix.as_deref(),
                },
            )?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> Result<StackConfig, String> {
        serde_yaml::from_str(yaml).map_err(|error| error.to_string())
    }

    #[test]
    fn reads_short_and_full_members_in_order() {
        let stack = parse("zeta: ../zeta\nalpha: { path: ~/a, suffix: -ui }\n").unwrap();
        assert_eq!(
            stack.members(),
            [
                StackMember {
                    name: "zeta".into(),
                    path: "../zeta".into(),
                    suffix: None
                },
                StackMember {
                    name: "alpha".into(),
                    path: "~/a".into(),
                    suffix: Some("-ui".into())
                },
            ]
        );
    }

    #[test]
    fn survives_a_round_trip() {
        let stack = parse("b: ../b\na: { path: /a, suffix: -x }\n").unwrap();
        let json = serde_json::to_string(&stack).unwrap();
        assert_eq!(serde_json::from_str::<StackConfig>(&json).unwrap(), stack);
    }

    #[test]
    fn an_empty_section_has_no_members() {
        assert!(parse("{}").unwrap().is_empty());
        assert!(parse("null").unwrap().is_empty());
    }

    #[test]
    fn rejects_bad_members() {
        for (yaml, message) in [
            ("main: ../x", "taken by the project itself"),
            ("'a b': ../x", "must start with a letter"),
            ("a: ''", "empty path"),
            ("a: { path: ../x, suffix: '' }", "empty suffix"),
            (
                "a-b: ../x\na_b: ../y",
                "share the variable WM_STACK_DIR_A_B",
            ),
            ("a: { path: ../x, branch: y }", "must be a path or a map"),
            ("a: [x]", "must be a path or a map"),
            ("just-text", "a map of stack member names"),
        ] {
            let error = parse(yaml).unwrap_err();
            assert!(error.contains(message), "{yaml}: {error}");
        }
    }

    #[test]
    fn resolves_paths_from_the_config_dir() {
        let member = |path: &str| StackMember {
            name: "m".into(),
            path: path.into(),
            suffix: None,
        };
        let base = Path::new("/repo/pkg");
        assert_eq!(
            member("../other").resolve_path(base),
            Path::new("/repo/pkg/../other")
        );
        assert_eq!(member("/abs").resolve_path(base), Path::new("/abs"));
        assert!(!member("~/x").resolve_path(base).starts_with(base));
    }

    #[test]
    fn env_key_is_a_valid_variable_name() {
        assert_eq!(env_key("back-end"), "WM_STACK_DIR_BACK_END");
    }
}
