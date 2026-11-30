//! Check a brief against the current decisions that mark terms as removed.

use crate::decisions::{removed_terms, DecisionStatus, DecisionView, Decisions};

pub fn removed_decisions<'a>(
    decisions: &'a Decisions,
    brief: &str,
) -> impl Iterator<Item = DecisionView<'a>> {
    let brief = brief.to_lowercase();
    decisions.iter().filter(move |decision| {
        decision.status == DecisionStatus::Removed
            && removed_terms(decision.links).any(|term| contains_term(&brief, &term.to_lowercase()))
    })
}

fn contains_term(brief: &str, term: &str) -> bool {
    brief.match_indices(term).any(|(offset, matched)| {
        let before = brief[..offset].chars().next_back();
        let after = brief[offset + matched.len()..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '-' | '_')
}
