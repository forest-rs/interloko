//! Generic dispatch-site collection, candidate/rejection analysis, and explanations.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::identity::{DefinitionId, DefinitionKind, SourceFileId, StableIdBuilder};
use crate::incremental::{ArtifactReport, QueryArtifact};
use crate::syntax::Span;
use crate::{lower, sem, typing};
use interloko_runtime as runtime;

use super::*;

/// Stable backing key for one dispatch-site record.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct DispatchSiteKey(
    /// Stable raw identifier.
    pub u64,
);

impl DispatchSiteKey {
    /// Returns the raw key bits.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for DispatchSiteKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "dsk{:016x}", self.0)
    }
}

/// Kind of source definition enclosing a dispatch site.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DispatchSiteOwnerKind {
    /// The dispatch site is inside a direct function body.
    Function,
    /// The dispatch site is inside a method body.
    Method,
    /// The dispatch site is inside a constant's initializer.
    Constant,
    /// The dispatch site is inside a slot's default.
    Slot,
}

impl DispatchSiteOwnerKind {
    /// Returns the stable text label for this owner kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Constant => "constant",
            Self::Slot => "slot",
        }
    }
}

/// Source definition enclosing a dispatch site.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DispatchSiteOwner {
    /// Owner kind.
    pub kind: DispatchSiteOwnerKind,
    /// Stable owner definition id.
    pub definition: DefinitionId,
    /// Stable owner display name.
    pub name: String,
}

/// One method considered by a dispatch-site explanation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DispatchMethodCandidate {
    /// Method id.
    pub method: sem::MethodId,
    /// Stable method definition id.
    pub definition: DefinitionId,
    /// Method specializer class.
    pub specializer: sem::ClassId,
    /// Method specializers in generic parameter order.
    pub specializers: Vec<sem::MethodSpecializer>,
    /// Distance from the static exact class to the specializer, if known.
    pub distance: Option<usize>,
    /// Per-argument distances from exact static classes to specializers.
    pub distances: Vec<Option<usize>>,
    /// Whether this is the statically selected method.
    pub selected: bool,
    /// Whether this candidate can only be selected by runtime class dispatch.
    pub runtime_only: bool,
}

/// One rejected method in a dispatch-site explanation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DispatchMethodRejection {
    /// Method id.
    pub method: sem::MethodId,
    /// Stable method definition id.
    pub definition: DefinitionId,
    /// Method specializer class.
    pub specializer: sem::ClassId,
    /// Method specializers in generic parameter order.
    pub specializers: Vec<sem::MethodSpecializer>,
    /// Stable rejection reason.
    pub reason: String,
}

/// Inspectable record for one semantic generic call site.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DispatchSiteRecord {
    /// Friendly selector such as `dispatch:d0`.
    pub id: String,
    /// Stable backing key derived from source, owner, call-site, and generic.
    pub key: DispatchSiteKey,
    /// Zero-based dispatch-site index in module traversal order.
    pub index: usize,
    /// Enclosing function, method, or constant.
    pub owner: DispatchSiteOwner,
    /// Check site of the generic call within its owner; the owner's
    /// definition and this site name the call, as typing decisions do.
    pub site: sem::SiteId,
    /// Source span for the semantic generic call.
    pub span: Span,
    /// Generic function id.
    pub generic: sem::GenericFunctionId,
    /// Stable generic definition id.
    pub generic_definition: DefinitionId,
    /// Static kind of the first dispatch argument, when present.
    pub static_argument_kind: Option<sem::ValueKind>,
    /// Static kind of each dispatch argument.
    pub static_argument_kinds: Vec<sem::ValueKind>,
    /// Exact runtime class of the first dispatch argument, when its flow
    /// type has one.
    pub exact_static_class: Option<sem::ClassId>,
    /// Exact runtime class of each dispatch argument, when its flow type
    /// has one: the operand types of the typing decision at the same owner
    /// and site, so the record and the decision never disagree.
    pub exact_static_classes: Vec<Option<sem::ClassId>>,
    /// Whether the runtime class is still needed to choose the method.
    pub runtime_needed: bool,
    /// Statically selected method, when known.
    pub selected_method: Option<sem::MethodId>,
    /// Applicable methods in dispatcher specificity order.
    pub applicable: Vec<DispatchMethodCandidate>,
    /// Rejected methods and reasons.
    pub rejected: Vec<DispatchMethodRejection>,
    /// Lowered dispatcher function name.
    pub lowered_dispatcher: String,
    /// The tape link the send calls its method through, such as
    /// `area(<circle>)`, when typing selected the method and lowering
    /// devirtualized the send; `None` when the runtime selects it.
    pub link: Option<String>,
    /// Related query artifact reports.
    pub related_artifacts: Vec<ArtifactReport>,
}

