//! Fork: jump labels. `workmux sidebar hint` (or `;` in the sidebar) puts a
//! label on every row the selection can rest on; typing one goes to that
//! agent, or unfolds that group and labels what it shows.
//!
//! Labels are single keys while the keys go round. For more rows, prefix
//! keys (`hint_prefix_keys`) start longer labels, a level at a time: each
//! prefix before every single key, in order, so a round repeats the first
//! (`f2 f3 ...`), then two prefixes before them (`ff2 ff3 ...`), as deep as
//! the rows need. The bare prefixes of the next level (`f`, then `ff`) label
//! the last rows when nothing deeper is needed. With no prefix keys, keys from
//! the end of the set become prefixes instead, as few as fit all rows, and at
//! most `k * k` rows get a label with `k` keys.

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
    /// The label starts with the keys typed: they stay, dim, before the
    /// keys still to come. Holds the typed part's length in bytes.
    Started(usize),
    /// The typed keys rule this label out.
    Out,
}

/// What a key did in hint mode.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HintKey {
    /// The start of longer labels: wait for the next key.
    Pending,
    Chosen(HintTarget),
    /// No label starts with it: leave hint mode.
    Miss,
}

/// Keys used when the config sets none: the left hand, keyboard rows top to
/// bottom, so rows down the list go down the keyboard.
pub(crate) const DEFAULT_KEYS: &str = "1234qwerasdfzxcv";

/// Prefix keys used when the config sets none.
pub(crate) const DEFAULT_PREFIX_KEYS: &str = "f";

