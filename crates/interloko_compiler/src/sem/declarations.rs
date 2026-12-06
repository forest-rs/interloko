//! Module-level symbol collection, class finalization, and open-result inference.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::ast;
use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticCode};
use crate::identity::{DefinitionId, DefinitionKind};
use crate::promotion;
use crate::syntax::Span;
use interloko_model::sealing::Sealing;
use interloko_model::types::TypeNames;

use super::*;

pub(super) fn slot_setter_name(slot_name: &str) -> String {
    format!("{slot_name}-setter")
}

/// The built-in generic an operator's name, written `\+` as a value,
/// names: the one its operands send to when they are not all numbers
/// typing knows. Unary `-` is `negative`, so `\-` is subtraction.
pub(super) fn operator_generic(name: &str) -> Option<promotion::NumericOperator> {
    use promotion::NumericOperator::{Arithmetic, Compare};
    [
        Arithmetic(BinaryOp::Add),
        Arithmetic(BinaryOp::Sub),
        Arithmetic(BinaryOp::Mul),
        Arithmetic(BinaryOp::Div),
        Arithmetic(BinaryOp::Pow),
        Compare(CompareOp::Eq),
        Compare(CompareOp::Lt),
        Compare(CompareOp::Le),
        Compare(CompareOp::Gt),
        Compare(CompareOp::Ge),
    ]
    .into_iter()
    .find(|operator| operator.name() == name)
}

/// Whether `specializer` names a class that did not resolve: the
/// placeholder a method's parameter takes after its type was reported, so
/// later checks of the method stay quiet rather than cascade.
pub(super) const fn is_unresolved_specializer(specializer: MethodSpecializer) -> bool {
    matches!(specializer, Some(ClassId(u32::MAX)))
}

/// Reports each method a program adds to a built-in collection generic that
/// would override a kernel method ([`GenericFunctionOrigin::admits_method`]).
pub(super) fn check_collection_method_overrides(module: &mut Module) {
    let mut diagnostics = Vec::new();
    for method in &module.methods {
        let Some(generic) = module.generics.get(method.generic.0 as usize) else {
            continue;
        };
        let index = match generic.origin {
            GenericFunctionOrigin::Collection { function }
                if method.origin != (MethodOrigin::Collection { function }) =>
            {
                function.collection_index()
            }
            GenericFunctionOrigin::BuiltIn { .. } if method.origin != MethodOrigin::BuiltIn => 0,
            _ => continue,
        };
        if generic.origin.admits_method(module, &method.specializers) {
            continue;
        }
        let mut class = String::new();
        if let Some(specializer) = method.specializers.get(index).copied().flatten() {
            let _ = module.write_class(&mut class, specializer);
        }
        let code = if matches!(generic.origin, GenericFunctionOrigin::BuiltIn { .. })
            && module.specializes_on_kernel_classes(&method.specializers)
        {
            DiagnosticCode::BuiltInMethodOnKernelClass
        } else {
            DiagnosticCode::CollectionMethodOverridesKernel
        };
        diagnostics.push(
            Diagnostic::error(method.span, code)
                .with_arg(DiagnosticArg::text("function", generic.name.clone()))
                .with_arg(DiagnosticArg::text("class", class)),
        );
    }
    module.diagnostics.extend(diagnostics);
}

/// Reports each method of a slot's getter generic that would override a
/// slot's getter: one specialized on a class declaring the slot, or on a
/// subclass. Getters are sealed over their slots' classes, so a read of a
/// receiver of known class reads the slot directly
/// ([`GenericFunctionOrigin::SlotGetter`]).
pub(super) fn check_slot_getter_overrides(module: &mut Module) {
    let mut diagnostics = Vec::new();
    for method in &module.methods {
        if matches!(method.origin, MethodOrigin::SlotGetter { .. }) {
            continue;
        }
        let Some(class) = module.slot_getter_overridden(method.generic, &method.specializers)
        else {
            continue;
        };
        let (mut generic, mut owner) = (String::new(), String::new());
        let _ = module.write_generic(&mut generic, method.generic);
        let _ = module.write_class(&mut owner, class);
        diagnostics.push(
            Diagnostic::error(method.span, DiagnosticCode::MethodOverridesSlotGetter)
                .with_arg(DiagnosticArg::text("generic", generic))
                .with_arg(DiagnosticArg::text("class", owner)),
        );
    }
    module.diagnostics.extend(diagnostics);
}