pub(super) fn collect_dispatch_sites(artifacts: &SessionArtifacts) -> Vec<DispatchSiteRecord> {
    let mut sites = Vec::new();
    for function in &artifacts.sem.functions {
        let owner = DispatchSiteOwner {
            kind: DispatchSiteOwnerKind::Function,
            definition: function.definition,
            name: function.name.clone(),
        };
        collect_dispatch_sites_in_block(artifacts, &owner, &function.body, &mut sites);
    }
    for method in &artifacts.sem.methods {
        let generic_name = artifacts
            .sem
            .generics
            .get(method.generic.0 as usize)
            .map_or("<?>", |generic| generic.name.as_str());
        let owner = DispatchSiteOwner {
            kind: DispatchSiteOwnerKind::Method,
            definition: method.definition,
            name: format!(
                "{generic_name}{}",
                sem_specializer_vector_label(&artifacts.sem, &method.specializers)
            ),
        };
        collect_dispatch_sites_in_block(artifacts, &owner, &method.body, &mut sites);
    }
    // A constant's initializer and a slot's default run as code of their
    // own, whose calls are numbered in the constant or the slot.
    for constant in &artifacts.sem.constants {
        let owner = DispatchSiteOwner {
            kind: DispatchSiteOwnerKind::Constant,
            definition: constant.definition,
            name: constant.name.clone(),
        };
        collect_dispatch_sites_in_expr(artifacts, &owner, &constant.value, &mut sites);
    }
    for class in &artifacts.sem.classes {
        for slot in &class.direct_slots {
            let Some(initializer) = &slot.initializer else {
                continue;
            };
            let owner = DispatchSiteOwner {
                kind: DispatchSiteOwnerKind::Slot,
                definition: slot.definition,
                name: format!("{}.{}", class.name, slot.name),
            };
            collect_dispatch_sites_in_expr(artifacts, &owner, &initializer.value, &mut sites);
        }
    }
    sites
}

pub(super) fn collect_dispatch_sites_in_block(
    artifacts: &SessionArtifacts,
    owner: &DispatchSiteOwner,
    block: &sem::Block,
    sites: &mut Vec<DispatchSiteRecord>,
) {
    block.for_each_expr(|expr| collect_dispatch_sites_in_expr(artifacts, owner, expr, sites));
}

