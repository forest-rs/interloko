//! Resolve edits to ordered choices once, when a grammar layer is compiled.

use alloc::vec::Vec;
use opinionated::ListOp;

use super::{CompiledGrammar, RuleDefinitionKind, RuleExpression, SourceAuthoredRule};
use crate::error::GrammarSourceDiagnosticCode as Code;

/// A branch's source position is unique even when two alternatives have
/// identical bodies. Depth is relative to the layer applying the last edit.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Origin {
    pub(super) depth: u32,
    index: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Edit<'g> {
    pub(super) effective: SourceAuthoredRule<'g>,
    pub(super) origins: Vec<Origin>,
    pub(super) error: Option<Code>,
}

impl<'g> CompiledGrammar<'g> {
    pub(super) fn compose_choice(
        &self,
        authored: &SourceAuthoredRule<'g>,
        slot: super::RuleSlot<'g>,
    ) -> Edit<'g> {
        let (inherited, parent) = self.resolve_slot(slot);
        let old = parent.origins(inherited.name);
        let inherited_count = inherited.expression.alternatives().len();
        let subtracting = authored.definition_kind == RuleDefinitionKind::Subtract;
        let added = if subtracting {
            0
        } else {
            authored.expression.alternatives().len()
        };
        let mut origins = Vec::with_capacity(inherited_count + added);
        // New origins have depth zero and cannot collide with an inherited
        // origin. Write the prefix directly, without a temporary list.
        origins.extend((0..added).map(|index| Origin { depth: 0, index }));
        origins.extend((0..inherited_count).map(|index| {
            let mut origin = old
                .get(index)
                .copied()
                .unwrap_or(Origin { depth: 0, index });
            origin.depth += slot.depth + 1;
            origin
        }));
        let error = if subtracting {
            subtract(&authored.expression, &inherited.expression, &mut origins).err()
        } else {
            None
        };

        let branches = origins
            .iter()
            .map(|origin| {
                let source = if origin.depth == 0 {
                    authored
                } else {
                    self.ancestor(origin.depth - 1)
                        .and_then(|grammar| grammar.direct_rule(authored.name))
                        .expect("branch source")
                };
                branch(&source.expression, origin.index)
            })
            .collect();
        let mut effective = authored.effective_choice(branches);
        effective
            .excluded_text
            .extend_from_slice(&inherited.excluded_text);
        if effective.trivia == super::TriviaMode::Default {
            effective.trivia = inherited.trivia;
        }
        effective.local |= inherited.local;
        Edit {
            effective,
            origins,
            error,
        }
    }
}

// Resolve selectors before applying anything, so an invalid edit leaves
// the inherited choice intact for callers inspecting unchecked grammars.
fn subtract(
    selectors: &RuleExpression<'_>,
    inherited: &RuleExpression<'_>,
    origins: &mut Vec<Origin>,
) -> Result<(), Code> {
    let mut removed = Vec::new();
    for selector in selectors.alternatives() {
        let RuleExpression::Rule(name) = selector else {
            return Err(Code::InvalidSelector);
        };
        let index = inherited
            .alternatives()
            .iter()
            .position(|branch| branch.alternative_name() == Some(name))
            .ok_or(Code::UnknownAlternative)?;
        if removed.contains(&origins[index]) {
            return Err(Code::DuplicateAlternative);
        }
        removed.push(origins[index]);
    }
    if removed.len() == origins.len() {
        return Err(Code::EmptyChoice);
    }
    ListOp::deleted(removed).apply_in_place(origins);
    Ok(())
}

// Keep rule-wide transform metadata with each of its original branches.
// Never flatten a nested choice, which has its own cut boundary.
fn branch<'g>(expression: &RuleExpression<'g>, index: usize) -> RuleExpression<'g> {
    if let RuleExpression::Transform { input, output } = expression {
        RuleExpression::transform(branch(input, index), output.clone())
    } else {
        expression.alternatives()[index].clone()
    }
}
