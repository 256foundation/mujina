//! Checks over a pair of settings.
//!
//! A setting's validator sees one value. Where two settings limit
//! each other, as a minimum and a maximum do, a change to both has
//! to be judged on the new pair. Checked one at a time, each new
//! value would meet the old value of the other. A pair's check
//! therefore runs on the values its settings would take once the
//! change is in, as YANG checks a `must` constraint.

use std::collections::BTreeMap;

use super::attribute::{Candidate, SettingValue};
use super::path::Path;
use super::setting::Setting;

/// A check over two settings, run on the values they would take.
pub(super) struct Pair {
    members: [Path; 2],
    check: Check,
}

/// The value each setting in a change would take, by path.
pub(super) type Candidates = BTreeMap<Path, Candidate>;

/// Validator that rejects invalid value combinations for a pair.
type Check = Box<dyn Fn(&Candidates) -> Result<(), String> + Send + Sync>;

impl Pair {
    /// Returns a check over two settings.
    pub(super) fn new<A: SettingValue, B: SettingValue>(
        first: Setting<A>,
        second: Setting<B>,
        check: impl Fn(&A, &B) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        let members = [first.path().clone(), second.path().clone()];
        let check = move |candidates: &Candidates| {
            check(
                &first.would_take(candidates.get(first.path())),
                &second.would_take(candidates.get(second.path())),
            )
        };

        Self {
            members,
            check: Box::new(check),
        }
    }

    /// Returns the paths of the two settings.
    pub(super) fn members(&self) -> &[Path; 2] {
        &self.members
    }

    /// Runs the check on the values the settings would take in a
    /// change.
    ///
    /// A setting with no candidate in the change keeps its current
    /// value.
    pub(super) fn check(&self, candidates: &Candidates) -> Result<(), String> {
        (self.check)(candidates)
    }
}

/// Returns each pair a change reaches whose check refuses the
/// values its settings would take, with the reason.
///
/// A change reaches a pair when it has a candidate for one of the
/// two settings.
pub(super) fn refusals<'a>(pairs: &'a [Pair], candidates: &Candidates) -> Vec<(&'a Pair, String)> {
    pairs
        .iter()
        .filter(|pair| {
            pair.members
                .iter()
                .any(|member| candidates.contains_key(member))
        })
        .filter_map(|pair| Some((pair, pair.check(candidates).err()?)))
        .collect()
}
