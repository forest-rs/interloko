//! Resolve edits to ordered choices once, when a grammar layer is compiled.

use alloc::vec::Vec;
use core::num::NonZeroU32;
use opinionated::{ListEdit, ListItemEffect, ListOp};

use super::{
    AlternativeId, CompiledGrammar, DeclarationId, NamedAlternative, RuleDefinitionKind,
    RuleExpression, SourceAuthoredRule,
};
use crate::error::GrammarSourceDiagnosticCode as Code;

/// Why a labeled alternative is present or absent in a composed rule.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AlternativeExplanation<'a, 'g> {
    /// The currently selectable branch, or `None` after removal.
    pub active: Option<NamedAlternative<'a, 'g>>,
    /// Changes to this label in composition order, starting with its introduction.
    pub changes: Vec<AlternativeChange<'a, 'g>>,
}

/// A declaration that changed one label. The owning grammar and rule span
/// identify the declaration in the original source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AlternativeChange<'a, 'g> {
    /// Effect of this declaration on the label.
    pub kind: AlternativeChangeKind,
    /// Grammar that authored the change, when named.
    pub owner_grammar: Option<&'g str>,
    /// Distance from the entry grammar, including layers that made no change.
    pub owner_depth: u32,
    /// Original declaration, including the operator, source span and body.
    pub rule: &'a SourceAuthoredRule<'g>,
}

/// Effect of one layer on a named alternative.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AlternativeChangeKind {
    /// A definition or whole-rule replacement introduced the label.
    Defined,
    /// A `+=` edit introduced the label.
    Added,
    /// A new declaration supplied a branch for an already active label.
    Replaced,
    /// A `-=` edit or whole-rule replacement dropped the label.
    Removed,
}

/// A branch's source position is unique even when two alternatives have
/// identical bodies. Depth is relative to the layer applying the last edit.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Origin {
    pub(crate) depth: u32,
    pub(crate) action_layer: Option<NonZeroU32>,
    pub(crate) id: AlternativeId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Edit<'g> {
    pub(super) effective: SourceAuthoredRule<'g>,
    pub(super) origins: Vec<Origin>,
    pub(super) error: Option<Code>,
}

impl<'g> CompiledGrammar<'g> {
    /// Explains one label without its leading `#`. Returns `None` if the
    /// rule or label never existed. Removed labels retain their history.
    ///
    /// Inspects authored edits on demand. No intermediate choices are
    /// rebuilt. Calls through `super` or other rules do not import labels.
    #[must_use]
    pub fn explain_alternative(
        &self,
        rule_name: &str,
        label: &str,
    ) -> Option<AlternativeExplanation<'_, 'g>> {
        use AlternativeChangeKind::{Added, Defined, Removed, Replaced};
        use ListItemEffect as Effect;
        use RuleDefinitionKind as Kind;

        let id = self.rule_id(rule_name)?;
        let mut changes = Vec::new();
        let mut present = false;
        // Walk the parent links once. Keep short chains on the stack and
        // spill only the older layers of deep grammars, without recursion.
        let mut layers = core::iter::successors(Some(self), |g| g.parent()).enumerate();
        let recent: [_; 16] = core::array::from_fn(|_| layers.next());
        let older: Vec<_> = layers.collect();
        for (depth, layer) in recent.into_iter().flatten().chain(older).rev() {
            let Some(rule) = layer.direct_rule(rule_name) else {
                continue;
            };
            let branches = rule.expression.alternatives();
            let labeled = |branch: &RuleExpression<'_>| branch.alternative_name() == Some(label);
            let effect = match rule.definition_kind {
                Kind::Define | Kind::Override => {
                    ListEdit::Explicit(branches).effect_on(present, labeled)
                }
                Kind::Extend => ListEdit::Prepend(branches).effect_on(present, labeled),
                Kind::Subtract => {
                    // Unchecked compilation keeps the old choice on a failed edit.
                    if layer
                        .edits
                        .get(rule_name)
                        .is_none_or(|edit| edit.error.is_some())
                    {
                        continue;
                    }
                    ListEdit::Delete(branches).effect_on(
                        present,
                        |selector| matches!(selector, RuleExpression::Rule(name) if *name == label),
                    )
                }
            };
            let Some(effect) = effect else { continue };
            let kind = match effect {
                Effect::Removed => Removed,
                Effect::Inserted if rule.definition_kind == Kind::Extend => Added,
                Effect::Inserted => Defined,
                Effect::Replaced | Effect::Retained => Replaced,
                _ => continue,
            };
            present = effect.is_present();
            changes.push(AlternativeChange {
                kind,
                owner_grammar: layer.name(),
                owner_depth: depth as u32,
                rule,
            });
        }
        let active = if present {
            self.named_branches(id).find(|alt| alt.name == label)
        } else {
            None
        };
        (!changes.is_empty()).then_some(AlternativeExplanation { active, changes })
    }

    pub(super) fn compose_choice(
        &self,
        authored: &SourceAuthoredRule<'g>,
        slot: super::RuleSlot<'g>,
        declaration: DeclarationId,
        layer: NonZeroU32,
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
        origins.extend((0..added).map(|index| Origin {
            depth: 0,
            id: AlternativeId { declaration, index },
            action_layer: authored.action.as_ref().map(|_| layer),
        }));
        origins.extend((0..inherited_count).map(|index| {
            let mut origin = old.get(index).copied().unwrap_or(Origin {
                depth: 0,
                id: AlternativeId {
                    declaration: DeclarationId(parent.first_id + slot.index),
                    index,
                },
                action_layer: inherited.action.as_ref().map(|_| parent.layer),
            });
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
                branch(&source.expression, origin.id.index)
            })
            .collect();
        let mut effective = authored.effective_choice(branches);
        effective
            .excluded_text
            .extend_from_slice(&inherited.excluded_text);
        if effective.trivia == super::TriviaMode::Default {
            effective.trivia = inherited.trivia;
        }
        if effective.shape == super::RuleShape::Node {
            effective.shape = inherited.shape;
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
