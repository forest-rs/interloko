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
    pub(super) authored: SourceAuthoredRule<'g>,
    pub(super) origins: Vec<Origin>,
    pub(super) error: Option<Code>,
}

impl<'g> CompiledGrammar<'g> {
    pub(super) fn compose_choice(
        &self,
        authored: SourceAuthoredRule<'g>,
        inherited: &SourceAuthoredRule<'g>,
        depth: u32,
    ) -> (SourceAuthoredRule<'g>, Edit<'g>) {
        let parent = self.ancestor(depth).expect("inherited rule owner");
        let old = parent.origins(inherited.name);
        let mut origins: Vec<_> = (0..inherited.expression.alternatives().len())
            .map(|index| {
                let mut origin = old
                    .get(index)
                    .copied()
                    .unwrap_or(Origin { depth: 0, index });
                origin.depth += depth + 1;
                origin
            })
            .collect();
        let error = if authored.definition_kind == RuleDefinitionKind::Subtract {
            subtract(&authored.expression, &inherited.expression, &mut origins).err()
        } else {
            let new = (0..authored.expression.alternatives().len())
                .map(|index| Origin { depth: 0, index })
                .collect();
            ListOp::prepended(new).apply_in_place(&mut origins);
            None
        };

        let mut effective = authored.clone();
        effective.local |= inherited.local;
        if effective.trivia == super::TriviaMode::Default {
            effective.trivia = inherited.trivia;
        }
        effective
            .excluded_text
            .extend_from_slice(&inherited.excluded_text);
        // Actions apply only to the alternatives they were authored on.
        effective.action = None;
        let branches = origins
            .iter()
            .map(|origin| {
                let source = if origin.depth == 0 {
                    &authored
                } else {
                    self.ancestor(origin.depth - 1)
                        .and_then(|grammar| grammar.direct_rule(authored.name))
                        .expect("branch source")
                };
                branch(&source.expression, origin.index)
            })
            .collect();
        effective.expression = RuleExpression::Choice(branches);
        (
            effective,
            Edit {
                authored,
                origins,
                error,
            },
        )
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