/// Whether a slot default `value` is a literal, cheap and the same wherever
/// it is computed, which each `make` computes in place: a number, boolean,
/// symbol, metaobject, known function or constant, or check-free float
/// arithmetic over them, and the range check a limited slot puts on one.
/// Any other default runs as code of its own.
pub(super) fn default_inlines(value: &Expr) -> bool {
    match value {
        Expr::CheckRange {
            value,
            explicit: false,
            ..
        } => default_inlines(value),
        Expr::ConstI64 { .. }
        | Expr::ConstF64 { .. }
        | Expr::Const32 { .. }
        | Expr::ConstBool { .. }
        | Expr::SymbolLiteral { .. }
        | Expr::ClassObject { .. }
        | Expr::TypeObject { .. }
        | Expr::GenericFunctionObject { .. }
        | Expr::KnownCallable { .. }
        | Expr::ConstantRef { .. } => true,
        Expr::Negate {
            value, site: None, ..
        } => default_inlines(value),
        Expr::Binary {
            lhs,
            rhs,
            site: None,
            ..
        }
        | Expr::Compare { lhs, rhs, .. } => default_inlines(lhs) && default_inlines(rhs),
        _ => false,
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum FinalizeState {
    Unvisited,
    Visiting,
    Done,
}

impl Lowering {
    pub(super) fn collect_host_functions(&mut self) {
        let declarations = self.host_registry.functions.clone();
        for (index, function) in declarations.into_iter().enumerate() {
            let id = HostFunctionId(u32::try_from(index).unwrap_or(u32::MAX));
            if self
                .host_functions
                .iter()
                .any(|candidate| candidate.name == function.name)
            {
                self.diagnostics.push(
                    Diagnostic::error(Span::default(), DiagnosticCode::DuplicateDefinition)
                        .with_arg(DiagnosticArg::text("kind", "host function"))
                        .with_arg(DiagnosticArg::text("name", function.name)),
                );
                continue;
            }
            let param_kinds = function
                .param_kinds
                .iter()
                .copied()
                .map(|kind| self.resolve_host_value_kind(kind))
                .collect();
            let result_kind = self.resolve_host_value_kind(function.result_kind);
            self.host_functions.push(ResolvedHostFunction {
                id,
                name: function.name,
                param_kinds,
                result_kind,
            });
        }
    }

    pub(super) fn resolve_host_value_kind(&self, kind: HostValueKind) -> ValueKind {
        match kind {
            HostValueKind::Integer => ValueKind::I64,
            HostValueKind::Float => ValueKind::F64,
            HostValueKind::I32 => ValueKind::I32,
            HostValueKind::U32 => ValueKind::U32,
            HostValueKind::SingleFloat => ValueKind::F32,
            HostValueKind::Boolean => ValueKind::Bool,
            HostValueKind::String => ValueKind::String(
                self.builtin_value_class(BuiltinValueClass::String)
                    .unwrap_or(ClassId(u32::MAX)),
            ),
        }
    }

    pub(super) fn check_host_function_conflicts(&mut self) {
        let conflicts = self
            .host_functions
            .iter()
            .filter(|host| {
                intrinsic_for_name(&host.name).is_some()
                    || self.functions.iter().any(|item| item.name == host.name)
                    || self
                        .generic_symbols
                        .iter()
                        .any(|item| item.name == host.name)
                    || self
                        .constant_symbols
                        .iter()
                        .any(|item| item.name == host.name)
                    || self.classes.iter().any(|class| {
                        class
                            .effective_slots
                            .iter()
                            .any(|slot| slot.accessor.name == host.name)
                    })
            })
            .map(|host| host.name.clone())
            .collect::<Vec<_>>();
        for name in conflicts {
            self.diagnostics.push(
                Diagnostic::error(Span::default(), DiagnosticCode::DuplicateDefinition)
                    .with_arg(DiagnosticArg::text("kind", "host function"))
                    .with_arg(DiagnosticArg::text("name", name)),
            );
        }
    }

    pub(super) fn collect_classes(&mut self, module: &ast::Module) {
        self.classes.push(Class {
            id: OBJECT_CLASS_ID,
            definition: DefinitionId::new(
                self.source_file,
                DefinitionKind::Class,
                "<object>",
                "object-root",
            ),
            name: "<object>".into(),
            origin: ClassOrigin::ObjectRoot,
            superclass: None,
            sealing: Sealing::Open,
            is_abstract: false,
            finalized: false,
            direct_slots: Vec::new(),
            effective_slots: Vec::new(),
            initialization_plan: InitializationPlan::default(),
            span: Span::default(),
        });

        for (index, class) in module.classes.iter().enumerate() {
            if let Some(previous) = self.classes.iter().find(|item| item.name == class.name) {
                self.diagnostics.push(
                    Diagnostic::error(class.span, DiagnosticCode::DuplicateDefinition)
                        .with_arg(DiagnosticArg::text("kind", "class"))
                        .with_arg(DiagnosticArg::text("name", class.name.clone()))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_start",
                            u64::try_from(previous.span.start).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_end",
                            u64::try_from(previous.span.end).unwrap_or(u64::MAX),
                        )),
                );
            }
            let class_id = ClassId(u32::try_from(index + 1).unwrap_or(u32::MAX));
            self.classes.push(Class {
                id: class_id,
                definition: class.definition,
                name: class.name.clone(),
                origin: ClassOrigin::Native,
                superclass: Some(OBJECT_CLASS_ID),
                sealing: class.sealing,
                is_abstract: class.is_abstract,
                finalized: false,
                direct_slots: Vec::new(),
                effective_slots: Vec::new(),
                initialization_plan: InitializationPlan::default(),
                span: class.span,
            });
        }

        for (class_index, class) in module.classes.iter().enumerate() {
            let lowered_class_index = class_index + 1;
            let class_id = ClassId(u32::try_from(lowered_class_index).unwrap_or(u32::MAX));
            let slots = class
                .slots
                .iter()
                .enumerate()
                .map(|(slot_index, slot)| {
                    let id = SlotId(u32::try_from(slot_index).unwrap_or(u32::MAX));
                    let resolved = self.resolve_function_type_detail(
                        slot.type_annotation.as_ref(),
                        ValueKind::Any,
                    );
                    let kind = resolved.kind;
                    Slot {
                        id,
                        definition: slot.definition,
                        name: slot.name.clone(),
                        type_name: slot
                            .type_annotation
                            .as_ref()
                            .map_or_else(|| "<object>".into(), ToString::to_string),
                        kind,
                        callable_signature: resolved.callable_signature,
                        range: resolved.range,
                        origin: SlotOrigin::Native,
                        accessor: Accessor {
                            definition: slot.definition,
                            name: slot.name.clone(),
                            class: class_id,
                            slot: id,
                            result_kind: kind,
                        },
                        init_keyword: slot
                            .init_keyword
                            .clone()
                            .unwrap_or_else(|| slot.name.clone()),
                        required_init_keyword: slot.required_init_keyword,
                        init_value: None,
                        initializer: None,
                        allocation: slot.allocation.into(),
                        mutability: slot.mutability.into(),
                        span: slot.span,
                    }
                })
                .collect::<Vec<_>>();
            self.check_duplicate_init_keywords(class, &slots);
            if let Some(lowered_class) = self.classes.get_mut(lowered_class_index) {
                lowered_class.direct_slots = slots;
            }
        }

        let host_classes = self.host_registry.classes.clone();
        for (host_index, host_class) in host_classes.iter().enumerate() {
            if let Some(previous) = self
                .classes
                .iter()
                .find(|item| item.name == host_class.name)
            {
                self.diagnostics.push(
                    Diagnostic::error(Span::default(), DiagnosticCode::HostClassConflict)
                        .with_arg(DiagnosticArg::text("class", host_class.name.clone()))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_start",
                            u64::try_from(previous.span.start).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_end",
                            u64::try_from(previous.span.end).unwrap_or(u64::MAX),
                        )),
                );
            }
            let class_id = ClassId(u32::try_from(self.classes.len()).unwrap_or(u32::MAX));
            let host_class_id = HostClassId(u32::try_from(host_index).unwrap_or(u32::MAX));
            let class_definition = DefinitionId::new(
                self.source_file,
                DefinitionKind::Class,
                &host_class.name,
                "host-backed",
            );
            let slots = host_class
                .slots
                .iter()
                .enumerate()
                .map(|(slot_index, host_slot)| {
                    let id = SlotId(u32::try_from(slot_index).unwrap_or(u32::MAX));
                    let host_slot_id = HostSlotId(u32::try_from(slot_index).unwrap_or(u32::MAX));
                    let definition = DefinitionId::new(
                        self.source_file,
                        DefinitionKind::Slot,
                        &host_slot.name,
                        &format!("host-backed:{}", host_class.name),
                    );
                    Slot {
                        id,
                        definition,
                        name: host_slot.name.clone(),
                        type_name: host_slot.type_name.clone(),
                        kind: host_slot.kind,
                        callable_signature: None,
                        range: None,
                        origin: SlotOrigin::HostBacked {
                            host_class: host_class_id,
                            host_slot: host_slot_id,
                        },
                        accessor: Accessor {
                            definition,
                            name: host_slot.name.clone(),
                            class: class_id,
                            slot: id,
                            result_kind: host_slot.kind,
                        },
                        init_keyword: host_slot.name.clone(),
                        required_init_keyword: false,
                        init_value: None,
                        initializer: None,
                        allocation: SlotAllocation::Instance,
                        mutability: SlotMutability::Mutable,
                        span: Span::default(),
                    }
                })
                .collect();
            self.classes.push(Class {
                id: class_id,
                definition: class_definition,
                name: host_class.name.clone(),
                origin: ClassOrigin::HostBacked {
                    host_class: host_class_id,
                },
                superclass: Some(OBJECT_CLASS_ID),
                sealing: Sealing::Open,
                is_abstract: false,
                finalized: false,
                direct_slots: slots,
                effective_slots: Vec::new(),
                initialization_plan: InitializationPlan::default(),
                span: Span::default(),
            });
        }

        self.collect_builtin_value_classes();
        self.collect_condition_classes();
        self.resolve_superclasses(module);
    }

    pub(super) fn collect_builtin_value_classes(&mut self) {
        for (kind, name) in BuiltinValueClass::ALL {
            if let Some(previous) = self.classes.iter().find(|item| item.name == *name) {
                self.diagnostics.push(
                    Diagnostic::error(previous.span, DiagnosticCode::DuplicateDefinition)
                        .with_arg(DiagnosticArg::text("kind", "class"))
                        .with_arg(DiagnosticArg::text("name", (*name).to_string()))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_start",
                            u64::try_from(previous.span.start).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_end",
                            u64::try_from(previous.span.end).unwrap_or(u64::MAX),
                        )),
                );
            }
            let class_id = ClassId(u32::try_from(self.classes.len()).unwrap_or(u32::MAX));
            self.classes.push(Class {
                id: class_id,
                definition: DefinitionId::new(
                    self.source_file,
                    DefinitionKind::Class,
                    name,
                    "builtin-value",
                ),
                name: (*name).to_string(),
                origin: ClassOrigin::BuiltinValue { kind: *kind },
                superclass: Some(OBJECT_CLASS_ID),
                // No source class can inherit from a built-in class, so a
                // concrete one's direct subclasses are the built-in ones it
                // has. Saying so for `<vector>`, which `<stretchy-vector>`
                // extends, lets typing resolve a send on a `<vector>` to the
                // kernel method both share; every other concrete built-in
                // is a leaf, closed already. `<list>` is Dylan's sealed
                // abstract class, exactly a `<pair>` or the empty list, so
                // typing reads it as those two pieces.
                sealing: if (!kind.is_abstract()
                    && BuiltinValueClass::ALL
                        .iter()
                        .any(|(other, _)| other.builtin_superclass() == Some(*kind)))
                    || *kind == BuiltinValueClass::List
                {
                    Sealing::Sealed
                } else {
                    Sealing::Open
                },
                // A `<list>` is always one of its two pieces: typing's cone
                // over it has no instances of its own.
                is_abstract: *kind == BuiltinValueClass::List,
                finalized: false,
                direct_slots: Vec::new(),
                effective_slots: Vec::new(),
                initialization_plan: InitializationPlan::default(),
                span: Span::default(),
            });
        }
        // `ALL` is in declaration order, not superclass order, so built-in
        // superclasses are linked once every built-in class exists.
        for (kind, _) in BuiltinValueClass::ALL {
            let (Some(class), Some(superclass)) = (
                self.builtin_value_class(*kind),
                kind.builtin_superclass()
                    .and_then(|parent| self.builtin_value_class(parent)),
            ) else {
                continue;
            };
            if let Some(class) = self.classes.get_mut(class.0 as usize) {
                class.superclass = Some(superclass);
            }
        }
    }

    /// Adds the kernel condition classes after the built-in value classes,
    /// so the ids of every other class stay as they were. Their slots are
    /// read-only, with required init keywords, so they add no setter
    /// generics.
    pub(super) fn collect_condition_classes(&mut self) {
        for condition in ConditionClass::ALL {
            let name = condition.name();
            if let Some(previous) = self.classes.iter().find(|item| item.name == name) {
                self.diagnostics.push(
                    Diagnostic::error(previous.span, DiagnosticCode::DuplicateDefinition)
                        .with_arg(DiagnosticArg::text("kind", "class"))
                        .with_arg(DiagnosticArg::text("name", name.to_string()))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_start",
                            u64::try_from(previous.span.start).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_end",
                            u64::try_from(previous.span.end).unwrap_or(u64::MAX),
                        )),
                );
            }
            let class_id = ClassId(u32::try_from(self.classes.len()).unwrap_or(u32::MAX));
            let superclass = match condition.superclass() {
                Some(parent) => self.condition_class(parent),
                None => Some(OBJECT_CLASS_ID),
            };
            let slots = condition
                .slots()
                .iter()
                .enumerate()
                .map(|(index, slot)| {
                    let id = SlotId(u32::try_from(index).unwrap_or(u32::MAX));
                    let definition = DefinitionId::new(
                        self.source_file,
                        DefinitionKind::Slot,
                        slot.name,
                        &format!("kernel:{name}"),
                    );
                    let kind = self.resolve_type_name(slot.type_name, false, Span::default());
                    Slot {
                        id,
                        definition,
                        name: slot.name.into(),
                        type_name: slot.type_name.into(),
                        kind,
                        callable_signature: None,
                        range: None,
                        origin: SlotOrigin::Native,
                        accessor: Accessor {
                            definition,
                            name: slot.name.into(),
                            class: class_id,
                            slot: id,
                            result_kind: kind,
                        },
                        init_keyword: slot.init_keyword.into(),
                        required_init_keyword: true,
                        init_value: None,
                        initializer: None,
                        allocation: SlotAllocation::Instance,
                        mutability: SlotMutability::Constant,
                        span: Span::default(),
                    }
                })
                .collect();
            self.classes.push(Class {
                id: class_id,
                definition: DefinitionId::new(
                    self.source_file,
                    DefinitionKind::Class,
                    name,
                    "kernel-condition",
                ),
                name: name.into(),
                origin: ClassOrigin::Condition { class: *condition },
                superclass,
                sealing: Sealing::Open,
                is_abstract: false,
                finalized: false,
                direct_slots: slots,
                effective_slots: Vec::new(),
                initialization_plan: InitializationPlan::default(),
                span: Span::default(),
            });
        }
    }

    /// The id of a kernel condition class. Source slot types resolve before
    /// the kernel classes are added after the built-in value classes, so
    /// until then the id is the one it will get.
    pub(super) fn condition_class(&self, condition: ConditionClass) -> Option<ClassId> {
        self.classes
            .iter()
            .find(|class| class.origin == ClassOrigin::Condition { class: condition })
            .map(|class| class.id)
            .or_else(|| {
                let builtin = self.builtin_value_class(BuiltinValueClass::ALL.last()?.0)?;
                let position = ConditionClass::ALL
                    .iter()
                    .position(|class| *class == condition)?;
                let index = usize::try_from(builtin.0).ok()?.checked_add(1 + position)?;
                Some(ClassId(u32::try_from(index).ok()?))
            })
    }

    pub(super) fn resolve_superclasses(&mut self, module: &ast::Module) {
        for (class_index, class) in module.classes.iter().enumerate() {
            let lowered_class_index = class_index + 1;
            let Some(superclass) = class.superclass.as_deref() else {
                continue;
            };
            if superclass == "<object>" {
                continue;
            }
            // `<sequence>` is the one built-in class a program extends: its
            // instances iterate through their own `size` and `element`.
            if matches!(superclass, "<integer>" | "<boolean>")
                || BuiltinValueClass::from_name(superclass)
                    .is_some_and(|class| class != BuiltinValueClass::Sequence)
            {
                self.diagnostics.push(
                    Diagnostic::error(
                        class.superclass_span,
                        DiagnosticCode::InvalidPrimitiveSuperclass,
                    )
                    .with_arg(DiagnosticArg::text("class", class.name.clone()))
                    .with_arg(DiagnosticArg::text("superclass", superclass)),
                );
                continue;
            }
            let Some((parent_id, parent_origin)) = self
                .classes
                .iter()
                .find(|candidate| candidate.name == superclass)
                .map(|parent| (parent.id, parent.origin))
            else {
                self.diagnostics.push(
                    Diagnostic::error(class.superclass_span, DiagnosticCode::UnresolvedSuperclass)
                        .with_arg(DiagnosticArg::text("superclass", superclass))
                        .with_arg(DiagnosticArg::text("class", class.name.clone())),
                );
                continue;
            };
            if matches!(parent_origin, ClassOrigin::HostBacked { .. }) {
                self.diagnostics.push(
                    Diagnostic::error(
                        class.superclass_span,
                        DiagnosticCode::InvalidHostBackedSuperclass,
                    )
                    .with_arg(DiagnosticArg::text("class", class.name.clone()))
                    .with_arg(DiagnosticArg::text("superclass", superclass)),
                );
                continue;
            }
            if let Some(lowered_class) = self.classes.get_mut(lowered_class_index) {
                lowered_class.superclass = Some(parent_id);
            }
        }
    }

    /// Gives every slot with a default its [`Expr::SlotDefault`], so class
    /// finalization and initialization plans see the default before
    /// [`Self::lower_slot_defaults`] lowers it, once methods are known.
    pub(super) fn mark_slot_defaults(&mut self, module: &ast::Module) {
        for (class_index, class) in module.classes.iter().enumerate() {
            let lowered_class_index = class_index + 1;
            for (slot_index, slot) in class.slots.iter().enumerate() {
                let Some(init_value) = slot.init.as_ref().map(|init| &init.value) else {
                    continue;
                };
                if let Some(lowered) = self
                    .classes
                    .get_mut(lowered_class_index)
                    .and_then(|class| class.direct_slots.get_mut(slot_index))
                {
                    lowered.init_value = Some(Expr::SlotDefault {
                        class: ClassId(u32::try_from(lowered_class_index).unwrap_or(u32::MAX)),
                        slot: SlotId(u32::try_from(slot_index).unwrap_or(u32::MAX)),
                        result_kind: lowered.kind,
                        callable_signature: lowered.callable_signature.clone(),
                        span: init_value.span(),
                    });
                }
            }
        }
    }

    /// Lowers every slot default and hands each class's effective slots the
    /// default their declaring slot now has.
    pub(super) fn lower_slot_defaults(&mut self, module: &ast::Module) {
        let mut lowered_values = Vec::new();
        for (class_index, class) in module.classes.iter().enumerate() {
            let lowered_class_index = class_index + 1;
            for (slot_index, slot) in class.slots.iter().enumerate() {
                let Some(init_value) = slot.init.as_ref().map(|init| &init.value) else {
                    continue;
                };
                let mut ctx = FunctionContext::new();
                let (slot_kind, slot_signature, slot_range) = self
                    .classes
                    .get(lowered_class_index)
                    .and_then(|class| class.direct_slots.get(slot_index))
                    .map_or((ValueKind::Error, None, None), |slot| {
                        (slot.kind, slot.callable_signature.clone(), slot.range)
                    });
                ctx.shared_names = ast::shared_local_names_in(init_value);
                let value = self
                    .lower_method_against(&mut ctx, init_value, slot_signature.as_ref())
                    .unwrap_or_else(|| self.lower_expr(&mut ctx, init_value));
                let value = adapt_literal(value, Some(core::slice::from_ref(&slot_kind)));
                let value = self.narrow(value, slot_kind, slot_signature.as_ref());
                self.diagnostics.extend(ctx.diagnostics);
                let value_kind = self.expr_kind(&value);
                if !self.kinds_match(slot_kind, value_kind) {
                    self.diagnostics.push(
                        Diagnostic::error(
                            init_value.span(),
                            DiagnosticCode::SlotDefaultTypeMismatch,
                        )
                        .with_arg(DiagnosticArg::text("slot", slot.name.clone()))
                        .with_arg(DiagnosticArg::text("expected", self.kind_name(slot_kind)))
                        .with_arg(DiagnosticArg::text("actual", self.kind_name(value_kind))),
                    );
                } else if let Some(expected) = &slot_signature {
                    let diagnostic = self.callable_value_diagnostic(
                        init_value.span(),
                        expected,
                        value_kind,
                        self.expr_callable_signature(&value).as_ref(),
                        |expected, actual| {
                            Diagnostic::error(
                                init_value.span(),
                                DiagnosticCode::SlotDefaultTypeMismatch,
                            )
                            .with_arg(DiagnosticArg::text("slot", slot.name.clone()))
                            .with_arg(DiagnosticArg::text("expected", expected))
                            .with_arg(DiagnosticArg::text("actual", actual))
                        },
                    );
                    self.diagnostics.extend(diagnostic);
                }
                // The default checks its value against the slot's range, as
                // `make` checks an init argument.
                let value = self.limit_value(value, slot_kind, slot_range);
                // A literal is read in place at each `make`; anything else
                // runs as code of its own, in a frame of its own.
                let (value, initializer) = if ctx.locals.is_empty() && default_inlines(&value) {
                    (value, None)
                } else {
                    let span = value.span();
                    let default = Expr::SlotDefault {
                        class: ClassId(u32::try_from(lowered_class_index).unwrap_or(u32::MAX)),
                        slot: SlotId(u32::try_from(slot_index).unwrap_or(u32::MAX)),
                        result_kind: slot_kind,
                        callable_signature: slot_signature,
                        span,
                    };
                    let initializer = SlotInitializer {
                        value,
                        locals: ctx.locals,
                    };
                    (default, Some(initializer))
                };
                lowered_values.push((lowered_class_index, slot_index, value, initializer));
            }
        }

        for (class_index, slot_index, value, initializer) in lowered_values {
            if let Some(slot) = self
                .classes
                .get_mut(class_index)
                .and_then(|class| class.direct_slots.get_mut(slot_index))
            {
                slot.init_value = Some(value);
                slot.initializer = initializer;
            }
        }
        let defaults = self
            .classes
            .iter()
            .map(|class| {
                class
                    .direct_slots
                    .iter()
                    .map(|slot| slot.init_value.clone())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        for class in &mut self.classes {
            for slot in &mut class.effective_slots {
                if let Some(default) = defaults
                    .get(slot.source_class.0 as usize)
                    .and_then(|slots| slots.get(slot.source_slot.0 as usize))
                {
                    slot.init_value.clone_from(default);
                }
            }
        }
    }

    pub(super) fn finalize_classes(&mut self) {
        let mut states = vec![FinalizeState::Unvisited; self.classes.len()];
        for class_index in 0..self.classes.len() {
            self.finalize_class(class_index, &mut states);
        }
    }

    pub(super) fn finalize_class(&mut self, class_index: usize, states: &mut [FinalizeState]) {
        match states.get(class_index).copied() {
            Some(FinalizeState::Done) => return,
            Some(FinalizeState::Visiting) => {
                let class = &self.classes[class_index];
                self.diagnostics.push(
                    Diagnostic::error(class.span, DiagnosticCode::ClassInheritanceCycle)
                        .with_arg(DiagnosticArg::text("class", class.name.clone())),
                );
                return;
            }
            Some(FinalizeState::Unvisited) => {}
            None => return,
        }

        states[class_index] = FinalizeState::Visiting;
        let parent_slots = self.classes[class_index].superclass.and_then(|parent| {
            let parent_index = parent.0 as usize;
            self.finalize_class(parent_index, states);
            self.classes
                .get(parent_index)
                .map(|class| class.effective_slots.clone())
        });

        let owner = self.classes[class_index].id;
        let mut effective_slots = Vec::new();
        if let Some(parent_slots) = parent_slots {
            for slot in &parent_slots {
                let id = SlotId(u32::try_from(effective_slots.len()).unwrap_or(u32::MAX));
                effective_slots.push(Self::inherited_effective_slot(owner, id, slot));
            }
        }

        let direct_slots = self.classes[class_index].direct_slots.clone();
        for slot in &direct_slots {
            let id = SlotId(u32::try_from(effective_slots.len()).unwrap_or(u32::MAX));
            effective_slots.push(Self::direct_effective_slot(owner, id, slot));
        }

        self.check_duplicate_effective_slots(class_index, &effective_slots);
        let initialization_plan = Self::initialization_plan(owner, &effective_slots);
        if let Some(class) = self.classes.get_mut(class_index) {
            class.effective_slots = effective_slots;
            class.initialization_plan = initialization_plan;
            class.finalized = true;
        }
        states[class_index] = FinalizeState::Done;
    }

    pub(super) fn initialization_plan(
        owner: ClassId,
        slots: &[EffectiveSlot],
    ) -> InitializationPlan {
        InitializationPlan {
            class: owner,
            steps: slots
                .iter()
                .map(|slot| InitializationStep {
                    slot: slot.id,
                    source_class: slot.source_class,
                    source_slot: slot.source_slot,
                    init_keyword: slot.init_keyword.clone(),
                    kind: slot.kind,
                    type_name: slot.type_name.clone(),
                    inherited: slot.source_class != owner,
                    required_init_keyword: slot.required_init_keyword,
                    has_default: slot.init_value.is_some(),
                })
                .collect(),
        }
    }

    pub(super) fn direct_effective_slot(owner: ClassId, id: SlotId, slot: &Slot) -> EffectiveSlot {
        EffectiveSlot {
            id,
            definition: slot.definition,
            name: slot.name.clone(),
            type_name: slot.type_name.clone(),
            kind: slot.kind,
            callable_signature: slot.callable_signature.clone(),
            range: slot.range,
            origin: slot.origin,
            source_class: owner,
            source_slot: slot.id,
            accessor: Accessor {
                definition: slot.accessor.definition,
                name: slot.accessor.name.clone(),
                class: owner,
                slot: id,
                result_kind: slot.accessor.result_kind,
            },
            init_keyword: slot.init_keyword.clone(),
            required_init_keyword: slot.required_init_keyword,
            init_value: slot.init_value.clone(),
            allocation: slot.allocation,
            mutability: slot.mutability,
            span: slot.span,
        }
    }

    pub(super) fn inherited_effective_slot(
        owner: ClassId,
        id: SlotId,
        slot: &EffectiveSlot,
    ) -> EffectiveSlot {
        let mut inherited = slot.clone();
        inherited.id = id;
        inherited.accessor.class = owner;
        inherited.accessor.slot = id;
        inherited
    }

    pub(super) fn check_duplicate_effective_slots(
        &mut self,
        class_index: usize,
        slots: &[EffectiveSlot],
    ) {
        let class_name = self.classes[class_index].name.clone();
        for (index, slot) in slots.iter().enumerate() {
            if slots[..index]
                .iter()
                .any(|previous| previous.name == slot.name)
            {
                self.diagnostics.push(
                    Diagnostic::error(slot.span, DiagnosticCode::DuplicateEffectiveSlot)
                        .with_arg(DiagnosticArg::text("class", class_name.clone()))
                        .with_arg(DiagnosticArg::text("slot", slot.name.clone())),
                );
            }
            if slots[..index]
                .iter()
                .any(|previous| previous.init_keyword == slot.init_keyword)
            {
                self.diagnostics.push(
                    Diagnostic::error(slot.span, DiagnosticCode::DuplicateEffectiveInitKeyword)
                        .with_arg(DiagnosticArg::text("class", class_name.clone()))
                        .with_arg(DiagnosticArg::text(
                            "keyword",
                            format!("{}:", slot.init_keyword),
                        )),
                );
            }
            if slots[..index]
                .iter()
                .any(|previous| previous.accessor.name == slot.accessor.name)
            {
                self.diagnostics.push(
                    Diagnostic::error(slot.span, DiagnosticCode::DuplicateEffectiveAccessor)
                        .with_arg(DiagnosticArg::text("class", class_name.clone()))
                        .with_arg(DiagnosticArg::text("accessor", slot.accessor.name.clone())),
                );
            }
        }
    }

    pub(super) fn check_duplicate_init_keywords(&mut self, class: &ast::Class, slots: &[Slot]) {
        for (index, slot) in slots.iter().enumerate() {
            if slots[..index]
                .iter()
                .any(|previous| previous.init_keyword == slot.init_keyword)
            {
                self.diagnostics.push(
                    Diagnostic::error(class.span, DiagnosticCode::DuplicateSlotInitKeyword)
                        .with_arg(DiagnosticArg::text("class", class.name.clone()))
                        .with_arg(DiagnosticArg::text(
                            "keyword",
                            format!("{}:", slot.init_keyword),
                        )),
                );
            }
        }
    }

    pub(super) fn collect_generics(&mut self, module: &ast::Module) {
        for (index, generic) in module.generics.iter().enumerate() {
            if let Some(previous) = self
                .generic_symbols
                .iter()
                .find(|symbol| symbol.name == generic.name)
            {
                self.diagnostics.push(
                    Diagnostic::error(generic.span, DiagnosticCode::DuplicateDefinition)
                        .with_arg(DiagnosticArg::text("kind", "generic"))
                        .with_arg(DiagnosticArg::text("name", generic.name.clone()))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_start",
                            u64::try_from(previous.span.start).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_end",
                            u64::try_from(previous.span.end).unwrap_or(u64::MAX),
                        )),
                );
            }
            let id = GenericFunctionId(u32::try_from(index).unwrap_or(u32::MAX));
            let resolved_params = generic
                .params
                .iter()
                .map(|param| {
                    param
                        .type_annotation
                        .as_ref()
                        .map(|annotation| self.resolve_type_annotation_detail(annotation))
                })
                .collect::<Vec<_>>();
            let param_ranges = resolved_params
                .iter()
                .map(|resolved| resolved.as_ref().and_then(|resolved| resolved.range))
                .collect::<Vec<_>>();
            let param_kinds = resolved_params
                .into_iter()
                .map(|resolved| resolved.map(|resolved| resolved.kind))
                .collect::<Vec<_>>();
            for (param_index, kind) in param_kinds.iter().enumerate() {
                if let Some(kind) = kind
                    && !matches!(
                        kind,
                        ValueKind::Any
                            | ValueKind::Object(_)
                            | ValueKind::String(_)
                            | ValueKind::Symbol(_)
                            | ValueKind::I64
                            | ValueKind::F64
                            | ValueKind::I32
                            | ValueKind::U32
                            | ValueKind::F32
                            | ValueKind::Bool
                            | ValueKind::Char
                            | ValueKind::Position
                            | ValueKind::Vector(_)
                            | ValueKind::Callable
                            | ValueKind::Error
                    )
                    && let Some(param) = generic.params.get(param_index)
                    && let Some(annotation) = param.type_annotation.as_ref()
                {
                    // Methods specialize a generic's parameters on classes,
                    // so each must be declared as a type whose values have
                    // one: any class, scalars and `<function>` included.
                    self.diagnostics.push(
                        Diagnostic::error(annotation.span(), DiagnosticCode::AstAnnotationNotClass)
                            .with_arg(DiagnosticArg::text("position", "generic parameter"))
                            .with_arg(DiagnosticArg::text("name", param.name.clone()))
                            .with_arg(DiagnosticArg::text("type", annotation.to_string())),
                    );
                }
            }
            let DeclaredResults {
                kinds: return_annotation,
                callable_sigs: return_callable_sigs,
                ranges: return_ranges,
            } = self.resolve_declared_results(generic.return_type.as_ref());
            let return_kinds = return_annotation
                .clone()
                .unwrap_or_else(provisional_open_result_kinds);
            self.generic_symbols.push(GenericSymbol {
                name: generic.name.clone(),
                id,
                param_kinds: param_kinds.clone(),
                param_ranges: param_ranges.clone(),
                return_kinds: return_kinds.clone(),
                return_callable_sigs: return_callable_sigs.clone(),
                return_ranges: return_ranges.clone(),
                return_annotation: return_annotation.clone(),
                dispatch_param: 0,
                span: generic.span,
            });
            self.generics.push(GenericFunction {
                id,
                definition: generic.definition,
                name: generic.name.clone(),
                params: generic
                    .params
                    .iter()
                    .map(|param| param.name.clone())
                    .collect(),
                param_kinds,
                arity: generic.params.len(),
                dispatch_param: 0,
                // Dispatch looks only at the required parameters, not at
                // keywords.
                dispatch_params: (0..self.keyword_start(&generic.name, generic.params.len()))
                    .collect(),
                param_ranges,
                result_kinds: return_kinds,
                result_callable_sigs: return_callable_sigs,
                result_ranges: return_ranges,
                return_annotation,
                span: generic.span,
                origin: GenericFunctionOrigin::Source,
                sealing: generic.sealing,
                strict: generic.strict,
                // Filled once the default functions are known.
                keywords: Vec::new(),
            });
        }
    }

    /// The classes' slots whose getters are methods of a getter generic:
    /// each class's own direct slots, as the class and its effective slot.
    /// A subclass reaches its superclass's slot through dispatch.
    pub(super) fn getter_slots(&self) -> Vec<(ClassId, EffectiveSlot)> {
        self.classes
            .iter()
            .flat_map(|class| {
                class
                    .effective_slots
                    .iter()
                    .filter(move |slot| slot.source_class == class.id)
                    .map(move |slot| (class.id, slot.clone()))
            })
            .collect()
    }

    /// Joins each slot's getter to the program's own generic of its name,
    /// as in Dylan, so the generic reads the slot of each class declaring
    /// one. Any other getter's generic is made the first time something
    /// needs it ([`Self::slot_getter_named`]).
    pub(super) fn collect_slot_getter_generics(&mut self) {
        let mut names = Vec::<String>::new();
        for (_, slot) in self.getter_slots() {
            if !names.contains(&slot.accessor.name) {
                names.push(slot.accessor.name);
            }
        }
        for name in names {
            // A slot named `size` joins the kernel's `size`, as a method of
            // a collection class of the program's does, when it holds an
            // `<integer>` as `size` answers.
            if CollectionFunction::from_name(&name) == Some(CollectionFunction::Size) {
                if !self.shadows_collection_generic(&name)
                    && self
                        .getter_slots()
                        .iter()
                        .any(|(_, slot)| slot.accessor.name == name && slot.kind == ValueKind::I64)
                {
                    let id = self.collection_generic(CollectionFunction::Size);
                    self.slot_getters.push((name, id));
                }
                continue;
            }
            let Some(symbol) = self
                .resolve_generic(&name)
                .filter(|_| CollectionFunction::from_name(&name).is_none())
                .cloned()
            else {
                continue;
            };
            // A getter takes the one receiver, so a generic of other
            // parameters cannot take it as a method.
            if symbol.arity() != 1 {
                for (_, slot) in self.getter_slots() {
                    if slot.accessor.name == name {
                        self.diagnostics.push(Self::getter_arity_mismatch(
                            &name,
                            symbol.arity(),
                            slot.span,
                        ));
                    }
                }
                continue;
            }
            self.slot_getters.push((name, symbol.id));
        }
    }

    /// The arity error of a slot whose getter's name a generic of
    /// `arity` parameters takes.
    pub(super) fn getter_arity_mismatch(name: &str, arity: usize, span: Span) -> Diagnostic {
        Diagnostic::error(span, DiagnosticCode::GenericMethodArityMismatch)
            .with_arg(DiagnosticArg::text("method", name))
            .with_arg(DiagnosticArg::unsigned(
                "expected_count",
                u64::try_from(arity).unwrap_or(u64::MAX),
            ))
            .with_arg(DiagnosticArg::unsigned("actual_count", 1))
    }

    /// The generic the slot getter `name` is, made on first use, as in
    /// Dylan: its methods read the slots of that name of the classes
    /// declaring one, and it dispatches on any other receiver's class. A
    /// name a function, constant or host function of the program takes
    /// keeps its getter for receivers of the slots' classes only, and so
    /// does a built-in collection generic's name, whose kernel generic
    /// serves every other receiver, except that an `<integer>` slot named
    /// `size` joins the kernel's `size` ([`Self::collect_slot_getter_generics`]).
    /// `None` when no slot has the getter.
    pub(super) fn slot_getter_named(&mut self, name: &str) -> Option<GenericFunctionId> {
        if self.kernel_scope {
            return None;
        }
        if let Some(generic) = self.slot_getter(name) {
            return Some(generic);
        }
        if !self.has_accessor(name)
            || CollectionFunction::from_name(name).is_some()
            || self.resolve_function(name).is_some()
            || self.resolve_host_function(name).is_some()
            || self.resolve_constant(name).is_some()
            || self.resolve_generic(name).is_some()
        {
            return None;
        }
        let slots = self
            .getter_slots()
            .into_iter()
            .filter(|(_, slot)| slot.accessor.name == name)
            .map(|(_, slot)| slot)
            .collect::<Vec<_>>();
        // A callable result keeps the signature the slots agree on.
        let signature = slots
            .first()
            .and_then(|first| first.callable_signature.clone())
            .filter(|signature| {
                slots
                    .iter()
                    .all(|slot| slot.callable_signature.as_ref() == Some(signature))
            });
        let shared = slots
            .iter()
            .map(|slot| (slot.kind, slot.range, slot.span))
            .collect::<Vec<_>>();
        let (first, _, span) = *shared.first()?;
        // The result is the slots' kind where they agree, and an
        // `<object>` where they do not, in the hull of their ranges.
        let kind = if shared.iter().all(|(kind, _, _)| *kind == first) {
            first
        } else {
            ValueKind::Any
        };
        let hull = shared
            .iter()
            .map(|(_, range, _)| *range)
            .reduce(|left, right| left.zip(right).map(|(left, right)| left.hull(right)))
            .flatten()
            .filter(|_| kind == ValueKind::I64);
        let id = GenericFunctionId(u32::try_from(self.generics.len()).unwrap_or(u32::MAX));
        let definition = DefinitionId::new(
            self.source_file,
            DefinitionKind::Generic,
            name,
            "slot-getter",
        );
        self.generic_symbols.push(GenericSymbol {
            name: name.into(),
            id,
            param_kinds: vec![None],
            param_ranges: vec![None],
            return_kinds: vec![kind],
            return_callable_sigs: vec![signature.clone()],
            return_ranges: vec![hull],
            return_annotation: Some(vec![kind]),
            dispatch_param: 0,
            span,
        });
        self.generics.push(GenericFunction {
            id,
            definition,
            name: name.into(),
            params: vec!["object".into()],
            param_kinds: vec![None],
            param_ranges: vec![None],
            arity: 1,
            dispatch_param: 0,
            dispatch_params: vec![0],
            result_kinds: vec![kind],
            result_callable_sigs: vec![signature],
            result_ranges: vec![hull],
            return_annotation: Some(vec![kind]),
            span,
            origin: GenericFunctionOrigin::SlotGetter { generic: id },
            sealing: Sealing::Open,
            strict: false,
            keywords: Vec::new(),
        });
        self.slot_getters.push((name.into(), id));
        Some(id)
    }

    /// Why the getter of `slot`, declared by `class`, cannot be a method of
    /// `generic`, whose contract a program may declare: its receiver
    /// parameter must admit `class`, and its result must admit what the
    /// slot holds, its range and callable signature included.
    pub(super) fn getter_contract_mismatch(
        &self,
        generic: GenericFunctionId,
        class: ClassId,
        slot: &EffectiveSlot,
    ) -> Option<Diagnostic> {
        let symbol = self.generic_symbols.get(generic.0 as usize)?;
        let name = slot.accessor.name.clone();
        if let Some(expected) = symbol.param_kinds.first().copied().flatten()
            && !self.generic_specializer_matches(expected, Some(class))
        {
            return Some(
                Diagnostic::error(
                    slot.span,
                    DiagnosticCode::GenericMethodSpecializerTypeMismatch,
                )
                .with_arg(DiagnosticArg::text("method", name))
                .with_arg(DiagnosticArg::unsigned("argument_index", 1))
                .with_arg(DiagnosticArg::text(
                    "actual",
                    self.method_specializer_label(Some(class)),
                ))
                .with_arg(DiagnosticArg::text("expected", self.kind_name(expected))),
            );
        }
        let expected = symbol.return_annotation.clone()?;
        let range_holds = match (symbol.return_ranges.first().copied().flatten(), slot.range) {
            (None, _) => true,
            (Some(declared), Some(held)) => declared.includes(held),
            (Some(_), None) => false,
        };
        let signature_holds = match symbol.return_callable_sigs.first().cloned().flatten() {
            None => true,
            Some(declared) => {
                self.callable_signatures_match(Some(&declared), slot.callable_signature.as_ref())
            }
        };
        if self.result_kinds_match(&expected, &[slot.kind]) && range_holds && signature_holds {
            return None;
        }
        let declared = match (
            symbol.return_ranges.first().copied().flatten(),
            symbol.return_callable_sigs.first().cloned().flatten(),
        ) {
            (Some(range), _) => limited_type_name(range),
            (None, Some(signature)) => self.callable_signature_name(&signature),
            (None, None) => self.result_kinds_name(&expected),
        };
        Some(
            Diagnostic::error(slot.span, DiagnosticCode::GenericMethodResultTypeMismatch)
                .with_arg(DiagnosticArg::text("method", name))
                .with_arg(DiagnosticArg::text("actual", slot.type_name.clone()))
                .with_arg(DiagnosticArg::text("expected", declared)),
        )
    }

    /// Whether values of `kind` are of a class with a slot whose getter is
    /// `name`, declared or inherited.
    pub(super) fn declares_slot(&self, kind: ValueKind, name: &str) -> bool {
        self.value_kind_class(kind).is_some_and(|class| {
            self.classes.get(class.0 as usize).is_some_and(|class| {
                class
                    .effective_slots
                    .iter()
                    .any(|slot| slot.accessor.name == name)
            })
        })
    }

    /// The getter generic named `name`, if slots' getters are its methods.
    pub(super) fn slot_getter(&self, name: &str) -> Option<GenericFunctionId> {
        self.slot_getters
            .iter()
            .find(|(getter, _)| getter == name)
            .map(|(_, id)| *id)
    }

    /// Generates each slot's getter method on its getter generic: a read of
    /// the slot of a receiver of its class.
    pub(super) fn collect_slot_getter_methods(&mut self) {
        for (class, slot) in self.getter_slots() {
            let Some(generic) = self.slot_getter(&slot.accessor.name) else {
                continue;
            };
            // A kernel collection generic takes only a getter of its result
            // type.
            if self
                .collection_generics
                .iter()
                .any(|(_, id)| *id == generic)
                && slot.kind != ValueKind::I64
            {
                continue;
            }
            // A program's generic declares what its methods take and
            // return, the getter's included.
            if let Some(diagnostic) = self.getter_contract_mismatch(generic, class, &slot) {
                self.diagnostics.push(diagnostic);
                continue;
            }
            let id = MethodId(u32::try_from(self.methods.len()).unwrap_or(u32::MAX));
            let definition = DefinitionId::new(
                self.source_file,
                DefinitionKind::Method,
                &slot.accessor.name,
                &format!("slot-getter:{}", slot.definition.raw()),
            );
            let mut ctx = FunctionContext::new();
            let object = ctx.add_local(
                self.local_definition(definition, "object"),
                "object".into(),
                ValueKind::Object(class),
                None,
                slot.span,
            );
            let body = Block {
                statements: Vec::new(),
                result: Expr::AccessorCall {
                    accessor: slot.accessor.definition,
                    receiver: Box::new(Expr::Local {
                        local: object,
                        result_kind: ValueKind::Object(class),
                        callable_signature: None,
                        span: slot.span,
                    }),
                    class,
                    slot: slot.id,
                    result_kind: slot.accessor.result_kind,
                    span: slot.span,
                },
                span: slot.span,
            };
            self.methods.push(Method {
                id,
                definition,
                generic,
                specializer: class,
                specializers: vec![Some(class)],
                param: object,
                params: vec![object],
                locals: ctx.locals,
                body,
                result_kinds: vec![slot.kind],
                result_ranges: vec![slot.range],
                return_annotation: Some(vec![slot.kind]),
                span: slot.span,
                origin: MethodOrigin::SlotGetter {
                    class,
                    slot: slot.id,
                },
                strict: false,
            });
        }
    }

    pub(super) fn collect_slot_setter_generics(&mut self) {
        let slots = self
            .classes
            .iter()
            .filter(|class| matches!(class.origin, ClassOrigin::Native))
            .flat_map(|class| {
                class.effective_slots.iter().filter_map(move |slot| {
                    if slot.source_class != class.id
                        || !matches!(slot.origin, SlotOrigin::Native)
                        || !matches!(slot.mutability, SlotMutability::Mutable)
                    {
                        return None;
                    }
                    Some((
                        class.id,
                        slot.id,
                        slot.definition,
                        slot.name.clone(),
                        (slot.kind, slot.range),
                        slot.span,
                    ))
                })
            })
            .collect::<Vec<_>>();

        for (class, slot, slot_definition, slot_name, (slot_kind, _), slot_span) in &slots {
            let (class, slot, slot_definition, slot_kind, slot_span) =
                (*class, *slot, *slot_definition, *slot_kind, *slot_span);
            let setter_name = slot_setter_name(slot_name);
            if self
                .generic_symbols
                .iter()
                .any(|symbol| symbol.name == setter_name)
            {
                continue;
            }
            // Every class declaring a slot of this name shares the setter
            // generic, and each one's setter method checks the value
            // against its own slot's range unless the send already did. A
            // send checks a range only when every such slot declares it, and
            // a send's result is in the hull of their ranges.
            let ranges = slots
                .iter()
                .filter(|other| other.3 == *slot_name)
                .map(|other| other.4.1)
                .collect::<Vec<_>>();
            let shared = ranges
                .iter()
                .all(|range| *range == ranges[0])
                .then_some(ranges[0])
                .flatten();
            let hull = ranges
                .iter()
                .copied()
                .reduce(|left, right| left.zip(right).map(|(left, right)| left.hull(right)))
                .flatten();
            let id = GenericFunctionId(u32::try_from(self.generics.len()).unwrap_or(u32::MAX));
            let definition = DefinitionId::new(
                self.source_file,
                DefinitionKind::Generic,
                &setter_name,
                &format!("slot-setter:{}", slot_definition.raw()),
            );
            // The new value is the slots' kind where they agree, and an
            // `<object>` each method checks for its own where they do not.
            let value_kind = if slots
                .iter()
                .filter(|other| other.3 == *slot_name)
                .all(|other| other.4.0 == slot_kind)
            {
                slot_kind
            } else {
                ValueKind::Any
            };
            let param_kinds = vec![Some(value_kind), Some(ValueKind::Any)];
            let origin = GenericFunctionOrigin::SlotSetter { class, slot };
            let param_ranges = vec![shared, None];
            self.generic_symbols.push(GenericSymbol {
                name: setter_name.clone(),
                id,
                param_kinds: param_kinds.clone(),
                param_ranges: param_ranges.clone(),
                return_kinds: vec![value_kind],
                return_callable_sigs: vec![None],
                return_ranges: vec![hull],
                return_annotation: Some(vec![value_kind]),
                dispatch_param: 1,
                span: slot_span,
            });
            self.generics.push(GenericFunction {
                id,
                definition,
                name: setter_name,
                params: vec!["new-value".into(), "object".into()],
                param_kinds,
                param_ranges,
                arity: 2,
                dispatch_param: 1,
                dispatch_params: vec![0, 1],
                result_kinds: vec![value_kind],
                result_callable_sigs: vec![None],
                result_ranges: vec![hull],
                return_annotation: Some(vec![value_kind]),
                span: slot_span,
                origin,
                sealing: Sealing::Open,
                strict: false,
                keywords: Vec::new(),
            });
        }
    }

    /// Returns the built-in generic for `operator`, creating it on first use.
    pub(super) fn numeric_generic(
        &mut self,
        operator: promotion::NumericOperator,
    ) -> GenericFunctionId {
        if let Some((_, id)) = self
            .numeric_generics
            .iter()
            .find(|(existing, _)| *existing == operator)
        {
            return *id;
        }
        let id = GenericFunctionId(u32::try_from(self.generics.len()).unwrap_or(u32::MAX));
        let name = operator.name();
        let arity = operator.arity();
        let result_kinds = vec![match operator {
            promotion::NumericOperator::Compare(_) => ValueKind::Bool,
            promotion::NumericOperator::Arithmetic(_) | promotion::NumericOperator::Negate => {
                ValueKind::Any
            }
        }];
        self.generic_symbols.push(GenericSymbol {
            name: name.into(),
            id,
            param_kinds: vec![None; arity],
            param_ranges: vec![None; arity],
            return_kinds: result_kinds.clone(),
            return_callable_sigs: vec![None],
            return_ranges: vec![None],
            return_annotation: Some(result_kinds.clone()),
            dispatch_param: 0,
            span: Span::default(),
        });
        self.generics.push(GenericFunction {
            id,
            definition: DefinitionId::new(
                self.source_file,
                DefinitionKind::Generic,
                name,
                "numeric",
            ),
            name: name.into(),
            params: ["x", "y"]
                .iter()
                .take(arity)
                .map(|name| (*name).into())
                .collect(),
            param_kinds: vec![None; arity],
            param_ranges: vec![None; arity],
            arity,
            dispatch_param: 0,
            dispatch_params: (0..arity).collect(),
            result_kinds: result_kinds.clone(),
            result_callable_sigs: vec![None],
            result_ranges: vec![None],
            return_annotation: Some(result_kinds),
            span: Span::default(),
            origin: GenericFunctionOrigin::Numeric { operator },
            sealing: Sealing::Open,
            strict: false,
            keywords: Vec::new(),
        });
        self.numeric_generics.push((operator, id));
        id
    }

    /// Lowers an operator whose operands are not all statically numbers to
    /// a call of its built-in numeric generic.
    pub(super) fn numeric_dispatch(
        &mut self,
        operator: promotion::NumericOperator,
        args: Vec<Expr>,
        span: Span,
    ) -> Expr {
        Expr::GenericCall {
            site: SiteId::PENDING,
            generic: self.numeric_generic(operator),
            args,
            span,
        }
    }

    /// Returns whether an operator on operands of these kinds dispatches
    /// through a numeric generic: every operand is a number, `<object>`, or
    /// an instance of a non-built-in class, and at least one is not a
    /// number.
    pub(super) fn dispatches_numerically(kinds: &[ValueKind]) -> bool {
        kinds.iter().all(|kind| {
            NumericKind::of(*kind).is_some()
                || matches!(kind, ValueKind::Any | ValueKind::Object(_))
        }) && kinds.iter().any(|kind| NumericKind::of(*kind).is_none())
    }

    /// Generates the methods of every numeric generic created so far, one
    /// per operand-kind combination the promotion rules define.
    pub(super) fn collect_numeric_methods(&mut self) {
        for (operator, generic) in self.numeric_generics.clone() {
            for operand_kinds in operator.method_operands() {
                let id = MethodId(u32::try_from(self.methods.len()).unwrap_or(u32::MAX));
                let signature = operand_kinds
                    .iter()
                    .map(|kind| match kind {
                        NumericKind::Integer => "integer",
                        NumericKind::Float => "float",
                        NumericKind::SingleFloat => "single-float",
                        NumericKind::I32 => "i32",
                        NumericKind::U32 => "u32",
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                let definition = DefinitionId::new(
                    self.source_file,
                    DefinitionKind::Method,
                    operator.name(),
                    &format!("numeric:{signature}"),
                );
                let mut ctx = FunctionContext::new();
                let mut params = Vec::new();
                let mut specializers = Vec::new();
                let mut operands = Vec::new();
                for (index, kind) in operand_kinds.iter().copied().enumerate() {
                    let name = if index == 0 { "x" } else { "y" };
                    let local = ctx.add_local(
                        self.local_definition(definition, name),
                        name.into(),
                        kind.value_kind(),
                        None,
                        Span::default(),
                    );
                    params.push(local);
                    specializers.push(self.value_kind_class(kind.value_kind()));
                    operands.push((
                        kind,
                        Expr::Local {
                            local,
                            result_kind: kind.value_kind(),
                            callable_signature: None,
                            span: Span::default(),
                        },
                    ));
                }
                let result = numeric_method_body(operator, operands);
                let result_kinds = vec![self.expr_kind(&result)];
                self.methods.push(Method {
                    id,
                    definition,
                    generic,
                    specializer: specializers
                        .first()
                        .copied()
                        .flatten()
                        .unwrap_or(OBJECT_CLASS_ID),
                    specializers,
                    param: params.first().copied().unwrap_or(LocalId(u32::MAX)),
                    params,
                    locals: ctx.locals,
                    body: Block {
                        statements: Vec::new(),
                        result,
                        span: Span::default(),
                    },
                    result_ranges: vec![None; result_kinds.len()],
                    result_kinds: result_kinds.clone(),
                    return_annotation: Some(result_kinds),
                    span: Span::default(),
                    origin: MethodOrigin::Numeric { operator },
                    strict: false,
                });
            }
            if operator == promotion::NumericOperator::Compare(CompareOp::Eq) {
                self.collect_equality_methods(generic);
            }
        }
    }

    /// Adds `=`'s methods beyond numbers, as Dylan's `=` has them: on any
    /// two objects it is `==`, two strings compare their text and two
    /// characters their scalar values. So `a = b` answers a boolean for
    /// any objects and never signals.
    pub(super) fn collect_equality_methods(&mut self, generic: GenericFunctionId) {
        let operator = promotion::NumericOperator::Compare(CompareOp::Eq);
        let kinds = [
            (OBJECT_CLASS_ID, ValueKind::Any, "object"),
            (
                self.builtin_value_class(BuiltinValueClass::String)
                    .unwrap_or(OBJECT_CLASS_ID),
                ValueKind::String(
                    self.builtin_value_class(BuiltinValueClass::String)
                        .unwrap_or(OBJECT_CLASS_ID),
                ),
                "string",
            ),
            (
                self.builtin_value_class(BuiltinValueClass::Character)
                    .unwrap_or(OBJECT_CLASS_ID),
                ValueKind::Char,
                "character",
            ),
        ];
        for (class, kind, label) in kinds {
            let id = MethodId(u32::try_from(self.methods.len()).unwrap_or(u32::MAX));
            let definition = DefinitionId::new(
                self.source_file,
                DefinitionKind::Method,
                operator.name(),
                &format!("equality:{label},{label}"),
            );
            let span = Span::default();
            let mut ctx = FunctionContext::new();
            let params = ["x", "y"]
                .iter()
                .map(|name| {
                    ctx.add_local(
                        self.local_definition(definition, name),
                        (*name).into(),
                        kind,
                        None,
                        span,
                    )
                })
                .collect::<Vec<_>>();
            let read = |local: LocalId| {
                Box::new(Expr::Local {
                    local,
                    result_kind: kind,
                    callable_signature: None,
                    span,
                })
            };
            let result = match kind {
                ValueKind::Any => Expr::Identical {
                    lhs: read(params[0]),
                    rhs: read(params[1]),
                    span,
                },
                ValueKind::Char => Expr::IntrinsicCall {
                    intrinsic: Intrinsic::CharCompare(CompareOp::Eq),
                    args: vec![*read(params[0]), *read(params[1])],
                    result_kind: ValueKind::Bool,
                    span,
                },
                _ => Expr::ValueEqual {
                    lhs: read(params[0]),
                    rhs: read(params[1]),
                    kind,
                    span,
                },
            };
            self.methods.push(Method {
                id,
                definition,
                generic,
                specializer: class,
                specializers: vec![Some(class), Some(class)],
                param: params[0],
                params,
                locals: ctx.locals,
                body: Block {
                    statements: Vec::new(),
                    result,
                    span,
                },
                result_ranges: vec![None],
                result_kinds: vec![ValueKind::Bool],
                return_annotation: Some(vec![ValueKind::Bool]),
                span,
                origin: MethodOrigin::Numeric { operator },
                strict: false,
            });
        }
    }

    pub(super) fn method_specializer_for_kind(&self, kind: ValueKind) -> MethodSpecializer {
        Some(self.value_kind_class(kind).unwrap_or(OBJECT_CLASS_ID))
    }

    pub(super) fn collect_slot_setter_methods(&mut self) {
        let slots = self
            .classes
            .iter()
            .filter(|class| matches!(class.origin, ClassOrigin::Native))
            .flat_map(|class| {
                class.effective_slots.iter().filter_map(move |slot| {
                    if slot.source_class != class.id
                        || !matches!(slot.origin, SlotOrigin::Native)
                        || !matches!(slot.mutability, SlotMutability::Mutable)
                    {
                        return None;
                    }
                    Some((class.id, slot.clone()))
                })
            })
            .collect::<Vec<_>>();

        for (class, slot) in slots {
            let setter_name = slot_setter_name(&slot.name);
            let Some((generic, sent, returned)) =
                self.resolve_generic(&setter_name).map(|symbol| {
                    (
                        symbol.id,
                        symbol.param_ranges.first().copied().flatten(),
                        symbol.return_ranges.first().copied().flatten(),
                    )
                })
            else {
                continue;
            };
            let id = MethodId(u32::try_from(self.methods.len()).unwrap_or(u32::MAX));
            let definition = DefinitionId::new(
                self.source_file,
                DefinitionKind::Method,
                &setter_name,
                &format!("slot-setter:{}", slot.definition.raw()),
            );
            let mut ctx = FunctionContext::new();
            let value_param = ctx.add_local(
                DefinitionId::new(
                    self.source_file,
                    DefinitionKind::Local,
                    "new-value",
                    &format!("slot-setter:{}:value", slot.definition.raw()),
                ),
                "new-value".into(),
                slot.kind,
                None,
                slot.span,
            );
            // The send checked the new value against the generic's range,
            // which other classes' slots of this name may not share.
            ctx.limit_local(value_param, sent);
            let object_param = ctx.add_local(
                DefinitionId::new(
                    self.source_file,
                    DefinitionKind::Local,
                    "object",
                    &format!("slot-setter:{}:object", slot.definition.raw()),
                ),
                "object".into(),
                ValueKind::Object(class),
                None,
                slot.span,
            );
            let value = Expr::Local {
                local: value_param,
                result_kind: slot.kind,
                callable_signature: None,
                span: slot.span,
            };
            // The method writes only values in its own slot's range, so it
            // checks one the send did not already confine to it.
            let checked = match (slot.range, sent) {
                (Some(own), Some(sent)) if own.includes(sent) => None,
                (own, _) => own,
            };
            let value = self.limit_value(value, slot.kind, checked);
            let mut body = Block {
                statements: Vec::new(),
                result: Expr::SlotWrite {
                    setter: definition,
                    receiver: Box::new(Expr::Local {
                        local: object_param,
                        result_kind: ValueKind::Object(class),
                        callable_signature: None,
                        span: slot.span,
                    }),
                    value: Box::new(value),
                    class,
                    slot: slot.id,
                    result_kind: slot.kind,
                    span: slot.span,
                },
                span: slot.span,
            };
            // It returns the value it wrote, which a declared result range
            // of the generic may not hold.
            let written = slot.range.or(sent);
            let result_check = returned
                .filter(|returned| !written.is_some_and(|written| returned.includes(written)));
            let result_kinds = self.check_result_ranges(
                &mut ctx,
                &mut body,
                &[slot.kind],
                &[None],
                &[result_check],
            );
            self.methods.push(Method {
                id,
                definition,
                generic,
                specializer: class,
                specializers: vec![self.method_specializer_for_kind(slot.kind), Some(class)],
                param: object_param,
                params: vec![value_param, object_param],
                locals: ctx.locals,
                body,
                result_kinds,
                result_ranges: vec![returned.or(slot.range)],
                return_annotation: Some(vec![slot.kind]),
                span: slot.span,
                origin: MethodOrigin::SlotSetter {
                    class,
                    slot: slot.id,
                },
                strict: false,
            });
        }
    }

    pub(super) fn check_ambiguous_generic_methods(&mut self) {
        let mut reported = Vec::new();
        for generic in &self.generics {
            let methods = self
                .methods
                .iter()
                .filter(|method| method.generic == generic.id)
                .collect::<Vec<_>>();
            for (left_index, left) in methods.iter().enumerate() {
                for right in methods.iter().skip(left_index + 1) {
                    // A method only a kernel collection method could be
                    // ambiguous with overrides it, which
                    // `check_collection_method_overrides` reports instead.
                    if [left, right]
                        .iter()
                        .any(|method| matches!(method.origin, MethodOrigin::Collection { .. }))
                    {
                        continue;
                    }
                    // A method specializing on a class that did not resolve
                    // was reported there; what it overlaps is unknown.
                    if [left, right].iter().any(|method| {
                        method
                            .specializers
                            .iter()
                            .any(|class| is_unresolved_specializer(*class))
                    }) {
                        continue;
                    }
                    let Some(actuals) = self.intersection_actuals(left, right) else {
                        continue;
                    };
                    let MethodSelection::Ambiguous = select_method_for_classes_in_methods(
                        &self.classes,
                        &self.methods,
                        generic.id,
                        &actuals,
                    ) else {
                        continue;
                    };
                    let key = format!(
                        "{}:{}",
                        generic.id.0,
                        actuals
                            .iter()
                            .map(|class| class.0.to_string())
                            .collect::<Vec<_>>()
                            .join(",")
                    );
                    if reported.iter().any(|seen| seen == &key) {
                        continue;
                    }
                    reported.push(key);
                    let candidates = self
                        .methods
                        .iter()
                        .filter(|method| {
                            method.generic == generic.id
                                && method_applies_to_classes_in_classes(
                                    &self.classes,
                                    method,
                                    &actuals,
                                )
                                && !self.methods.iter().any(|other| {
                                    other.generic == generic.id
                                        && other.id != method.id
                                        && method_applies_to_classes_in_classes(
                                            &self.classes,
                                            other,
                                            &actuals,
                                        )
                                        && method_more_specific_in_classes(
                                            &self.classes,
                                            other,
                                            method,
                                        )
                                })
                        })
                        .map(|method| format!("m{}", method.id.0))
                        .collect::<Vec<_>>()
                        .join(",");
                    self.diagnostics.push(
                        Diagnostic::error(
                            left.span,
                            DiagnosticCode::AmbiguousGenericMethodDispatch,
                        )
                        .with_arg(DiagnosticArg::text("generic", generic.name.clone()))
                        .with_arg(DiagnosticArg::text(
                            "actuals",
                            self.actual_tuple_label(&actuals),
                        ))
                        .with_arg(DiagnosticArg::text("candidates", candidates)),
                    );
                }
            }
        }
    }

    pub(super) fn intersection_actuals(
        &self,
        left: &Method,
        right: &Method,
    ) -> Option<Vec<ClassId>> {
        if left.specializers.len() != right.specializers.len() {
            return None;
        }
        let mut actuals = Vec::new();
        for (left, right) in left.specializers.iter().zip(&right.specializers) {
            let actual = match (*left, *right) {
                (Some(left), Some(right)) if left == right => left,
                (Some(left), Some(right)) if self.is_same_or_subclass(left, right) => left,
                (Some(left), Some(right)) if self.is_same_or_subclass(right, left) => right,
                (Some(_), Some(_)) => return None,
                (Some(class), None) | (None, Some(class)) => class,
                (None, None) => self
                    .classes
                    .first()
                    .map_or(ClassId(u32::MAX), |class| class.id),
            };
            actuals.push(actual);
        }
        Some(actuals)
    }

    pub(super) fn actual_tuple_label(&self, actuals: &[ClassId]) -> String {
        format!(
            "({})",
            actuals
                .iter()
                .map(|class| self.method_specializer_label(Some(*class)))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    pub(super) fn collect_functions(&mut self, module: &ast::Module) {
        for (index, function) in module.functions.iter().enumerate() {
            // A default function is duplicated with its owner, already
            // reported.
            if !keywords::is_default_function(&function.name)
                && let Some(previous) = self
                    .functions
                    .iter()
                    .find(|symbol| symbol.name == function.name)
            {
                self.diagnostics.push(
                    Diagnostic::error(function.span, DiagnosticCode::DuplicateDefinition)
                        .with_arg(DiagnosticArg::text("kind", "function"))
                        .with_arg(DiagnosticArg::text("name", function.name.clone()))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_start",
                            u64::try_from(previous.span.start).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_end",
                            u64::try_from(previous.span.end).unwrap_or(u64::MAX),
                        )),
                );
            }
            let symbol = self.function_symbol(
                FunctionId(u32::try_from(index).unwrap_or(u32::MAX)),
                function,
            );
            self.functions.push(symbol);
        }
    }

    /// The symbol of `function`, whose id is `id`: its parameters' and
    /// declared results' types.
    pub(super) fn function_symbol(
        &mut self,
        id: FunctionId,
        function: &ast::Function,
    ) -> FunctionSymbol {
        let mut params = function
            .params
            .iter()
            .map(|param| {
                self.resolve_function_type_detail(param.type_annotation.as_ref(), ValueKind::Any)
            })
            .collect::<Vec<_>>();
        if function.rest.is_some() {
            params.push(self.rest_param_type());
        }
        let param_callable_sigs = params
            .iter()
            .map(|param| param.callable_signature.clone())
            .collect::<Vec<_>>();
        let param_ranges = params.iter().map(|param| param.range).collect();
        let param_kinds = params
            .into_iter()
            .map(|param| param.kind)
            .collect::<Vec<_>>();
        let DeclaredResults {
            kinds: return_annotation,
            callable_sigs: return_callable_sigs,
            ranges: return_ranges,
        } = self.resolve_declared_results(function.return_type.as_ref());
        let return_kinds = return_annotation
            .clone()
            .unwrap_or_else(provisional_open_result_kinds);
        FunctionSymbol {
            name: function.name.clone(),
            id,
            param_kinds,
            rest: function.rest.is_some(),
            param_callable_sigs,
            param_ranges,
            return_kinds,
            return_callable_sigs,
            return_ranges,
            return_annotation,
            span: function.span,
        }
    }

    pub(super) fn collect_constant_symbols(&mut self, module: &ast::Module) {
        for (index, constant) in module.constants.iter().enumerate() {
            if constant.name == keywords::UNSUPPLIED {
                self.diagnostics
                    .push(reserved_name(&constant.name, constant.span));
            }
            if let Some(previous) = self.resolve_constant(&constant.name) {
                self.diagnostics.push(
                    Diagnostic::error(constant.span, DiagnosticCode::DuplicateDefinition)
                        .with_arg(DiagnosticArg::text("kind", "constant"))
                        .with_arg(DiagnosticArg::text("name", constant.name.clone()))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_start",
                            u64::try_from(previous.span.start).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_end",
                            u64::try_from(previous.span.end).unwrap_or(u64::MAX),
                        )),
                );
            }
            if let Some(previous) = self.resolve_function(&constant.name) {
                self.diagnostics.push(
                    Diagnostic::error(constant.span, DiagnosticCode::DuplicateDefinition)
                        .with_arg(DiagnosticArg::text("kind", "constant"))
                        .with_arg(DiagnosticArg::text("name", constant.name.clone()))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_start",
                            u64::try_from(previous.span.start).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_end",
                            u64::try_from(previous.span.end).unwrap_or(u64::MAX),
                        )),
                );
            }
            if let Some(previous) = self.resolve_generic(&constant.name) {
                self.diagnostics.push(
                    Diagnostic::error(constant.span, DiagnosticCode::DuplicateDefinition)
                        .with_arg(DiagnosticArg::text("kind", "constant"))
                        .with_arg(DiagnosticArg::text("name", constant.name.clone()))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_start",
                            u64::try_from(previous.span.start).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "previous_end",
                            u64::try_from(previous.span.end).unwrap_or(u64::MAX),
                        )),
                );
            }
            let id = ConstantId(u32::try_from(index).unwrap_or(u32::MAX));
            let annotation = constant
                .type_annotation
                .as_ref()
                .map(|annotation| self.resolve_type_annotation_detail(annotation));
            self.constant_symbols.push(ConstantSymbol {
                name: constant.name.clone(),
                id,
                kind: annotation
                    .as_ref()
                    .map_or(ValueKind::Error, |annotation| annotation.kind),
                callable_signature: annotation
                    .as_ref()
                    .and_then(|annotation| annotation.callable_signature.clone()),
                range: annotation.as_ref().and_then(|annotation| annotation.range),
                annotation: annotation.map(|annotation| annotation.kind),
                span: constant.span,
            });
        }
    }

    /// Reports each cycle of constants whose initializers read one another,
    /// such as `$a = $b + 1` and `$b = $a + 1`: none of them could finish
    /// initializing. Only reads the initializers make themselves count,
    /// with those of the slot defaults their `make`s run; one made through
    /// a function call fails when it runs instead.
    pub(super) fn report_constant_cycles(&mut self) {
        let reads = self
            .constants
            .iter()
            .map(|constant| self.constant_reads(&constant.value))
            .collect::<Vec<_>>();
        // Depth-first from each constant in turn: a constant met again while
        // its own reads are being followed closes a cycle.
        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            New,
            Open,
            Done,
        }
        let mut marks = vec![Mark::New; self.constants.len()];
        let mut reported = Vec::new();
        for root in 0..self.constants.len() {
            if marks[root] != Mark::New {
                continue;
            }
            marks[root] = Mark::Open;
            let mut path = vec![(root, 0_usize)];
            while let Some(&mut (index, ref mut next)) = path.last_mut() {
                let Some(read) = reads[index].get(*next).copied() else {
                    marks[index] = Mark::Done;
                    path.pop();
                    continue;
                };
                *next += 1;
                match marks.get(read) {
                    Some(Mark::New) => {
                        marks[read] = Mark::Open;
                        path.push((read, 0));
                    }
                    Some(Mark::Open) if !reported.contains(&read) => {
                        let start = path.iter().position(|(open, _)| *open == read).unwrap_or(0);
                        let cycle = path[start..]
                            .iter()
                            .map(|(open, _)| *open)
                            .collect::<Vec<_>>();
                        reported.extend(cycle.iter().copied());
                        self.report_constant_cycle(&cycle);
                    }
                    _ => {}
                }
            }
        }
    }

    /// The constants `value` reads, by index, itself or in the code of a
    /// slot default it runs.
    pub(super) fn constant_reads(&self, value: &Expr) -> Vec<usize> {
        let mut reads = Vec::new();
        let mut defaults: Vec<(ClassId, SlotId)> = Vec::new();
        let mut visit = |expr: &Expr, defaults: &mut Vec<(ClassId, SlotId)>| match expr {
            Expr::ConstantRef { constant, .. } if !reads.contains(&(constant.0 as usize)) => {
                reads.push(constant.0 as usize);
            }
            Expr::SlotDefault { class, slot, .. } if !defaults.contains(&(*class, *slot)) => {
                defaults.push((*class, *slot));
            }
            _ => {}
        };
        visit_evaluated(value, &mut |expr| visit(expr, &mut defaults));
        let mut next = 0;
        while let Some(&(class, slot)) = defaults.get(next) {
            next += 1;
            let Some(initializer) = self
                .classes
                .get(class.0 as usize)
                .and_then(|class| class.direct_slots.get(slot.0 as usize))
                .and_then(|slot| slot.initializer.as_ref())
            else {
                continue;
            };
            let mut found = Vec::new();
            visit_evaluated(&initializer.value, &mut |expr| visit(expr, &mut found));
            for default in found {
                if !defaults.contains(&default) {
                    defaults.push(default);
                }
            }
        }
        reads
    }

    pub(super) fn report_constant_cycle(&mut self, cycle: &[usize]) {
        let names = cycle
            .iter()
            .chain(cycle.first())
            .filter_map(|index| self.constants.get(*index))
            .map(|constant| format!("`{}`", constant.name))
            .collect::<Vec<_>>()
            .join(" -> ");
        let Some(first) = cycle.first().and_then(|index| self.constants.get(*index)) else {
            return;
        };
        self.diagnostics.push(
            Diagnostic::error(first.span, DiagnosticCode::ConstantInitializerCycle)
                .with_arg(DiagnosticArg::text("constant", first.name.clone()))
                .with_arg(DiagnosticArg::text("cycle", names)),
        );
    }

    pub(super) fn lower_constants(&mut self, module: &ast::Module) {
        self.constants.clear();
        for (index, constant) in module.constants.iter().enumerate() {
            let id = ConstantId(u32::try_from(index).unwrap_or(u32::MAX));
            let mut ctx = FunctionContext::new();
            let expected_kind = self
                .constant_symbols
                .get(index)
                .and_then(|symbol| symbol.annotation);
            let expected_callable_signature = self
                .constant_symbols
                .get(index)
                .and_then(|symbol| symbol.callable_signature.clone());
            ctx.shared_names = ast::shared_local_names_in(&constant.value);
            let value = self
                .lower_method_against(
                    &mut ctx,
                    &constant.value,
                    expected_callable_signature.as_ref(),
                )
                .unwrap_or_else(|| {
                    self.lower_expr_expected(&mut ctx, &constant.value, expected_kind)
                });
            let value = match expected_kind {
                Some(expected) => {
                    self.narrow(value, expected, expected_callable_signature.as_ref())
                }
                None => value,
            };
            self.diagnostics.extend(ctx.diagnostics);
            let actual_kind = self.expr_kind(&value);
            let actual_callable_signature = self.expr_callable_signature(&value);
            if matches!(actual_kind, ValueKind::Error)
                || (matches!(actual_kind, ValueKind::KnownCallable(_))
                    && !matches!(expected_kind, Some(ValueKind::Callable)))
            {
                self.diagnostics.push(
                    Diagnostic::error(
                        constant.value.span(),
                        DiagnosticCode::ConstantInitializerTypeMismatch,
                    )
                    .with_arg(DiagnosticArg::text("constant", constant.name.clone()))
                    .with_arg(DiagnosticArg::text("actual", self.kind_name(actual_kind))),
                );
            }
            if let Some(expected) = expected_kind
                && !self.kinds_match(expected, actual_kind)
            {
                self.diagnostics.push(
                    Diagnostic::error(constant.value.span(), DiagnosticCode::ConstantTypeMismatch)
                        .with_arg(DiagnosticArg::text("constant", constant.name.clone()))
                        .with_arg(DiagnosticArg::text("expected", self.kind_name(expected)))
                        .with_arg(DiagnosticArg::text("actual", self.kind_name(actual_kind))),
                );
            }
            if let Some(expected) = &expected_callable_signature
                && !self
                    .callable_signatures_match(Some(expected), actual_callable_signature.as_ref())
            {
                let diagnostic = self
                    .callable_variance_diagnostic(
                        constant.value.span(),
                        expected,
                        actual_callable_signature.as_ref(),
                    )
                    .unwrap_or_else(|| {
                        Diagnostic::error(
                            constant.value.span(),
                            DiagnosticCode::ConstantTypeMismatch,
                        )
                        .with_arg(DiagnosticArg::text("constant", constant.name.clone()))
                        .with_arg(DiagnosticArg::text(
                            "expected",
                            self.callable_signature_name(expected),
                        ))
                        .with_arg(DiagnosticArg::text(
                            "actual",
                            actual_callable_signature.as_ref().map_or_else(
                                || self.kind_name(actual_kind),
                                |signature| self.callable_signature_name(signature),
                            ),
                        ))
                    });
                self.diagnostics.push(diagnostic);
            }
            let result_kind = expected_kind.unwrap_or(actual_kind);
            let range = self
                .constant_symbols
                .get(index)
                .and_then(|symbol| symbol.range);
            let value = self.limit_value(value, result_kind, range);
            let callable_signature = expected_callable_signature.or(match actual_kind {
                ValueKind::Callable => actual_callable_signature,
                _ => None,
            });
            if let Some(symbol) = self.constant_symbols.get_mut(index) {
                symbol.kind = result_kind;
                symbol.callable_signature = callable_signature.clone();
            }
            self.constants.push(Constant {
                id,
                definition: constant.definition,
                name: constant.name.clone(),
                value,
                locals: ctx.locals,
                result_kind,
                callable_signature,
                strict: constant.strict,
                span: constant.span,
            });
        }
    }

    pub(super) fn infer_open_result_signatures(
        &mut self,
        module: &ast::Module,
        diagnostic_len: usize,
        closure_len: usize,
    ) {
        let mut max_passes = module
            .methods
            .len()
            .saturating_add(module.functions.len())
            .saturating_add(self.generics.len())
            // A constant read before it is declared takes its kind a pass
            // after the constant it reads.
            .saturating_add(module.constants.len())
            .saturating_add(2);
        let mut pass = 0;
        while pass < max_passes {
            pass += 1;
            let before = self.result_signature_snapshot();
            self.diagnostics.truncate(diagnostic_len);
            self.closures.truncate(closure_len);
            self.start_untyped_pass();
            self.snapshot_dispatch_specializers();
            self.methods.clear();

            for method in &module.methods {
                let id = MethodId(u32::try_from(self.methods.len()).unwrap_or(u32::MAX));
                let method = self.lower_method(id, method);
                self.methods.push(method);
            }
            self.collect_slot_setter_methods();
            self.collect_slot_getter_methods();
            self.collect_numeric_methods();
            self.collect_collection_methods();
            self.collect_built_in_methods();
            self.refresh_inferred_generic_results();
            self.lower_slot_defaults(module);
            self.lower_constants(module);
            for (index, function) in module.functions.iter().enumerate() {
                let _ = self.lower_function(
                    FunctionId(u32::try_from(index).unwrap_or(u32::MAX)),
                    function,
                );
            }
            self.lower_library_functions();

            // Untyped locals widen only once the results this pass read
            // are settled, so a callee's provisional result never widens
            // one; widening is monotone, so it ends, and each widening may
            // take a pass to settle the results that depend on it.
            if self.result_signature_snapshot() != before {
                continue;
            }
            // A widening that changes nothing would only repeat itself; the
            // final pass then reports the assignment it could not take.
            if !self.untyped_widened || !self.widen_untyped_lets() {
                break;
            }
            max_passes = max_passes.saturating_add(2);
        }
    }

    /// Starts a lowering pass's record of untyped `let` locals.
    pub(super) fn start_untyped_pass(&mut self) {
        self.untyped_lets.clear();
        self.untyped_seen.clear();
        self.untyped_widened = false;
    }

    /// Widens each untyped `let` local by what the last pass assigned it,
    /// for the next pass, and returns whether any local widened.
    pub(super) fn widen_untyped_lets(&mut self) -> bool {
        let before = self.untyped_assigned.clone();
        let seen = core::mem::take(&mut self.untyped_seen);
        for (key, assigned) in seen {
            let widened = match self.untyped_assigned.get(&key) {
                Some(previous) => UntypedAssignments {
                    kind: self.join_result_kind(previous.kind, assigned.kind),
                    unsigned: previous.unsigned || assigned.unsigned,
                },
                None => assigned,
            };
            self.untyped_assigned.insert(key, widened);
        }
        self.untyped_assigned != before
    }

    /// The kind and callable signature of an untyped `let` local bound at
    /// `span` to a value of kind `actual` and signature `signature`: the
    /// join of the value's and every value the passes so far found assigned
    /// to it ([`UntypedAssignments`]).
    pub(super) fn untyped_let_kind(
        &mut self,
        span: Span,
        actual: ValueKind,
        signature: Option<CallableSignature>,
    ) -> (ValueKind, Option<CallableSignature>) {
        let key = (span.start, span.end);
        self.untyped_lets.insert(key);
        let Some(assigned) = self.untyped_assigned.get(&key) else {
            return (actual, signature);
        };
        let kind = self.join_result_kind(actual, assigned.kind);
        let signature = signature.filter(|_| kind == ValueKind::Callable && !assigned.unsigned);
        (kind, signature)
    }

    /// Lowers `value` assigned to the untyped `let` local bound at `span`,
    /// of kind `kind` and signature `signature` in this pass: any value
    /// may be assigned, so one the local's kind does not hold widens it in
    /// the next pass. Only a pass whose locals did not reach their
    /// fixpoint reports one as a mismatch, which the module's passes
    /// prevent.
    pub(super) fn lower_untyped_assigned_value(
        &mut self,
        ctx: &mut FunctionContext,
        name: &str,
        span: Span,
        kind: ValueKind,
        signature: Option<&CallableSignature>,
        value: &ast::Expr,
    ) -> Expr {
        let value_expr = self.lower_expr(ctx, value);
        let actual = self.expr_kind(&value_expr);
        if actual == ValueKind::Error {
            return value_expr;
        }
        let actual_signature = self.expr_callable_signature(&value_expr);
        let unsigned = signature.is_some()
            && !self.callable_signatures_match(signature, actual_signature.as_ref());
        let key = (span.start, span.end);
        let seen = match self.untyped_seen.get(&key) {
            Some(seen) => UntypedAssignments {
                kind: self.join_result_kind(seen.kind, actual),
                unsigned: seen.unsigned || unsigned,
            },
            None => UntypedAssignments {
                kind: actual,
                unsigned,
            },
        };
        self.untyped_seen.insert(key, seen);
        if self.kinds_match(kind, actual) && !unsigned {
            return value_expr;
        }
        self.untyped_widened = true;
        ctx.diagnostics.push(
            Diagnostic::error(value.span(), DiagnosticCode::LocalAssignmentTypeMismatch)
                .with_arg(DiagnosticArg::text("local", name))
                .with_arg(DiagnosticArg::text("expected", self.kind_name(kind)))
                .with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
        );
        Expr::Error { span: value.span() }
    }

    pub(super) fn result_signature_snapshot(&self) -> Vec<Vec<ValueKind>> {
        self.generic_symbols
            .iter()
            .map(|symbol| symbol.return_kinds.clone())
            .chain(
                self.functions
                    .iter()
                    .map(|symbol| symbol.return_kinds.clone()),
            )
            .chain(self.constant_symbols.iter().map(|symbol| vec![symbol.kind]))
            .collect()
    }

    pub(super) fn refresh_inferred_generic_results(&mut self) {
        let mut updates = Vec::new();
        for generic in &self.generics {
            if generic.return_annotation.is_some() {
                continue;
            }
            let mut inferred: Option<Vec<ValueKind>> = None;
            for method in self
                .methods
                .iter()
                .filter(|method| method.generic == generic.id)
            {
                let Some(current) = &inferred else {
                    inferred = Some(method.result_kinds.clone());
                    continue;
                };
                let Some(joined) = self.join_result_kinds(current, &method.result_kinds) else {
                    self.diagnostics.push(
                        Diagnostic::error(
                            method.body.result.span(),
                            DiagnosticCode::GenericMethodResultTypeMismatch,
                        )
                        .with_arg(DiagnosticArg::text("method", generic.name.clone()))
                        .with_arg(DiagnosticArg::text(
                            "actual",
                            self.result_kinds_name(&method.result_kinds),
                        ))
                        .with_arg(DiagnosticArg::text(
                            "expected",
                            self.result_kinds_name(current),
                        )),
                    );
                    break;
                };
                inferred = Some(joined);
            }
            if let Some(result_kinds) = inferred {
                updates.push((generic.id, result_kinds));
            }
        }

        for (id, result_kinds) in updates {
            if let Some(generic) = self.generics.get_mut(id.0 as usize) {
                generic.result_kinds = result_kinds.clone();
                generic.result_callable_sigs = vec![None; result_kinds.len()];
            }
            if let Some(symbol) = self.generic_symbols.get_mut(id.0 as usize) {
                symbol.return_kinds = result_kinds.clone();
                symbol.return_callable_sigs = vec![None; result_kinds.len()];
            }
        }
    }

    pub(super) fn join_result_kinds(
        &self,
        current: &[ValueKind],
        next: &[ValueKind],
    ) -> Option<Vec<ValueKind>> {
        if current.len() != next.len() {
            return None;
        }
        current
            .iter()
            .copied()
            .zip(next.iter().copied())
            .map(|(current, next)| Some(self.join_result_kind(current, next)))
            .collect()
    }

    /// Joins one inferred result position across two methods as an `if`
    /// joins its branches ([`join_kind`]); a method whose result did not
    /// check takes the other's.
    pub(super) fn join_result_kind(&self, current: ValueKind, next: ValueKind) -> ValueKind {
        if current == ValueKind::Error {
            return next;
        }
        if next == ValueKind::Error {
            return current;
        }
        join_kind(&self.classes, current, next, |expected, actual| {
            self.kinds_match(expected, actual)
        })
    }

    pub(super) fn is_callable_kind(&self, kind: ValueKind) -> bool {
        matches!(kind, ValueKind::Callable | ValueKind::KnownCallable(_))
    }

    /// Records each source generic's keyword parameters, whose defaults are
    /// functions [`Self::collect_functions`] collected.
    pub(super) fn collect_generic_keywords(&mut self) {
        for index in 0..self.generics.len() {
            let name = self.generics[index].name.clone();
            let keywords = self.keyword_params(self.keyword_generics.iter(), &name);
            self.generics[index].keywords = keywords;
        }
    }

    /// The keyword parameters `table` records for `owner`, with their
    /// default functions' ids.
    pub(super) fn keyword_params<'a>(
        &self,
        mut table: impl Iterator<Item = &'a (String, KeywordSignature)>,
        owner: &str,
    ) -> Vec<KeywordParam> {
        table
            .find(|(name, _)| name == owner)
            .map(|(_, signature)| {
                signature
                    .keywords
                    .iter()
                    .map(|slot| KeywordParam {
                        name: slot.name.clone(),
                        default: match &slot.default {
                            KeywordDefault::Function(name) => {
                                self.resolve_function(name).map(|function| function.id)
                            }
                            KeywordDefault::Unsupplied | KeywordDefault::Missing => None,
                        },
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn snapshot_dispatch_specializers(&mut self) {
        if !self.methods.is_empty() {
            self.dispatch_specializers = self
                .methods
                .iter()
                .map(|method| (method.generic, method.specializers.clone()))
                .collect();
        }
    }
}