pub(super) fn collect_dispatch_sites_in_expr(
    artifacts: &SessionArtifacts,
    owner: &DispatchSiteOwner,
    expr: &sem::Expr,
    sites: &mut Vec<DispatchSiteRecord>,
) {
    match expr {
        // A closure's calls belong to the definition that contains it,
        // which numbers their check sites.
        sem::Expr::Closure { closure, .. } => {
            if let Some(closure) = artifacts.sem.closures.get(closure.0 as usize) {
                collect_dispatch_sites_in_block(artifacts, owner, &closure.body, sites);
            }
        }
        sem::Expr::DirectCall { args, .. } | sem::Expr::HostCall { args, .. } => {
            for arg in args {
                collect_dispatch_sites_in_expr(artifacts, owner, arg, sites);
            }
        }
        sem::Expr::CallableCall { callable, args, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, callable, sites);
            for arg in args {
                collect_dispatch_sites_in_expr(artifacts, owner, arg, sites);
            }
        }
        sem::Expr::GenericCall {
            generic,
            args,
            span,
            site,
        } => {
            let record = make_dispatch_site(
                artifacts,
                owner.clone(),
                *site,
                sites.len(),
                *generic,
                args,
                *span,
            );
            sites.push(record);
            for arg in args {
                collect_dispatch_sites_in_expr(artifacts, owner, arg, sites);
            }
        }
        sem::Expr::Signal { condition, .. }
        | sem::Expr::ClassOf {
            object: condition, ..
        } => {
            collect_dispatch_sites_in_expr(artifacts, owner, condition, sites);
        }
        sem::Expr::InstanceOf { value, .. }
        | sem::Expr::InstanceOfLimited { value, .. }
        | sem::Expr::Cast { value, .. }
        | sem::Expr::CheckUnion { value, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, value, sites);
        }
        sem::Expr::MakeObject { class, fields, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, class, sites);
            for field in fields {
                collect_dispatch_sites_in_expr(artifacts, owner, &field.value, sites);
            }
        }
        sem::Expr::MakeRuntimeClass {
            class,
            init_args,
            candidates,
            ..
        } => {
            collect_dispatch_sites_in_expr(artifacts, owner, class, sites);
            for arg in init_args {
                collect_dispatch_sites_in_expr(artifacts, owner, &arg.value, sites);
            }
            for field in candidates.iter().flat_map(|candidate| &candidate.defaults) {
                collect_dispatch_sites_in_expr(artifacts, owner, &field.value, sites);
            }
        }
        sem::Expr::AccessorCall { receiver, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, receiver, sites);
        }
        sem::Expr::SlotWrite {
            receiver, value, ..
        } => {
            collect_dispatch_sites_in_expr(artifacts, owner, receiver, sites);
            collect_dispatch_sites_in_expr(artifacts, owner, value, sites);
        }
        sem::Expr::AssignLocal { value, .. } | sem::Expr::AssignCapture { value, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, value, sites);
        }
        sem::Expr::Loop { test, body, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, test, sites);
            collect_dispatch_sites_in_block(artifacts, owner, body, sites);
        }
        sem::Expr::Negate { value, .. }
        | sem::Expr::Convert { value, .. }
        | sem::Expr::CheckRange { value, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, value, sites);
        }
        sem::Expr::FloatCall { args, .. } => {
            for arg in args {
                collect_dispatch_sites_in_expr(artifacts, owner, arg, sites);
            }
        }
        sem::Expr::Binary { lhs, rhs, .. }
        | sem::Expr::Compare { lhs, rhs, .. }
        | sem::Expr::MixedCompare { lhs, rhs, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, lhs, sites);
            collect_dispatch_sites_in_expr(artifacts, owner, rhs, sites);
        }
        sem::Expr::ValueEqual { lhs, rhs, .. } | sem::Expr::Identical { lhs, rhs, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, lhs, sites);
            collect_dispatch_sites_in_expr(artifacts, owner, rhs, sites);
        }
        sem::Expr::VectorLiteral { elements, .. }
        | sem::Expr::Values {
            values: elements, ..
        } => {
            for element in elements {
                collect_dispatch_sites_in_expr(artifacts, owner, element, sites);
            }
        }
        sem::Expr::IntrinsicCall { args, .. } => {
            for arg in args {
                collect_dispatch_sites_in_expr(artifacts, owner, arg, sites);
            }
        }
        sem::Expr::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            collect_dispatch_sites_in_expr(artifacts, owner, condition, sites);
            collect_dispatch_sites_in_expr(artifacts, owner, then_branch, sites);
            collect_dispatch_sites_in_expr(artifacts, owner, else_branch, sites);
        }
        sem::Expr::Discard { value, .. } => {
            collect_dispatch_sites_in_expr(artifacts, owner, value, sites);
        }
        sem::Expr::Handle { body, restart, .. } => {
            if let Some(guard) = &restart.guard {
                collect_dispatch_sites_in_expr(artifacts, owner, guard, sites);
            }
            collect_dispatch_sites_in_expr(artifacts, owner, body, sites);
            collect_dispatch_sites_in_expr(artifacts, owner, &restart.body, sites);
        }
        sem::Expr::Block { body, cleanup, .. } => {
            collect_dispatch_sites_in_block(artifacts, owner, body, sites);
            if let Some(cleanup) = cleanup {
                collect_dispatch_sites_in_block(artifacts, owner, cleanup, sites);
            }
        }
        sem::Expr::ConstI64 { .. }
        | sem::Expr::ConstF64 { .. }
        | sem::Expr::Const32 { .. }
        | sem::Expr::ConstBool { .. }
        | sem::Expr::ConstChar { .. }
        | sem::Expr::StringLiteral { .. }
        | sem::Expr::SymbolLiteral { .. }
        | sem::Expr::Local { .. }
        | sem::Expr::Capture { .. }
        | sem::Expr::ConstantRef { .. }
        | sem::Expr::SlotDefault { .. }
        | sem::Expr::ClassObject { .. }
        | sem::Expr::TypeObject { .. }
        | sem::Expr::KnownCallable { .. }
        | sem::Expr::GenericFunctionObject { .. }
        | sem::Expr::Error { .. } => {}
    }
}