/// Each key of `set` once, without blanks. `;` is left out: it starts the
/// labels over, and `workmux sidebar hint` sends it while they are up.
fn unique_keys(set: &str) -> Vec<char> {
    let mut keys: Vec<char> = Vec::new();
    for key in set.chars() {
        if !key.is_whitespace() && !key.is_control() && key != ';' && !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// The keys of a configured set: each once, without blanks. Fewer than two
/// keys cannot label more than one row, so the default set is used instead.
pub(crate) fn parse_keys(configured: Option<&str>) -> Vec<char> {
    let keys = unique_keys(configured.unwrap_or(DEFAULT_KEYS));
    if keys.len() < 2 {
        return DEFAULT_KEYS.chars().collect();
    }
    keys
}

/// Keys of the jump labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HintKeys {
    /// Keys that label a row alone, in the order rows get them.
    singles: Vec<char>,
    /// Keys that only start two-key labels.
    prefixes: Vec<char>,
}

impl HintKeys {
    /// `keys` and `prefixes` as configured. A prefix key leaves the singles;
    /// when fewer than two singles would remain, the prefixes are dropped.
    pub(crate) fn parse(keys: Option<&str>, prefixes: Option<&str>) -> Self {
        let all = parse_keys(keys);
        let prefixes = unique_keys(prefixes.unwrap_or(DEFAULT_PREFIX_KEYS));
        let singles: Vec<char> = all
            .iter()
            .copied()
            .filter(|key| !prefixes.contains(key))
            .collect();
        if singles.len() < 2 {
            return Self {
                singles: all,
                prefixes: Vec::new(),
            };
        }
        Self { singles, prefixes }
    }

    /// Labels for `count` rows in order. With prefix keys every row gets one;
    /// without, the list is shorter when the keys cannot label them all.
    pub(crate) fn assign(&self, count: usize) -> Vec<String> {
        if self.prefixes.is_empty() {
            return assign(&self.singles, count);
        }
        let mut labels: Vec<String> = Vec::new();
        // The prefix strings of this level: none at first, then `f`, `ff`...
        let mut level = vec![String::new()];
        loop {
            for prefix in &level {
                for key in &self.singles {
                    labels.push(format!("{prefix}{key}"));
                }
            }
            let next: Vec<String> = level
                .iter()
                .flat_map(|prefix| {
                    self.prefixes
                        .iter()
                        .map(move |key| format!("{prefix}{key}"))
                })
                .collect();
            // A label ending in a single key never starts one made of
            // prefixes alone, so those of the next level can end the list.
            if labels.len() + next.len() >= count {
                labels.extend(next);
                break;
            }
            level = next;
        }
        labels.truncate(count);
        labels
    }
}

impl Default for HintKeys {
    fn default() -> Self {
        Self::parse(None, None)
    }
}

/// Labels for `count` rows with no prefix keys: keys from the end of the
/// set become prefixes, as few as fit every row, so the rows on top keep one
/// key. With `k` keys at most `k * k` rows get a label. The list is shorter
/// when the keys cannot label them all.
fn assign(keys: &[char], count: usize) -> Vec<String> {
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

/// Where `workmux sidebar hint` was run from, to give the focus back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HintReturn {
    pub pane_id: String,
    /// The window was zoomed on that pane: focusing the sidebar undid it.
    pub zoomed: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct HintMode {
    labels: Vec<(HintTarget, String)>,
    /// Keys typed so far, the start of some labels.
    typed: String,
    /// Pane to focus again when the mode is left without a jump, for a mode
    /// that `workmux sidebar hint` started from another pane.
    pub return_pane: Option<HintReturn>,
    /// A snapshot has shown the sidebar focused since the labels came up.
    /// Only then does a snapshot without the focus end them: one taken just
    /// before `workmux sidebar hint` moved the focus may still be on its way.
    pub focused: bool,
}

impl HintMode {
    pub(crate) fn new(
        keys: &HintKeys,
        targets: Vec<HintTarget>,
        return_pane: Option<HintReturn>,
    ) -> Self {
        let labels = keys.assign(targets.len());
        Self {
            labels: targets.into_iter().zip(labels).collect(),
            typed: String::new(),
            return_pane,
            focused: false,
        }
    }

    pub(crate) fn has_labels(&self) -> bool {
        !self.labels.is_empty()
    }

    /// Label a new set of targets, keeping the way back.
    pub(crate) fn relabel(&mut self, keys: &HintKeys, targets: Vec<HintTarget>) {
        let return_pane = self.return_pane.take();
        let focused = self.focused;
        *self = Self::new(keys, targets, return_pane);
        self.focused = focused;
    }

    /// Whether `key` would go on with some label, rather than miss.
    pub(crate) fn takes(&self, key: char) -> bool {
        let mut typed = self.typed.clone();
        typed.push(key);
        self.labels
            .iter()
            .any(|(_, label)| label.starts_with(&typed))
    }

    pub(crate) fn label_of(&self, target: &HintTarget) -> Option<(&str, LabelState)> {
        let (_, label) = self.labels.iter().find(|(t, _)| t == target)?;
        let state = if self.typed.is_empty() {
            LabelState::Open
        } else if label.starts_with(&self.typed) && label.len() > self.typed.len() {
            LabelState::Started(self.typed.len())
        } else {
            LabelState::Out
        };
        Some((label, state))
    }

    pub(crate) fn press(&mut self, key: char) -> HintKey {
        let mut typed = self.typed.clone();
        typed.push(key);
        if let Some((target, _)) = self.labels.iter().find(|(_, label)| *label == typed) {
            return HintKey::Chosen(target.clone());
        }
        if self
            .labels
            .iter()
            .any(|(_, label)| label.starts_with(&typed))
        {
            self.typed = typed;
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

    /// A set whose own keys turn into prefixes as needed.
    fn no_prefix(set: &str) -> HintKeys {
        HintKeys::parse(Some(set), Some(""))
    }

    fn labels(set: &[&str]) -> Vec<String> {
        set.iter().map(|label| label.to_string()).collect()
    }

    #[test]
    fn default_labels_go_down_the_left_hand_then_start_with_f() {
        assert_eq!(
            HintKeys::default().assign(17),
            labels(&[
                "1", "2", "3", "4", "q", "w", "e", "r", "a", "s", "d", "z", "x", "c", "v", "f1",
                "f2"
            ])
        );
    }

    #[test]
    fn prefix_keys_repeat_the_singles_after_them() {
        let keys = HintKeys::parse(Some("123qweasdzxc"), Some("d"));
        assert_eq!(
            keys.assign(14),
            labels(&[
                "1", "2", "3", "q", "w", "e", "a", "s", "z", "x", "c", "d1", "d2", "d3"
            ])
        );
        assert_eq!(keys.assign(22).last().map(String::as_str), Some("dc"));
    }

    #[test]
    fn prefix_keys_go_a_level_deeper_when_the_pairs_run_out() {
        let keys = HintKeys::parse(Some("234wersdf"), Some("f"));
        // The bare prefix ends a list that needs nothing deeper.
        assert_eq!(keys.assign(9).last().map(String::as_str), Some("f"));
        assert_eq!(keys.assign(16).last().map(String::as_str), Some("fd"));
        assert_eq!(keys.assign(17).last().map(String::as_str), Some("ff"));
        let labels = keys.assign(19);
        assert_eq!(labels[..8], ["2", "3", "4", "w", "e", "r", "s", "d"]);
        assert_eq!(labels[15..], ["fd", "ff2", "ff3", "ff4"]);
        assert_eq!(keys.assign(25).last().map(String::as_str), Some("fff"));
        assert_eq!(keys.assign(100).len(), 100);
    }

    #[test]
    fn prefix_keys_that_leave_too_few_singles_are_dropped() {
        let keys = HintKeys::parse(Some("ab"), Some("a"));
        assert_eq!(keys.assign(3), labels(&["a", "ba", "bb"]));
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
        assert_eq!(parse_keys(Some("a;d")), keys("ad"));
        assert_eq!(parse_keys(Some("x")), keys(DEFAULT_KEYS));
        assert_eq!(parse_keys(None), keys(DEFAULT_KEYS));
    }

    fn agent(pane: &str) -> HintTarget {
        HintTarget::Agent(pane.to_string())
    }

    #[test]
    fn a_single_key_chooses_at_once() {
        let mut mode = HintMode::new(&no_prefix("ab"), vec![agent("%1"), agent("%2")], None);
        assert_eq!(mode.press('b'), HintKey::Chosen(agent("%2")));
    }

    #[test]
    fn a_pair_waits_for_its_second_key() {
        let targets = vec![agent("%1"), agent("%2"), agent("%3")];
        let mut mode = HintMode::new(&no_prefix("ab"), targets, None);
        assert_eq!(mode.label_of(&agent("%2")), Some(("ba", LabelState::Open)));

        assert_eq!(mode.press('b'), HintKey::Pending);
        assert_eq!(mode.label_of(&agent("%1")), Some(("a", LabelState::Out)));
        assert_eq!(
            mode.label_of(&agent("%3")),
            Some(("bb", LabelState::Started(1)))
        );
        assert_eq!(mode.press('b'), HintKey::Chosen(agent("%3")));
    }

    #[test]
    fn a_three_key_label_waits_for_two_keys() {
        let targets: Vec<_> = (0..6).map(|i| agent(&format!("%{i}"))).collect();
        // a b, fa fb, then ffa ffb: the bare ff would end a shorter list.
        let mut mode = HintMode::new(&HintKeys::parse(Some("abf"), Some("f")), targets, None);
        assert_eq!(mode.label_of(&agent("%4")), Some(("ffa", LabelState::Open)));

        assert_eq!(mode.press('f'), HintKey::Pending);
        assert_eq!(mode.press('f'), HintKey::Pending);
        assert_eq!(mode.label_of(&agent("%2")), Some(("fa", LabelState::Out)));
        assert_eq!(
            mode.label_of(&agent("%4")),
            Some(("ffa", LabelState::Started(2)))
        );
        assert_eq!(mode.press('a'), HintKey::Chosen(agent("%4")));
    }

    #[test]
    fn an_unknown_key_misses() {
        let targets = vec![agent("%1"), agent("%2"), agent("%3")];
        let mut mode = HintMode::new(&no_prefix("ab"), targets, None);
        assert_eq!(mode.press('x'), HintKey::Miss);
        assert_eq!(mode.press('b'), HintKey::Pending);
        assert_eq!(mode.press('x'), HintKey::Miss);
    }

    #[test]
    fn relabeling_keeps_the_way_back() {
        let back = HintReturn {
            pane_id: "%9".into(),
            zoomed: true,
        };
        let mut mode = HintMode::new(&no_prefix("ab"), vec![agent("%1")], Some(back.clone()));
        mode.focused = true;
        mode.relabel(
            &no_prefix("ab"),
            vec![HintTarget::Toggle("SEO".into()), agent("%1")],
        );
        assert_eq!(mode.return_pane, Some(back));
        assert!(mode.focused);
        assert_eq!(mode.label_of(&agent("%1")), Some(("b", LabelState::Open)));
    }
}
