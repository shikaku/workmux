//! Fork: jump labels. `workmux sidebar hint` (or `;` in the sidebar) puts a
//! label on every row the selection can rest on; typing one goes to that
//! agent, or unfolds that group and labels what it shows.
//!
//! Labels are single keys while the keys go round. For more rows, keys from
//! the end of the set become prefixes of two-key labels, as few as fit all
//! rows, so the rows on top keep one key. With `k` keys at most `k * k` rows
//! get a label.

/// What a label leads to. Agents are kept by pane and toggles by group, so a
/// label stays on its row while snapshots rebuild the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HintTarget {
    Agent(String),
    Toggle(String),
}

/// How a label is drawn after the keys typed so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LabelState {
    /// Nothing typed yet: the whole label stands out.
    Open,
    /// The first key of this label was typed: it stays, dim, before the key
    /// that is still to come.
    Started,
    /// The typed key rules this label out.
    Out,
}

/// What a key did in hint mode.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HintKey {
    /// The first key of two-key labels: wait for the second.
    Pending,
    Chosen(HintTarget),
    /// No label starts with it: leave hint mode.
    Miss,
}

/// Keys used when the config sets none: the home row.
pub(crate) const DEFAULT_KEYS: &str = "asdfghjkl";

/// The keys of a configured set: each once, without blanks. Fewer than two
/// keys cannot label more than one row, so the default set is used instead.
pub(crate) fn parse_keys(configured: Option<&str>) -> Vec<char> {
    let mut keys: Vec<char> = Vec::new();
    for key in configured.unwrap_or(DEFAULT_KEYS).chars() {
        if !key.is_whitespace() && !key.is_control() && !keys.contains(&key) {
            keys.push(key);
        }
    }
    if keys.len() < 2 {
        return DEFAULT_KEYS.chars().collect();
    }
    keys
}

/// Labels for `count` rows in order; the list is shorter when the keys cannot
/// label them all.
pub(crate) fn assign(keys: &[char], count: usize) -> Vec<String> {
    let k = keys.len();
    if k == 0 {
        return Vec::new();
    }
    // Prefix keys taken from the end of the set: as few as fit every row.
    let mut prefixes = 0;
    while prefixes < k && k - prefixes + prefixes * k < count {
        prefixes += 1;
    }
    let mut labels: Vec<String> = keys[..k - prefixes].iter().map(char::to_string).collect();
    for first in &keys[k - prefixes..] {
        for second in keys {
            labels.push(format!("{first}{second}"));
        }
    }
    labels.truncate(count);
    labels
}

#[derive(Debug, Clone)]
pub(crate) struct HintMode {
    labels: Vec<(HintTarget, String)>,
    typed: Option<char>,
    /// Pane to focus again when the mode is left without a jump, for a mode
    /// that `workmux sidebar hint` started from another pane.
    pub return_pane: Option<String>,
}

impl HintMode {
    pub(crate) fn new(
        keys: &[char],
        targets: Vec<HintTarget>,
        return_pane: Option<String>,
    ) -> Self {
        let labels = assign(keys, targets.len());
        Self {
            labels: targets.into_iter().zip(labels).collect(),
            typed: None,
            return_pane,
        }
    }

    pub(crate) fn has_labels(&self) -> bool {
        !self.labels.is_empty()
    }

    /// Label a new set of targets, keeping the way back.
    pub(crate) fn relabel(&mut self, keys: &[char], targets: Vec<HintTarget>) {
        let return_pane = self.return_pane.take();
        *self = Self::new(keys, targets, return_pane);
    }

    pub(crate) fn label_of(&self, target: &HintTarget) -> Option<(&str, LabelState)> {
        let (_, label) = self.labels.iter().find(|(t, _)| t == target)?;
        let state = match self.typed {
            None => LabelState::Open,
            Some(typed) if label.starts_with(typed) && label.chars().count() > 1 => {
                LabelState::Started
            }
            Some(_) => LabelState::Out,
        };
        Some((label, state))
    }