pub(super) fn make_dispatch_site(
    artifacts: &SessionArtifacts,
    owner: DispatchSiteOwner,
    site: sem::SiteId,
    global_index: usize,
    generic_id: sem::GenericFunctionId,
    args: &[sem::Expr],
    span: Span,
) -> DispatchSiteRecord {
    let module = &artifacts.sem;
    let generic_definition = module.generics.get(generic_id.0 as usize).map_or(
        DefinitionId::new(module.source_file, DefinitionKind::Generic, "<missing>", ""),
        |generic| generic.definition,
    );
    let static_argument_kinds = args
        .iter()
        .map(|arg| module.expr_kind(arg))
        .collect::<Vec<_>>();
    // The typing decision at the same owner and site is the one source of
    // argument types: an argument has an exact class only when its flow type
    // has one. Without a decision (typing blocked by semantic errors), no
    // class is known statically.
    let exact_static_classes = artifacts
        .typing
        .decision(owner.definition, site)
        .filter(|decision| decision.check == typing::TypingCheck::Dispatch)
        .map_or_else(
            || alloc::vec![None; args.len()],
            |decision| {
                decision
                    .actual
                    .iter()
                    .map(|ty| ty.exact_class(module))
                    .collect()
            },
        );
    let static_argument_kind = static_argument_kinds.first().copied();
    let exact_static_class = exact_static_classes.first().copied().flatten();
    let runtime_needed = exact_static_classes.iter().any(Option::is_none)
        && static_argument_kinds.iter().any(|kind| {
            matches!(kind, sem::ValueKind::Any) || module.value_kind_class(*kind).is_some()
        });
    let (applicable, rejected, selected_method) = dispatch_site_methods(
        artifacts,
        generic_id,
        &static_argument_kinds,
        &exact_static_classes,
    );
    let lowered_dispatcher = module.generics.get(generic_id.0 as usize).map_or_else(
        || format!("g{}#dispatch", generic_id.0),
        |generic| format!("{}#dispatch", generic.name),
    );
    let linked = artifacts.lowered.as_ref().is_some_and(|lowered| {
        lowered.check_codegen(owner.definition, site) == lower::CheckCodegen::Linked
    });
    // A linked send calls the link of the method typing selected.
    let link = artifacts
        .tape
        .as_ref()
        .filter(|_| linked)
        .zip(selected_method)
        .and_then(|(tape, method)| {
            tape.program()
                .program()
                .link_name(interloko_runtime::code::method_link(method))
                .map(String::from)
        });
    DispatchSiteRecord {
        id: format!("dispatch:d{global_index}"),
        key: dispatch_site_key(
            artifacts.source.id,
            owner.definition,
            site,
            generic_definition,
        ),
        index: global_index,
        owner,
        site,
        span,
        generic: generic_id,
        generic_definition,
        static_argument_kind,
        static_argument_kinds,
        exact_static_class,
        exact_static_classes,
        runtime_needed,
        selected_method,
        applicable,
        rejected,
        lowered_dispatcher,
        link,
        related_artifacts: dispatch_site_artifacts(artifacts, generic_id),
    }
}

pub(super) fn dispatch_site_key(
    source: SourceFileId,
    owner: DefinitionId,
    site: sem::SiteId,
    generic: DefinitionId,
) -> DispatchSiteKey {
    let mut builder = StableIdBuilder::new(0x4341_4952_4453_5054);
    builder.mix_u64(source.raw());
    builder.mix_u64(owner.raw());
    builder.mix_u64(u64::from(site.0));
    builder.mix_u64(generic.raw());
    DispatchSiteKey(builder.finish())
}

pub(super) fn dispatch_site_methods(
    artifacts: &SessionArtifacts,
    generic_id: sem::GenericFunctionId,
    static_kinds: &[sem::ValueKind],
    exact_classes: &[Option<sem::ClassId>],
) -> (
    Vec<DispatchMethodCandidate>,
    Vec<DispatchMethodRejection>,
    Option<sem::MethodId>,
) {
    let module = &artifacts.sem;
    let methods = dispatch_methods(module, generic_id);
    let exact_tuple = exact_classes.iter().copied().collect::<Option<Vec<_>>>();

    if let (Some(actuals), Some(lowered)) = (exact_tuple.as_ref(), artifacts.lowered.as_ref())
        && let Ok(lookup) = lowered.runtime.dispatch_lookup(generic_id, actuals)
    {
        return dispatch_site_methods_from_runtime_lookup(module, lookup);
    }

    let mut applicable = Vec::new();
    let mut rejected = Vec::new();
    let selected_method = exact_tuple.as_ref().and_then(|actuals| {
        match module.select_method_for_classes(generic_id, actuals) {
            sem::MethodSelection::Selected(method) => Some(method),
            sem::MethodSelection::None | sem::MethodSelection::Ambiguous => None,
        }
    });

    for method in methods {
        if let Some(actuals) = &exact_tuple {
            if module.method_applies_to_classes(method, actuals) {
                applicable.push(DispatchMethodCandidate {
                    method: method.id,
                    definition: method.definition,
                    specializer: method.specializer,
                    specializers: method.specializers.clone(),
                    distance: first_specializer_distance(module, method, actuals),
                    distances: specializer_distances(module, method, actuals),
                    selected: selected_method == Some(method.id),
                    runtime_only: false,
                });
            } else {
                rejected.push(DispatchMethodRejection {
                    method: method.id,
                    definition: method.definition,
                    specializer: method.specializer,
                    specializers: method.specializers.clone(),
                    reason: exact_tuple_rejection_reason(module, actuals, method),
                });
            }
            continue;
        }

        if method_may_apply_to_static_kinds(module, method, static_kinds) {
            applicable.push(DispatchMethodCandidate {
                method: method.id,
                definition: method.definition,
                specializer: method.specializer,
                specializers: method.specializers.clone(),
                distance: None,
                distances: Vec::new(),
                selected: false,
                runtime_only: true,
            });
        } else {
            rejected.push(DispatchMethodRejection {
                method: method.id,
                definition: method.definition,
                specializer: method.specializer,
                specializers: method.specializers.clone(),
                reason: static_tuple_rejection_reason(module, static_kinds, method),
            });
        }
    }

    (applicable, rejected, selected_method)
}

pub(super) fn dispatch_site_methods_from_runtime_lookup(
    module: &sem::Module,
    lookup: runtime::RuntimeDispatchLookup,
) -> (
    Vec<DispatchMethodCandidate>,
    Vec<DispatchMethodRejection>,
    Option<sem::MethodId>,
) {
    let selected_method = lookup.selected_method();
    let applicable = lookup
        .applicable
        .into_iter()
        .filter_map(|candidate| {
            let method = module.methods.get(candidate.method.0 as usize)?;
            Some(DispatchMethodCandidate {
                method: candidate.method,
                definition: method.definition,
                specializer: method.specializer,
                specializers: method.specializers.clone(),
                distance: candidate.distances.first().copied(),
                distances: candidate.distances.into_iter().map(Some).collect(),
                selected: candidate.selected,
                runtime_only: false,
            })
        })
        .collect();
    let rejected = lookup
        .rejected
        .into_iter()
        .filter_map(|rejected| {
            let method = module.methods.get(rejected.method.0 as usize)?;
            Some(DispatchMethodRejection {
                method: rejected.method,
                definition: method.definition,
                specializer: method.specializer,
                specializers: method.specializers.clone(),
                reason: runtime_dispatch_rejection_reason_label(module, rejected.reason),
            })
        })
        .collect();
    (applicable, rejected, selected_method)
}

pub(super) fn runtime_dispatch_rejection_reason_label(
    module: &sem::Module,
    reason: runtime::RuntimeDispatchRejectionReason,
) -> String {
    match reason {
        runtime::RuntimeDispatchRejectionReason::ArityMismatch { expected, actual } => {
            format!("arity mismatch: expected {expected} argument(s), got {actual}")
        }
        runtime::RuntimeDispatchRejectionReason::MissingSpecializer { argument } => {
            format!("argument {} has no runtime specializer", argument + 1)
        }
        runtime::RuntimeDispatchRejectionReason::ArgumentNotInstance {
            argument,
            actual,
            specializer,
        } => format!(
            "argument {} {}",
            argument + 1,
            exact_class_rejection_reason(module, actual, specializer)
        ),
    }
}