    pub(crate) fn press(&mut self, key: char) -> HintKey {
        let typed: String = self.typed.into_iter().chain([key]).collect();
        if let Some((target, _)) = self.labels.iter().find(|(_, label)| *label == typed) {
            return HintKey::Chosen(target.clone());
        }
        if self.typed.is_none()
            && self
                .labels
                .iter()
                .any(|(_, label)| label.starts_with(&typed))
        {
            self.typed = Some(key);
            return HintKey::Pending;
        }
        HintKey::Miss
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(set: &str) -> Vec<char> {
        set.chars().collect()
    }

    #[test]
    fn single_keys_while_they_go_round() {
        assert_eq!(assign(&keys("abc"), 2), ["a", "b"]);
        assert_eq!(assign(&keys("abc"), 3), ["a", "b", "c"]);
    }

    #[test]
    fn keys_from_the_end_become_prefixes_as_needed() {
        // One prefix: 2 single keys + 3 pairs fit 5 rows.
        assert_eq!(assign(&keys("abc"), 4), ["a", "b", "ca", "cb"]);
        assert_eq!(assign(&keys("abc"), 5), ["a", "b", "ca", "cb", "cc"]);
        // Two prefixes for 6: the top row keeps one key.
        assert_eq!(assign(&keys("abc"), 6), ["a", "ba", "bb", "bc", "ca", "cb"]);
    }

    #[test]
    fn at_most_the_square_of_the_keys() {
        assert_eq!(assign(&keys("ab"), 9), ["aa", "ab", "ba", "bb"]);
        assert!(assign(&[], 3).is_empty());
    }

    #[test]
    fn configured_keys_are_deduplicated_and_never_too_few() {
        assert_eq!(parse_keys(Some("a d a q")), keys("adq"));
        assert_eq!(parse_keys(Some("x")), keys(DEFAULT_KEYS));
        assert_eq!(parse_keys(None), keys(DEFAULT_KEYS));
    }

    fn agent(pane: &str) -> HintTarget {
        HintTarget::Agent(pane.to_string())
    }

    #[test]
    fn a_single_key_chooses_at_once() {
        let mut mode = HintMode::new(&keys("ab"), vec![agent("%1"), agent("%2")], None);
        assert_eq!(mode.press('b'), HintKey::Chosen(agent("%2")));
    }

    #[test]
    fn a_pair_waits_for_its_second_key() {
        let targets = vec![agent("%1"), agent("%2"), agent("%3")];
        let mut mode = HintMode::new(&keys("ab"), targets, None);
        assert_eq!(mode.label_of(&agent("%2")), Some(("ba", LabelState::Open)));

        assert_eq!(mode.press('b'), HintKey::Pending);
        assert_eq!(mode.label_of(&agent("%1")), Some(("a", LabelState::Out)));
        assert_eq!(
            mode.label_of(&agent("%3")),
            Some(("bb", LabelState::Started))
        );
        assert_eq!(mode.press('b'), HintKey::Chosen(agent("%3")));
    }

    #[test]
    fn an_unknown_key_misses() {
        let targets = vec![agent("%1"), agent("%2"), agent("%3")];
        let mut mode = HintMode::new(&keys("ab"), targets, None);
        assert_eq!(mode.press('x'), HintKey::Miss);
        assert_eq!(mode.press('b'), HintKey::Pending);
        assert_eq!(mode.press('x'), HintKey::Miss);
    }

    #[test]
    fn relabeling_keeps_the_way_back() {
        let mut mode = HintMode::new(&keys("ab"), vec![agent("%1")], Some("%9".into()));
        mode.relabel(
            &keys("ab"),
            vec![HintTarget::Toggle("SEO".into()), agent("%1")],
        );
        assert_eq!(mode.return_pane.as_deref(), Some("%9"));
        assert_eq!(mode.label_of(&agent("%1")), Some(("b", LabelState::Open)));
    }
}