pub(super) fn first_specializer_distance(
    module: &sem::Module,
    method: &sem::Method,
    actuals: &[sem::ClassId],
) -> Option<usize> {
    method
        .specializers
        .first()
        .copied()
        .flatten()
        .zip(actuals.first().copied())
        .and_then(|(specializer, actual)| module.inheritance_distance(actual, specializer))
}

pub(super) fn specializer_distances(
    module: &sem::Module,
    method: &sem::Method,
    actuals: &[sem::ClassId],
) -> Vec<Option<usize>> {
    method
        .specializers
        .iter()
        .zip(actuals)
        .map(|(specializer, actual)| {
            specializer.and_then(|specializer| module.inheritance_distance(*actual, specializer))
        })
        .collect()
}

pub(super) fn method_may_apply_to_static_kinds(
    module: &sem::Module,
    method: &sem::Method,
    static_kinds: &[sem::ValueKind],
) -> bool {
    method.specializers.len() == static_kinds.len()
        && method
            .specializers
            .iter()
            .zip(static_kinds)
            .all(|(specializer, kind)| {
                let Some(specializer) = specializer else {
                    return true;
                };
                match *kind {
                    sem::ValueKind::Any | sem::ValueKind::Error => true,
                    kind => module.value_kind_class(kind).is_some_and(|static_class| {
                        classes_overlap(module, static_class, *specializer)
                    }),
                }
            })
}

pub(super) fn exact_class_rejection_reason(
    module: &sem::Module,
    actual: sem::ClassId,
    specializer: sem::ClassId,
) -> String {
    if module.is_same_or_subclass(specializer, actual) {
        format!(
            "requires subclass {} but exact class is {}",
            class_label(module, specializer),
            class_label(module, actual)
        )
    } else {
        format!("disjoint from exact class {}", class_label(module, actual))
    }
}

pub(super) fn exact_tuple_rejection_reason(
    module: &sem::Module,
    actuals: &[sem::ClassId],
    method: &sem::Method,
) -> String {
    method
        .specializers
        .iter()
        .zip(actuals)
        .enumerate()
        .find_map(|(index, (specializer, actual))| {
            let specializer = (*specializer)?;
            (!module.is_same_or_subclass(*actual, specializer)).then(|| {
                format!(
                    "argument {} {}",
                    index + 1,
                    exact_class_rejection_reason(module, *actual, specializer)
                )
            })
        })
        .unwrap_or_else(|| "not applicable to exact argument tuple".into())
}

pub(super) fn static_tuple_rejection_reason(
    module: &sem::Module,
    static_kinds: &[sem::ValueKind],
    method: &sem::Method,
) -> String {
    method
        .specializers
        .iter()
        .zip(static_kinds)
        .enumerate()
        .find_map(|(index, (specializer, kind))| {
            let specializer = (*specializer)?;
            match *kind {
                sem::ValueKind::Any | sem::ValueKind::Error => None,
                kind => {
                    let static_class = module.value_kind_class(kind)?;
                    (!classes_overlap(module, static_class, specializer)).then(|| {
                        format!(
                            "argument {} disjoint from static argument {}",
                            index + 1,
                            class_label(module, static_class)
                        )
                    })
                }
            }
        })
        .unwrap_or_else(|| "contract mismatch: dispatch argument tuple".into())
}

pub(super) fn classes_overlap(
    module: &sem::Module,
    left: sem::ClassId,
    right: sem::ClassId,
) -> bool {
    module.is_same_or_subclass(left, right) || module.is_same_or_subclass(right, left)
}

pub(super) fn dispatch_site_artifacts(
    artifacts: &SessionArtifacts,
    generic_id: sem::GenericFunctionId,
) -> Vec<ArtifactReport> {
    let mut reports = Vec::new();
    for method in artifacts
        .sem
        .methods
        .iter()
        .filter(|method| method.generic == generic_id)
    {
        push_artifact_report(
            &mut reports,
            artifacts,
            QueryArtifact::MethodLookup(method.definition),
        );
    }
    if let Some(generic) = artifacts.sem.generics.get(generic_id.0 as usize) {
        push_artifact_report(
            &mut reports,
            artifacts,
            QueryArtifact::GenericDispatcher(generic.definition),
        );
    }
    push_artifact_report(&mut reports, artifacts, QueryArtifact::LoweredModule);
    push_artifact_report(&mut reports, artifacts, QueryArtifact::TapeProgram);
    reports
}

pub(super) fn push_artifact_report(
    reports: &mut Vec<ArtifactReport>,
    artifacts: &SessionArtifacts,
    artifact: QueryArtifact,
) {
    let key = artifacts.invalidation.key_for(artifact);
    if reports.iter().all(|report| report.key != key) {
        reports.push(ArtifactReport { artifact, key });
    }
}

pub(super) fn dump_dispatch_sites(artifacts: &SessionArtifacts) -> String {
    let sites = artifacts.dispatch_sites();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "dispatch sites for {} ({})",
        artifacts.source.name, artifacts.source.id
    );
    if sites.is_empty() {
        out.push_str("  none\n");
        return out;
    }
    for site in &sites {
        let generic = generic_label(&artifacts.sem, site.generic);
        let static_kinds = sem_kind_vector_label(&artifacts.sem, &site.static_argument_kinds);
        let selected = site.selected_method.map_or_else(
            || "runtime".into(),
            |method| method_label(&artifacts.sem, method),
        );
        let _ = writeln!(
            out,
            "  {} key={} owner={} {} span={}..{} generic={} static-args={} runtime-needed={} selected={} send={}",
            site.id,
            site.key,
            site.owner.kind.as_str(),
            site.owner.name,
            site.span.start,
            site.span.end,
            generic,
            static_kinds,
            site.runtime_needed,
            selected,
            send_label(site)
        );
    }
    out
}

/// How a dispatch site's generated code sends: through its tape link, or by
/// asking the runtime.
pub(super) fn send_label(site: &DispatchSiteRecord) -> String {
    site.link
        .as_ref()
        .map_or_else(|| "dynamic".into(), |link| format!("linked:{link}"))
}

pub(super) fn explain_dispatch_site(
    artifacts: &SessionArtifacts,
    site: &DispatchSiteRecord,
) -> String {
    let module = &artifacts.sem;
    let mut out = String::new();
    let _ = writeln!(out, "dispatch {}", site.id);
    let _ = writeln!(out, "  key: {}", site.key);
    let _ = writeln!(
        out,
        "  owner: {} {} definition={} site={}",
        site.owner.kind.as_str(),
        site.owner.name,
        site.owner.definition,
        site.site
    );
    let _ = writeln!(
        out,
        "  source: {} span={}..{}",
        artifacts.source.name, site.span.start, site.span.end
    );
    let _ = writeln!(
        out,
        "  generic: {} definition={} contract={}",
        generic_label(module, site.generic),
        site.generic_definition,
        generic_contract_label(module, site.generic)
    );
    let static_kinds = sem_kind_vector_label(module, &site.static_argument_kinds);
    let exact_classes = exact_class_vector_label(module, &site.exact_static_classes);
    let selected = site.selected_method.map_or_else(
        || "runtime-needed".into(),
        |method| method_label(module, method),
    );
    let _ = writeln!(out, "  arguments:");
    let _ = writeln!(out, "    static-kinds: {static_kinds}");
    let _ = writeln!(out, "    exact-classes: {exact_classes}");
    let _ = writeln!(out, "    runtime-needed: {}", site.runtime_needed);
    let _ = writeln!(out, "    selected: {selected}");
    let _ = writeln!(out, "  applicable methods:");
    if site.applicable.is_empty() {
        out.push_str("    none\n");
    } else {
        for candidate in &site.applicable {
            let selection = if candidate.selected {
                "selected"
            } else if candidate.runtime_only {
                "runtime-only"
            } else {
                "shadowed"
            };
            let distance = distance_vector_label(&candidate.distances);
            let _ = writeln!(
                out,
                "    {} definition={} specializers={} distances={} {}",
                method_label(module, candidate.method),
                candidate.definition,
                sem_specializer_vector_label(module, &candidate.specializers),
                distance,
                selection
            );
        }
    }
    let _ = writeln!(out, "  rejected methods:");
    if site.rejected.is_empty() {
        out.push_str("    none\n");
    } else {
        for rejected in &site.rejected {
            let _ = writeln!(
                out,
                "    {} definition={} specializers={} reason={}",
                method_label(module, rejected.method),
                rejected.definition,
                sem_specializer_vector_label(module, &rejected.specializers),
                rejected.reason
            );
        }
    }
    let _ = writeln!(out, "  lowering:");
    let _ = writeln!(out, "    dispatcher: {}", site.lowered_dispatcher);
    match &site.link {
        Some(link) => {
            let _ = writeln!(
                out,
                "    send: linked through link {link}, which calls the selected method and is \
                 repointed at the newest code's selection when a run installs a unit"
            );
        }
        None => {
            let _ = writeln!(
                out,
                "    send: dynamic; the runtime selects the method on every call"
            );
        }
    }
    let _ = writeln!(out, "    order:");
    for method in dispatch_methods(module, site.generic) {
        let _ = writeln!(
            out,
            "      {} specializers={} applies-to={}",
            method_label(module, method.id),
            sem_specializer_vector_label(module, &method.specializers),
            sem_dispatch_applicability_vector_label(module, &method.specializers)
        );
    }
    let _ = writeln!(out, "  related artifacts:");
    for report in &site.related_artifacts {
        let _ = writeln!(
            out,
            "    {} {}",
            report.key,
            artifact_label(report.artifact)
        );
    }
    out
}

pub(super) fn class_label(module: &sem::Module, class_id: sem::ClassId) -> String {
    module.classes.get(class_id.0 as usize).map_or_else(
        || format!("c{}:<missing>", class_id.0),
        |class| format!("c{}:{}", class.id.0, class.name),
    )
}

pub(super) fn generic_label(module: &sem::Module, generic_id: sem::GenericFunctionId) -> String {
    module.generics.get(generic_id.0 as usize).map_or_else(
        || format!("g{}:<missing>", generic_id.0),
        |generic| format!("g{}:{}", generic.id.0, generic.name),
    )
}

pub(super) fn method_label(module: &sem::Module, method_id: sem::MethodId) -> String {
    module.methods.get(method_id.0 as usize).map_or_else(
        || format!("m{}:<missing>", method_id.0),
        |method| {
            let generic = module
                .generics
                .get(method.generic.0 as usize)
                .map_or("<?>", |generic| generic.name.as_str());
            format!(
                "m{}:{}{}",
                method.id.0,
                generic,
                sem_specializer_vector_label(module, &method.specializers)
            )
        },
    )
}

pub(super) fn generic_contract_label(
    module: &sem::Module,
    generic_id: sem::GenericFunctionId,
) -> String {
    module.generics.get(generic_id.0 as usize).map_or_else(
        || "missing".into(),
        |generic| {
            let params = generic
                .params
                .iter()
                .zip(&generic.param_kinds)
                .zip(&generic.param_ranges)
                .map(|((name, kind), range)| match (kind, range) {
                    (Some(_), Some(range)) => {
                        format!("{name}:{}", sem::limited_type_name(*range))
                    }
                    (Some(kind), None) => format!("{name}:{}", sem_kind_label(module, *kind)),
                    (None, _) => format!("{name}:untyped"),
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{}({params}) -> {}",
                generic.name,
                sem_kind_list_label(module, &generic.result_kinds)
            )
        },
    )
}

pub(super) fn dispatch_methods(
    module: &sem::Module,
    generic: sem::GenericFunctionId,
) -> Vec<&sem::Method> {
    let mut methods = module
        .methods
        .iter()
        .filter(|method| method.generic == generic)
        .collect::<Vec<_>>();
    methods.sort_by(|left, right| {
        if module.method_more_specific(left, right) {
            core::cmp::Ordering::Less
        } else if module.method_more_specific(right, left) {
            core::cmp::Ordering::Greater
        } else {
            left.id.0.cmp(&right.id.0)
        }
    });
    methods
}

impl SessionArtifacts {
    /// Returns inspectable generic dispatch-site records in traversal order.
    #[must_use]
    pub fn dispatch_sites(&self) -> Vec<DispatchSiteRecord> {
        collect_dispatch_sites(self)
    }

    /// Returns one dispatch-site record by friendly selector id.
    #[must_use]
    pub fn dispatch_site(&self, id: &str) -> Option<DispatchSiteRecord> {
        self.dispatch_sites().into_iter().find(|site| site.id == id)
    }

    /// Dumps a compact list of generic dispatch sites.
    #[must_use]
    pub fn dump_dispatch_sites(&self) -> String {
        dump_dispatch_sites(self)
    }

    /// Explains one generic dispatch site by friendly selector id.
    #[must_use]
    pub fn explain_dispatch_site(&self, id: &str) -> Option<String> {
        self.dispatch_site(id)
            .map(|site| explain_dispatch_site(self, &site))
    }
}
