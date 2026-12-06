//! Type resolution, class hierarchy, callable signature checking, and check-site numbering.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::ast;
use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticCode};
use crate::identity::{DefinitionId, DefinitionKind};
use crate::syntax::Span;
use interloko_model::types::{
    Atom, ClassHierarchy, IntRange, MAX_ATOMS, Metaobject, Relation, Type, TypeNames,
};

use super::*;

/// The kind of `expr`, which records `kind`: a declaration's union type,
/// which a read of a local, slot, constant or result records, is a boxed
/// `<object>` once read, and only a union check ([`Expr::CheckUnion`])
/// has the union's kind.
pub(super) fn read_kind(expr: &Expr, kind: ValueKind) -> ValueKind {
    match (expr, kind) {
        (Expr::CheckUnion { .. }, kind) => kind,
        (_, ValueKind::Union(_)) => ValueKind::Any,
        (_, kind) => kind,
    }
}

/// [`read_kind`] for each of the values `expr` produces.
pub(super) fn read_kinds(expr: &Expr, kinds: Vec<ValueKind>) -> Vec<ValueKind> {
    kinds
        .into_iter()
        .map(|kind| read_kind(expr, kind))
        .collect()
}

/// The values of kind `kind`, among `classes` and the union types
/// `unions`; see [`Module::kind_type`].
pub(super) fn kind_type_in(classes: &[Class], unions: &[TypeObject], kind: ValueKind) -> Type {
    let table = ClassTable(classes);
    let builtin = |builtin: BuiltinValueClass| {
        classes
            .iter()
            .find(|class| class.origin == ClassOrigin::BuiltinValue { kind: builtin })
            .map_or_else(Type::top, |class| Type::of(Atom::Cone(class.id), &table))
    };
    match kind {
        ValueKind::Any | ValueKind::Error => Type::top(),
        ValueKind::I64 => Type::of(Atom::Integer(IntRange::INTEGER), &table),
        ValueKind::I32 => Type::of(Atom::Integer(IntRange::I32), &table),
        ValueKind::U32 => Type::of(Atom::Integer(IntRange::U32), &table),
        ValueKind::F64 => builtin(BuiltinValueClass::DoubleFloat),
        ValueKind::F32 => builtin(BuiltinValueClass::SingleFloat),
        ValueKind::Bool => Type::union([Atom::Boolean(false), Atom::Boolean(true)], &table),
        ValueKind::Char => builtin(BuiltinValueClass::Character),
        ValueKind::Position => builtin(BuiltinValueClass::StringPosition),
        ValueKind::String(class)
        | ValueKind::Symbol(class)
        | ValueKind::Vector(class)
        | ValueKind::Object(class) => Type::of(Atom::Cone(class), &table),
        ValueKind::ClassObject(_) => builtin(BuiltinValueClass::Class),
        ValueKind::GenericFunctionObject(generic) => {
            Type::of(Atom::Singleton(Metaobject::Generic(generic)), &table)
        }
        ValueKind::MethodObject(method) => {
            Type::of(Atom::Singleton(Metaobject::Method(method)), &table)
        }
        ValueKind::SlotDescriptorObject { class, slot } => Type::of(
            Atom::Singleton(Metaobject::SlotDescriptor { class, slot }),
            &table,
        ),
        ValueKind::Callable | ValueKind::KnownCallable(_) => Type::of(Atom::Callable, &table),
        ValueKind::Union(id) => unions
            .get(id.0 as usize)
            .map_or_else(Type::top, |union| type_object_type(union, &table)),
    }
}

/// The values the type object `object` denotes. A union of classes,
/// limited integer types and singletons, which is all a declaration may
/// write, is exact: it has at most [`MAX_ATOMS`] members, so the lattice
/// does not widen it. A subclass type has no atom of its own and denotes
/// every class object.
pub(super) fn type_object_type(object: &TypeObject, hierarchy: &impl ClassHierarchy) -> Type {
    match object {
        TypeObject::Class(class) => Type::of(Atom::Cone(*class), hierarchy),
        TypeObject::LimitedInteger { range, .. } => Type::of(Atom::Integer(*range), hierarchy),
        TypeObject::Subclass(_) => hierarchy
            .builtin_class(BuiltinValueClass::Class)
            .map_or_else(Type::top, |class| Type::of(Atom::Cone(class), hierarchy)),
        TypeObject::Singleton(SingletonValue::Boolean(value)) => {
            Type::of(Atom::Boolean(*value), hierarchy)
        }
        TypeObject::Singleton(SingletonValue::Integer(value)) => {
            Type::of(Atom::Integer(IntRange::singleton(*value)), hierarchy)
        }
        TypeObject::Union(members) => members.iter().fold(Type::bottom(), |joined, member| {
            joined.join(&type_object_type(member, hierarchy), hierarchy)
        }),
    }
}

/// Whether every value of kind `actual` is a value of the union type
/// `union`, so it needs no check where it meets a declaration of the union.
/// A boxed `<object>` never is: typing, not its kind, may know more.
pub(super) fn union_holds(
    classes: &[Class],
    unions: &[TypeObject],
    union: UnionId,
    actual: ValueKind,
) -> bool {
    match actual {
        ValueKind::Union(actual) => actual == union,
        ValueKind::Error => true,
        ValueKind::Any => false,
        actual => {
            let table = ClassTable(classes);
            kind_type_in(classes, unions, actual).relate(
                &kind_type_in(classes, unions, ValueKind::Union(union)),
                &table,
            ) == Relation::Always
        }
    }
}

/// The class structure of a class table, for the type lattice: a module's,
/// or the one sem is still building.
#[derive(Copy, Clone)]
pub(super) struct ClassTable<'a>(pub(super) &'a [Class]);

impl ClassHierarchy for ClassTable<'_> {
    fn superclass(&self, class: ClassId) -> Option<ClassId> {
        self.0.get(class.0 as usize)?.superclass
    }

    /// Source classes cannot inherit from built-in value classes or
    /// host-backed classes, so such a class is closed when no other built-in
    /// class inherits from it either.
    ///
    /// The check is structural rather than a list of names: abstract
    /// built-ins such as `<number>`, `<real>`, `<rational>`, and `<float>`
    /// have built-in subclasses and so are never closed, while concrete
    /// leaves such as `<integer>` and `<double-float>` are.
    ///
    /// A source class is closed when it is sealed, not abstract, and has no
    /// subclasses: its cone is exactly its own instances.
    fn is_closed(&self, class: ClassId) -> bool {
        let closed_origin = self
            .0
            .get(class.0 as usize)
            .is_some_and(|class| match class.origin {
                ClassOrigin::BuiltinValue { .. } | ClassOrigin::HostBacked { .. } => true,
                ClassOrigin::Native => class.sealing.is_sealed() && !class.is_abstract,
                ClassOrigin::ObjectRoot | ClassOrigin::Condition { .. } => false,
            });
        closed_origin && !self.0.iter().any(|other| other.superclass == Some(class))
    }

    fn builtin_class(&self, kind: BuiltinValueClass) -> Option<ClassId> {
        self.0
            .iter()
            .find(|class| class.origin == ClassOrigin::BuiltinValue { kind })
            .map(|class| class.id)
    }

    /// A sealed source class's direct subclasses, in class id order.
    fn sealed_subclasses(&self, class: ClassId) -> Option<Vec<ClassId>> {
        self.0.get(class.0 as usize)?.sealing.is_sealed().then(|| {
            self.0
                .iter()
                .filter(|other| other.superclass == Some(class))
                .map(|other| other.id)
                .collect()
        })
    }

    fn is_abstract(&self, class: ClassId) -> bool {
        self.0
            .get(class.0 as usize)
            .is_some_and(|class| class.is_abstract)
    }

    fn is_same_or_subclass(&self, class: ClassId, ancestor: ClassId) -> bool {
        is_same_or_subclass_in_classes(self.0, class, ancestor)
    }
}

impl ClassHierarchy for Module {
    fn superclass(&self, class: ClassId) -> Option<ClassId> {
        ClassTable(&self.classes).superclass(class)
    }

    fn is_closed(&self, class: ClassId) -> bool {
        ClassTable(&self.classes).is_closed(class)
    }

    fn builtin_class(&self, class: BuiltinValueClass) -> Option<ClassId> {
        ClassTable(&self.classes).builtin_class(class)
    }

    fn sealed_subclasses(&self, class: ClassId) -> Option<Vec<ClassId>> {
        ClassTable(&self.classes).sealed_subclasses(class)
    }

    fn is_abstract(&self, class: ClassId) -> bool {
        ClassTable(&self.classes).is_abstract(class)
    }

    fn is_same_or_subclass(&self, class: ClassId, ancestor: ClassId) -> bool {
        ClassTable(&self.classes).is_same_or_subclass(class, ancestor)
    }
}

/// Names a class table's classes, for the types sem names while it still
/// builds the module: a union type's members name classes only.
impl TypeNames for ClassTable<'_> {
    fn write_class(&self, out: &mut dyn core::fmt::Write, class: ClassId) -> core::fmt::Result {
        match self.0.get(class.0 as usize) {
            Some(class) => out.write_str(&class.name),
            None => write!(out, "class#{}", class.0),
        }
    }

    fn write_generic(
        &self,
        out: &mut dyn core::fmt::Write,
        generic: GenericFunctionId,
    ) -> core::fmt::Result {
        write!(out, "generic#{}", generic.0)
    }

    fn write_method(&self, out: &mut dyn core::fmt::Write, method: MethodId) -> core::fmt::Result {
        write!(out, "method#{}", method.0)
    }

    fn write_slot(
        &self,
        out: &mut dyn core::fmt::Write,
        class: ClassId,
        slot: SlotId,
    ) -> core::fmt::Result {
        self.write_class(out, class)?;
        write!(out, ".s{}", slot.0)
    }
}

impl TypeNames for Module {
    fn write_class(&self, out: &mut dyn core::fmt::Write, class: ClassId) -> core::fmt::Result {
        match self.classes.get(class.0 as usize) {
            Some(class) => out.write_str(&class.name),
            None => write!(out, "class#{}", class.0),
        }
    }

    fn write_generic(
        &self,
        out: &mut dyn core::fmt::Write,
        generic: GenericFunctionId,
    ) -> core::fmt::Result {
        match self.generics.get(generic.0 as usize) {
            Some(generic) => out.write_str(&generic.name),
            None => write!(out, "g{}", generic.0),
        }
    }

    /// Writes `generic(<specializer>, ...)`, with `?` for a missing
    /// specializer.
    fn write_method(&self, out: &mut dyn core::fmt::Write, method: MethodId) -> core::fmt::Result {
        let Some(method) = self.methods.get(method.0 as usize) else {
            return write!(out, "m{}", method.0);
        };
        self.write_generic(out, method.generic)?;
        out.write_str("(")?;
        for (index, specializer) in method.specializers.iter().enumerate() {
            if index > 0 {
                out.write_str(", ")?;
            }
            match specializer {
                Some(class) => self.write_class(out, *class)?,
                None => out.write_str("?")?,
            }
        }
        out.write_str(")")
    }

    /// Writes `<class>.slot-name`.
    fn write_slot(
        &self,
        out: &mut dyn core::fmt::Write,
        class: ClassId,
        slot: SlotId,
    ) -> core::fmt::Result {
        self.write_class(out, class)?;
        match self
            .classes
            .get(class.0 as usize)
            .and_then(|owner| owner.effective_slots.get(slot.0 as usize))
        {
            Some(slot) => write!(out, ".{}", slot.name),
            None => write!(out, ".s{}", slot.0),
        }
    }
}

/// Numbers the check sites of every tree root in `module`; see [`SiteId`].
pub(super) fn assign_check_sites(module: &mut Module) {
    let Module {
        classes,
        methods,
        functions,
        closures,
        constants,
        ..
    } = module;
    let mut referenced = Vec::new();
    // Where each function's body numbering ended, for its entry checks.
    let mut function_next = Vec::with_capacity(functions.len());
    for function in functions.iter_mut() {
        let mut numbering = SiteNumbering::new(closures, &mut referenced);
        numbering.block(&mut function.body);
        function_next.push(numbering.next);
    }
    for method in methods.iter_mut() {
        SiteNumbering::new(closures, &mut referenced).block(&mut method.body);
    }
    for constant in constants {
        SiteNumbering::new(closures, &mut referenced).expr(&mut constant.value);
    }
    for class in classes {
        let initializers = class
            .direct_slots
            .iter_mut()
            .map(|slot| &mut slot.init_value)
            .chain(
                class
                    .effective_slots
                    .iter_mut()
                    .map(|slot| &mut slot.init_value),
            );
        for value in initializers.flatten() {
            SiteNumbering::new(closures, &mut referenced).expr(value);
        }
        // A default with code of its own numbers its sites as the slot's.
        for initializer in class
            .direct_slots
            .iter_mut()
            .filter_map(|slot| slot.initializer.as_mut())
        {
            SiteNumbering::new(closures, &mut referenced).expr(&mut initializer.value);
        }
    }
    // A function used as a value is also entered indirectly; its entry
    // checks follow its body's sites, so they leave those numbers alone.
    for (function, next) in functions.iter_mut().zip(function_next) {
        if !referenced.contains(&function.id) {
            continue;
        }
        let mut next = next;
        function.entry_checks = entry_checks(&function.params, &function.locals, false, || {
            let site = SiteId(next);
            next = next.saturating_add(1);
            site
        });
    }
}

/// The checks an indirect entry makes on `params`, numbered by `site`; a
/// restart `guard` takes its parameter unboxed.
pub(super) fn entry_checks(
    params: &[LocalId],
    locals: &[Local],
    guard: bool,
    mut site: impl FnMut() -> SiteId,
) -> Vec<EntryCheck> {
    params
        .iter()
        .filter_map(|param| {
            let local = locals.get(param.0 as usize)?;
            let target = match local.range {
                Some(range) if local.kind == ValueKind::I64 => EntryTarget::Range(range),
                _ if guard => EntryTarget::for_guard_kind(local.kind)?,
                _ => EntryTarget::for_kind(local.kind)?,
            };
            Some(EntryCheck {
                param: *param,
                target,
                site: site(),
            })
        })
        .collect()
}

/// Numbers check sites in evaluation order: operands before the check.
pub(super) struct SiteNumbering<'a> {
    closures: &'a mut [Closure],
    /// Functions used as values, which are also entered indirectly.
    referenced: &'a mut Vec<FunctionId>,
    next: u32,
}

impl<'a> SiteNumbering<'a> {
    fn new(closures: &'a mut [Closure], referenced: &'a mut Vec<FunctionId>) -> Self {
        Self {
            closures,
            referenced,
            next: 0,
        }
    }

    fn take(&mut self) -> SiteId {
        let site = SiteId(self.next);
        self.next = self.next.saturating_add(1);
        site
    }

    fn block(&mut self, block: &mut Block) {
        for statement in &mut block.statements {
            match statement {
                Statement::Let(binding) => self.expr(&mut binding.value),
                Statement::Expr(expr) => self.expr(expr),
            }
        }
        self.expr(&mut block.result);
    }

    fn exprs(&mut self, exprs: &mut [Expr]) {
        for expr in exprs {
            self.expr(expr);
        }
    }

    fn expr(&mut self, expr: &mut Expr) {
        match expr {
            Expr::GenericCall { args, site, .. } => {
                self.exprs(args);
                *site = self.take();
            }
            Expr::Cast { value, site, .. }
            | Expr::CheckUnion { value, site, .. }
            | Expr::InstanceOf { value, site, .. }
            | Expr::InstanceOfLimited { value, site, .. }
            | Expr::Convert { value, site, .. }
            | Expr::CheckRange { value, site, .. } => {
                self.expr(value);
                *site = self.take();
            }
            Expr::Binary {
                kind,
                lhs,
                rhs,
                site,
                ..
            } => {
                self.expr(lhs);
                self.expr(rhs);
                *site = (!kind.is_float()).then(|| self.take());
            }
            Expr::Negate {
                kind, value, site, ..
            } => {
                self.expr(value);
                *site = (!kind.is_float()).then(|| self.take());
            }
            Expr::Closure { closure, .. } => {
                // The body moves out while it is numbered, since nested
                // closures are numbered through the same table.
                let index = closure.0 as usize;
                let Some(body) = self
                    .closures
                    .get_mut(index)
                    .map(|closure| core::mem::replace(&mut closure.body, Block::placeholder()))
                else {
                    return;
                };
                let mut body = body;
                self.block(&mut body);
                // A closure is only entered indirectly; its entry checks
                // follow its body's sites.
                if let Some(closure) = self.closures.get_mut(index) {
                    closure.body = body;
                    let mut next = self.next;
                    let guard = closure.restart_guard;
                    closure.entry_checks =
                        entry_checks(&closure.params, &closure.locals, guard, || {
                            let site = SiteId(next);
                            next = next.saturating_add(1);
                            site
                        });
                    self.next = next;
                }
            }
            Expr::KnownCallable {
                callable: KnownCallable::DirectFunction(function),
                ..
            } => {
                if !self.referenced.contains(function) {
                    self.referenced.push(*function);
                }
            }
            Expr::MakeObject {
                class,
                init_args,
                fields,
                ..
            } => {
                self.expr(class);
                for field in fields.iter_mut() {
                    self.expr(&mut field.value);
                }
                // Explicit arguments are recorded twice; keep the recorded
                // copy identical to the evaluated field.
                for arg in init_args {
                    if let Some(field) = fields.iter().find(|field| {
                        field.source == FieldInitSource::Explicit && field.slot == arg.slot
                    }) {
                        arg.value = field.value.clone();
                    }
                }
            }
            Expr::MakeRuntimeClass {
                class,
                init_args,
                candidates,
                ..
            } => {
                self.expr(class);
                for arg in init_args {
                    self.expr(&mut arg.value);
                }
                for candidate in candidates {
                    for field in &mut candidate.defaults {
                        self.expr(&mut field.value);
                    }
                }
            }
            Expr::VectorLiteral {
                elements: items, ..
            }
            | Expr::Values { values: items, .. }
            | Expr::IntrinsicCall { args: items, .. }
            | Expr::HostCall { args: items, .. }
            | Expr::DirectCall { args: items, .. }
            | Expr::FloatCall { args: items, .. } => self.exprs(items),
            Expr::CallableCall { callable, args, .. } => {
                self.expr(callable);
                self.exprs(args);
            }
            Expr::Signal {
                condition: inner, ..
            }
            | Expr::ClassOf { object: inner, .. }
            | Expr::AccessorCall {
                receiver: inner, ..
            } => self.expr(inner),
            Expr::SlotWrite {
                receiver, value, ..
            } => {
                self.expr(receiver);
                self.expr(value);
            }
            Expr::Compare { lhs, rhs, .. }
            | Expr::MixedCompare { lhs, rhs, .. }
            | Expr::ValueEqual { lhs, rhs, .. }
            | Expr::Identical { lhs, rhs, .. } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                self.expr(condition);
                self.expr(then_branch);
                self.expr(else_branch);
            }
            Expr::Discard { value, .. } => self.expr(value),
            Expr::Handle { body, restart, .. } => {
                self.expr(body);
                if let Some(guard) = &mut restart.guard {
                    self.expr(guard);
                }
                self.expr(&mut restart.body);
            }
            Expr::Block { body, cleanup, .. } => {
                self.block(body);
                if let Some(cleanup) = cleanup {
                    self.block(cleanup);
                }
            }
            Expr::AssignLocal { value, .. } | Expr::AssignCapture { value, .. } => self.expr(value),
            Expr::Loop { test, body, .. } => {
                self.expr(test);
                self.block(body);
            }
            Expr::ConstI64 { .. }
            | Expr::ConstF64 { .. }
            | Expr::Const32 { .. }
            | Expr::ConstBool { .. }
            | Expr::ConstChar { .. }
            | Expr::StringLiteral { .. }
            | Expr::SymbolLiteral { .. }
            | Expr::Local { .. }
            | Expr::Capture { .. }
            | Expr::ConstantRef { .. }
            | Expr::SlotDefault { .. }
            | Expr::ClassObject { .. }
            | Expr::TypeObject { .. }
            | Expr::KnownCallable { .. }
            | Expr::GenericFunctionObject { .. }
            | Expr::Error { .. } => {}
        }
    }
}

/// Returns whether instances of `class` are unboxed values rather than
/// runtime objects: `<number>` and every numeric class below it,
/// `<boolean>`, and `<function>`.
pub(super) fn is_unboxed_value_class_in(classes: &[Class], class: ClassId) -> bool {
    matches!(
        classes.get(class.0 as usize).map(|class| class.origin),
        Some(ClassOrigin::BuiltinValue { kind }) if kind.is_unboxed()
    )
}

/// Returns whether generic parameter `index` carries boxed `<object>`
/// values rather than raw runtime-object handles.
///
/// An `<object>` or unannotated parameter is a raw object handle, which
/// keeps dispatch over object classes allocation-free. When some method
/// specializes the parameter on `<object>` or on an unboxed value's class
/// such as `<integer>`, `<float>` or `<function>`, such values can apply,
/// so the parameter carries boxed values instead and they are boxed at the
/// call through the ordinary `<object>` boxing path.
pub(super) fn generic_param_boxes_scalars_in<'a>(
    classes: &[Class],
    methods: impl IntoIterator<Item = (GenericFunctionId, &'a [MethodSpecializer])>,
    generic: &GenericFunction,
    index: usize,
) -> bool {
    matches!(
        generic.param_kinds.get(index).copied().flatten(),
        None | Some(ValueKind::Any)
    ) && methods
        .into_iter()
        .filter(|(method_generic, _)| *method_generic == generic.id)
        .filter_map(|(_, specializers)| specializers.get(index).copied().flatten())
        .any(|class| class == OBJECT_CLASS_ID || is_unboxed_value_class_in(classes, class))
}

/// Returns whether two result lists hold integers of different types at the
/// same position, which the one-way widening in `kinds_match` would accept
/// but a join cannot.
pub(super) fn integer_types_differ(lhs: &[ValueKind], rhs: &[ValueKind]) -> bool {
    lhs.iter().zip(rhs).any(|(lhs, rhs)| {
        lhs != rhs
            && NumericKind::of(*lhs).is_some_and(NumericKind::is_integer)
            && NumericKind::of(*rhs).is_some_and(NumericKind::is_integer)
    })
}

/// Returns whether every value of category `actual` is also a value of
/// category `expected`, so `actual` may flow where `expected` is required.
///
/// `class_of` names the nominal class that bounds a category's values, and
/// `is_same_or_subclass` walks the class chain. [`ValueKind::Error`] matches
/// anything, because the erroneous expression has already been reported.
pub(super) fn kind_holds(
    expected: ValueKind,
    actual: ValueKind,
    is_same_or_subclass: impl Fn(ClassId, ClassId) -> bool,
    class_of: impl Fn(ValueKind) -> Option<ClassId>,
) -> bool {
    matches!(expected, ValueKind::Any)
        || (matches!(expected, ValueKind::Callable)
            && matches!(actual, ValueKind::Callable | ValueKind::KnownCallable(_)))
        || matches!((expected, actual), (ValueKind::Object(expected), ValueKind::Object(actual)) if is_same_or_subclass(actual, expected))
        // A class object names its bound or a subclass of it.
        || matches!((expected, actual), (ValueKind::ClassObject(expected), ValueKind::ClassObject(actual)) if is_same_or_subclass(actual, expected))
        || class_of(actual).is_some_and(|actual| matches!(expected, ValueKind::Object(expected) if is_same_or_subclass(actual, expected)))
        // A `<stretchy-vector>` is a `<vector>`.
        || matches!((expected, actual), (ValueKind::Vector(expected), ValueKind::Object(actual)) if is_same_or_subclass(actual, expected))
        || expected == actual
        // `<i32>` and `<u32>` are subtypes of `<integer>`; they widen
        // exactly.
        || matches!(
            (expected, actual),
            (ValueKind::I64, ValueKind::I32 | ValueKind::U32)
        )
        || matches!(expected, ValueKind::Error)
        || matches!(actual, ValueKind::Error)
}

/// Returns the category of a value that comes from one of two control-flow
/// arms, such as the branches of an `if`: the arm category that holds the
/// other's values, or `None` when neither does.
///
/// Lowering gives the joined expression this category and converts each arm
/// to it, so `holds` must be the same relation semantic checking accepts
/// elsewhere. An erroneous arm makes the join erroneous.
pub(super) fn join_arm_kind(
    lhs: ValueKind,
    rhs: ValueKind,
    holds: impl Fn(ValueKind, ValueKind) -> bool,
) -> Option<ValueKind> {
    if lhs == rhs {
        return Some(lhs);
    }
    if lhs == ValueKind::Error || rhs == ValueKind::Error {
        return Some(ValueKind::Error);
    }
    // An unboxed number does not become an abstract numeric object such as
    // `<number>`, which has no single representation to convert it to.
    let unboxed = |kind| {
        matches!(
            kind,
            ValueKind::I64 | ValueKind::F64 | ValueKind::I32 | ValueKind::U32 | ValueKind::F32
        )
    };
    if (unboxed(lhs) && matches!(rhs, ValueKind::Object(_)))
        || (unboxed(rhs) && matches!(lhs, ValueKind::Object(_)))
    {
        return None;
    }
    if holds(lhs, rhs) {
        Some(lhs)
    } else if holds(rhs, lhs) {
        Some(rhs)
    } else {
        None
    }
}

/// Joins two result lists position by position with [`join_kind`]. Lists
/// of different lengths do not join.
pub(super) fn join_arm_kinds(
    classes: &[Class],
    lhs: &[ValueKind],
    rhs: &[ValueKind],
    holds: impl Fn(ValueKind, ValueKind) -> bool,
) -> Option<Vec<ValueKind>> {
    if lhs.len() != rhs.len() {
        return None;
    }
    Some(
        lhs.iter()
            .zip(rhs)
            .map(|(lhs, rhs)| join_kind(classes, *lhs, *rhs, &holds))
            .collect(),
    )
}

/// Joins two kinds as conditional arms join: the one that holds the other's
/// values ([`join_arm_kind`]), else for two runtime objects their least
/// common superclass ([`join_object_kinds`]), else for two callables an
/// untyped `<callable>`, and otherwise `<object>`.
///
/// As in Dylan, a conditional's value has the union of its arms' types,
/// so arms of any two types join: an `<integer>` arm and a `#f` arm, the
/// "integer or false" of dynamic code, give an `<object>` that boxes the
/// integer on its way out. Soft typing still sees the union of the arms'
/// types, so code reading the joined value is checked against it.
pub(super) fn join_kind(
    classes: &[Class],
    lhs: ValueKind,
    rhs: ValueKind,
    holds: impl Fn(ValueKind, ValueKind) -> bool,
) -> ValueKind {
    let callable = |kind| matches!(kind, ValueKind::Callable | ValueKind::KnownCallable(_));
    join_arm_kind(lhs, rhs, holds)
        .or_else(|| join_object_kinds(classes, lhs, rhs))
        .unwrap_or(if callable(lhs) && callable(rhs) {
            ValueKind::Callable
        } else {
            ValueKind::Any
        })
}

/// Joins two kinds of runtime objects, such as two sibling classes, at the
/// class the type lattice bounds their union by: their least common
/// superclass, `<object>` at the least. The joined value is still a
/// runtime object handle, so neither arm changes representation.
pub(super) fn join_object_kinds(
    classes: &[Class],
    lhs: ValueKind,
    rhs: ValueKind,
) -> Option<ValueKind> {
    let class_of = |kind| match kind {
        ValueKind::Object(class)
        | ValueKind::String(class)
        | ValueKind::Symbol(class)
        | ValueKind::Vector(class) => Some(class),
        _ => None,
    };
    let table = ClassTable(classes);
    let cone = |class| Type::of(Atom::Cone(class), &table);
    let class = cone(class_of(lhs)?)
        .join(&cone(class_of(rhs)?), &table)
        .class_bound(&table)?;
    // A built-in string, symbol or vector class keeps its own kind.
    Some(
        match classes.get(class.0 as usize).map(|class| class.origin) {
            Some(ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::String,
            }) => ValueKind::String(class),
            Some(ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::Symbol,
            }) => ValueKind::Symbol(class),
            Some(ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::Vector,
            }) => ValueKind::Vector(class),
            _ => ValueKind::Object(class),
        },
    )
}

/// Why a callable's signature cannot stand in for an expected one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SignatureMismatch {
    /// The arities differ, a pair of kinds is held in different register
    /// types, or a pair is unrelated.
    Incompatible,
    /// A parameter or result would match the other way round: a parameter
    /// narrower than the one expected, or a result wider, either in its
    /// kind or in the signature of a callable it holds.
    Variance {
        /// The parameter or result.
        position: ContractPosition,
        /// Its type in the expected signature, as source names it.
        expected: String,
        /// Its type in the callable's own signature, as source names it.
        actual: String,
    },
}

/// One parameter or result of a callable signature: its kind, and its own
/// signature when it is a typed callable.
#[derive(Copy, Clone)]
pub(super) struct SignatureValue<'a> {
    pub(super) kind: ValueKind,
    pub(super) signature: Option<&'a CallableSignature>,
    pub(super) range: Option<IntRange>,
}

pub(super) fn is_same_or_subclass_in_classes(
    classes: &[Class],
    actual: ClassId,
    expected: ClassId,
) -> bool {
    inheritance_distance_in_classes(classes, actual, expected).is_some()
}

pub(super) fn inheritance_distance_in_classes(
    classes: &[Class],
    actual: ClassId,
    expected: ClassId,
) -> Option<usize> {
    let mut current = Some(actual);
    let mut distance = 0;
    let mut visited = 0;
    while let Some(class) = current {
        if class == expected {
            return Some(distance);
        }
        visited += 1;
        if visited > classes.len() {
            return None;
        }
        current = classes.get(class.0 as usize)?.superclass;
        distance += 1;
    }
    None
}

pub(super) fn class_depth_in_classes(classes: &[Class], class: ClassId) -> usize {
    let mut current = classes
        .get(class.0 as usize)
        .and_then(|class| class.superclass);
    let mut depth = 0;
    let mut visited = 0;
    while let Some(parent) = current {
        depth += 1;
        visited += 1;
        if visited > classes.len() {
            break;
        }
        current = classes
            .get(parent.0 as usize)
            .and_then(|class| class.superclass);
    }
    depth
}

pub(super) fn superclass_chain_in_classes(classes: &[Class], class: ClassId) -> Vec<ClassId> {
    let mut chain = Vec::new();
    let mut current = Some(class);
    let mut visited = 0;
    while let Some(class) = current {
        chain.push(class);
        visited += 1;
        if visited > classes.len() {
            break;
        }
        current = classes
            .get(class.0 as usize)
            .and_then(|class| class.superclass);
    }
    chain
}

pub(super) fn method_applies_to_classes_in_classes(
    classes: &[Class],
    method: &Method,
    actuals: &[ClassId],
) -> bool {
    method.specializers.len() == actuals.len()
        && method
            .specializers
            .iter()
            .zip(actuals)
            .all(|(specializer, actual)| {
                specializer.is_none_or(|expected| {
                    is_same_or_subclass_in_classes(classes, *actual, expected)
                })
            })
}

pub(super) fn method_more_specific_in_classes(
    classes: &[Class],
    left: &Method,
    right: &Method,
) -> bool {
    if left.specializers.len() != right.specializers.len() {
        return false;
    }
    let mut stricter = false;
    for (left, right) in left.specializers.iter().zip(&right.specializers) {
        match (*left, *right) {
            (Some(left), Some(right)) if left == right => {}
            (Some(left), Some(right)) if is_same_or_subclass_in_classes(classes, left, right) => {
                stricter = true;
            }
            (Some(_), None) => {
                stricter = true;
            }
            (None, None) => {}
            _ => return false,
        }
    }
    stricter
}

pub(super) fn select_method_for_classes_in_methods(
    classes: &[Class],
    methods: &[Method],
    generic: GenericFunctionId,
    actuals: &[ClassId],
) -> MethodSelection {
    let applicable = methods
        .iter()
        .filter(|method| {
            method.generic == generic
                && method_applies_to_classes_in_classes(classes, method, actuals)
        })
        .collect::<Vec<_>>();
    if applicable.is_empty() {
        return MethodSelection::None;
    }
    let maximal = applicable
        .iter()
        .copied()
        .filter(|candidate| {
            !applicable.iter().copied().any(|other| {
                other.id != candidate.id
                    && method_more_specific_in_classes(classes, other, candidate)
            })
        })
        .collect::<Vec<_>>();
    match maximal.as_slice() {
        [method] => MethodSelection::Selected(method.id),
        _ => MethodSelection::Ambiguous,
    }
}

/// The values an integer `kind` holds: `<i32>`'s and `<u32>`'s ranges, or
/// every `<integer>`.
pub(super) const fn integer_range_of(kind: NumericKind) -> IntRange {
    match kind {
        NumericKind::I32 => IntRange::I32,
        NumericKind::U32 => IntRange::U32,
        _ => IntRange::INTEGER,
    }
}

/// Spells an `<integer>` range as source writes a limited type of kind
/// `<integer>`: `limited(<integer>, min: 0, max: 255)`, leaving out an
/// unbounded side. A range equal to `<i32>`'s is spelled out too, since
/// `<i32>` names another representation.
pub(crate) fn limited_type_name(range: IntRange) -> String {
    let mut name = String::from("limited(<integer>");
    if let Some(min) = range.min {
        name.push_str(&format!(", min: {min}"));
    }
    if let Some(max) = range.max {
        name.push_str(&format!(", max: {max}"));
    }
    name.push(')');
    name
}

/// The kind a value declared as the built-in class `kind`, whose id is
/// `class`, has, or `None` for an abstract numeric class, which has no
/// single representation.
///
/// Every annotation that names a built-in class as the type of a value
/// resolves through this one match, so a new kernel class must say here how
/// its values are held before anything compiles.
pub(super) const fn builtin_value_kind(
    kind: BuiltinValueClass,
    class: ClassId,
) -> Option<ValueKind> {
    match kind {
        BuiltinValueClass::String => Some(ValueKind::String(class)),
        BuiltinValueClass::Symbol => Some(ValueKind::Symbol(class)),
        BuiltinValueClass::Vector => Some(ValueKind::Vector(class)),
        BuiltinValueClass::Integer => Some(ValueKind::I64),
        BuiltinValueClass::DoubleFloat => Some(ValueKind::F64),
        BuiltinValueClass::SingleFloat => Some(ValueKind::F32),
        BuiltinValueClass::Boolean => Some(ValueKind::Bool),
        BuiltinValueClass::Character => Some(ValueKind::Char),
        BuiltinValueClass::StringPosition => Some(ValueKind::Position),
        // A value declared `<function>` is any callable value.
        BuiltinValueClass::Function => Some(ValueKind::Callable),
        BuiltinValueClass::Number
        | BuiltinValueClass::Real
        | BuiltinValueClass::Rational
        | BuiltinValueClass::Float => None,
        BuiltinValueClass::Class
        | BuiltinValueClass::GenericFunction
        | BuiltinValueClass::Method
        | BuiltinValueClass::SlotDescriptor
        | BuiltinValueClass::Type
        | BuiltinValueClass::LimitedIntegerType
        | BuiltinValueClass::SubclassType
        | BuiltinValueClass::SingletonType
        | BuiltinValueClass::UnionType
        | BuiltinValueClass::StringBuilder
        | BuiltinValueClass::StretchyVector
        | BuiltinValueClass::Table
        | BuiltinValueClass::Sequence
        | BuiltinValueClass::List
        | BuiltinValueClass::Pair
        | BuiltinValueClass::EmptyList => Some(ValueKind::Object(class)),
    }
}

impl Lowering {
    pub(super) fn expr_kind(&self, expr: &Expr) -> ValueKind {
        read_kind(expr, self.recorded_kind(expr))
    }

    /// The kind `expr` records, before [`read_kind`].
    pub(super) fn recorded_kind(&self, expr: &Expr) -> ValueKind {
        match expr {
            Expr::ConstI64 { .. } | Expr::CheckRange { .. } => ValueKind::I64,
            Expr::Binary { kind, .. } | Expr::Negate { kind, .. } => kind.value_kind(),
            Expr::Convert { to, .. } => to.value_kind(),
            Expr::FloatCall { builtin, args, .. } => {
                float_call_kind(*builtin, args, |arg| self.expr_kind(arg))
            }
            Expr::ConstF64 { .. } => ValueKind::F64,
            Expr::ConstChar { .. } => ValueKind::Char,
            Expr::Const32 { value, .. } => number32_kind(*value),
            Expr::StringLiteral { class, .. } => ValueKind::String(*class),
            Expr::SymbolLiteral { class, .. } => ValueKind::Symbol(*class),
            Expr::VectorLiteral { class, .. } => ValueKind::Vector(*class),
            Expr::Values { result_kinds, .. } => {
                if result_kinds.len() == 1 {
                    result_kinds[0]
                } else {
                    ValueKind::Error
                }
            }
            Expr::GenericCall { generic, .. } => self
                .generic_symbols
                .get(generic.0 as usize)
                .map_or(ValueKind::Error, |symbol| {
                    scalar_result_kind(&symbol.return_kinds)
                }),
            Expr::CallableCall { result_kinds, .. } => scalar_result_kind(result_kinds),
            Expr::ClassObject { class, .. } | Expr::ClassOf { class, .. } => {
                ValueKind::ClassObject(*class)
            }
            Expr::TypeObject { class, .. } => ValueKind::Object(*class),
            Expr::KnownCallable { callable, .. } => ValueKind::KnownCallable(*callable),
            Expr::Closure { result_kind, .. } => *result_kind,
            Expr::GenericFunctionObject { generic, .. } => {
                ValueKind::GenericFunctionObject(*generic)
            }
            Expr::IntrinsicCall { result_kind, .. } => *result_kind,
            Expr::HostCall { result_kind, .. } => *result_kind,
            Expr::AccessorCall { result_kind, .. } => *result_kind,
            Expr::SlotWrite { result_kind, .. }
            | Expr::AssignLocal { result_kind, .. }
            | Expr::AssignCapture { result_kind, .. } => *result_kind,
            Expr::Loop { .. } => scalar_result_kind(&[]),
            Expr::ConstBool { .. }
            | Expr::Compare { .. }
            | Expr::MixedCompare { .. }
            | Expr::ValueEqual { .. }
            | Expr::Identical { .. }
            | Expr::InstanceOf { .. }
            | Expr::InstanceOfLimited { .. } => ValueKind::Bool,
            Expr::Local { result_kind, .. } => *result_kind,
            Expr::Capture { result_kind, .. } => *result_kind,
            Expr::ConstantRef { result_kind, .. } | Expr::SlotDefault { result_kind, .. } => {
                *result_kind
            }
            Expr::CheckUnion { union, .. } => ValueKind::Union(*union),
            Expr::Cast { class, .. } if *class == OBJECT_CLASS_ID => ValueKind::Any,
            Expr::Cast { class, .. } => self
                .kind_for_builtin_class(*class)
                .unwrap_or(ValueKind::Object(*class)),
            Expr::Signal { result_kinds, .. } => scalar_result_kind(result_kinds),
            Expr::DirectCall { function, .. } => self
                .functions
                .get(function.0 as usize)
                .map_or(ValueKind::Error, |symbol| {
                    scalar_result_kind(&symbol.return_kinds)
                }),
            Expr::MakeObject { class_id, .. } => ValueKind::Object(*class_id),
            Expr::MakeRuntimeClass { bound, .. } => ValueKind::Object(*bound),
            Expr::If {
                then_branch,
                else_branch,
                ..
            } => join_kind(
                &self.classes,
                self.expr_kind(then_branch),
                self.expr_kind(else_branch),
                |expected, actual| self.kinds_match(expected, actual),
            ),
            Expr::Handle { restart, .. } => scalar_result_kind(&restart.result_kinds),
            Expr::Block { .. } => scalar_result_kind(&self.expr_kinds(expr)),
            Expr::Discard { .. } | Expr::Error { .. } => ValueKind::Error,
        }
    }

    pub(super) fn expr_kinds(&self, expr: &Expr) -> Vec<ValueKind> {
        read_kinds(expr, self.recorded_kinds(expr))
    }

    /// The kinds `expr` records, before [`read_kind`].
    pub(super) fn recorded_kinds(&self, expr: &Expr) -> Vec<ValueKind> {
        match expr {
            Expr::Values { result_kinds, .. } => result_kinds.clone(),
            Expr::CallableCall { result_kinds, .. } => result_kinds.clone(),
            Expr::HostCall { result_kind, .. } => vec![*result_kind],
            Expr::GenericCall { generic, .. } => {
                self.generic_symbols.get(generic.0 as usize).map_or_else(
                    || vec![ValueKind::Error],
                    |symbol| symbol.return_kinds.clone(),
                )
            }
            Expr::DirectCall { function, .. } => {
                self.functions.get(function.0 as usize).map_or_else(
                    || vec![ValueKind::Error],
                    |symbol| symbol.return_kinds.clone(),
                )
            }
            Expr::If {
                then_branch,
                else_branch,
                ..
            } => self
                .join_arm_kinds(&self.expr_kinds(then_branch), &self.expr_kinds(else_branch))
                .unwrap_or_else(|| vec![ValueKind::Error]),
            Expr::Signal { result_kinds, .. } => result_kinds.clone(),
            Expr::Handle { restart, .. } => restart.result_kinds.clone(),
            Expr::Discard { .. } => Vec::new(),
            // Values leaving through the exit join the body's own results.
            Expr::Block {
                exit: Some(exit),
                body,
                ..
            } => self
                .join_arm_kinds(&self.expr_kinds(&body.result), &exit.result_kinds)
                .unwrap_or_else(|| vec![ValueKind::Error]),
            Expr::Block { body, .. } => self.expr_kinds(&body.result),
            Expr::Loop { .. } => Vec::new(),
            _ => vec![self.expr_kind(expr)],
        }
    }

    pub(super) fn expr_callable_signature(&self, expr: &Expr) -> Option<CallableSignature> {
        match expr {
            Expr::Local {
                callable_signature, ..
            }
            | Expr::Capture {
                callable_signature, ..
            }
            | Expr::ConstantRef {
                callable_signature, ..
            }
            | Expr::SlotDefault {
                callable_signature, ..
            }
            | Expr::AssignLocal {
                callable_signature, ..
            }
            | Expr::AssignCapture {
                callable_signature, ..
            } => callable_signature.clone(),
            Expr::Closure {
                callable_signature, ..
            } => Some(callable_signature.clone()),
            Expr::KnownCallable { callable, .. } => self.known_callable_signature(*callable),
            Expr::AccessorCall { class, slot, .. } => self
                .classes
                .get(class.0 as usize)
                .and_then(|class| class.effective_slots.get(slot.0 as usize))
                .and_then(|slot| slot.callable_signature.clone()),
            Expr::CallableCall { .. }
            | Expr::Signal { .. }
            | Expr::DirectCall { .. }
            | Expr::GenericCall { .. }
            | Expr::If { .. }
            | Expr::Handle { .. }
            | Expr::Block { .. } => {
                match self.expr_result_callable_signatures(expr).as_mut_slice() {
                    [signature] => signature.take(),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(super) fn expr_result_callable_signatures(
        &self,
        expr: &Expr,
    ) -> Vec<Option<CallableSignature>> {
        match expr {
            Expr::Values { values, .. } => values
                .iter()
                .map(|value| self.expr_callable_signature(value))
                .collect(),
            Expr::CallableCall {
                result_callable_sigs,
                ..
            } => result_callable_sigs.clone(),
            Expr::Signal {
                result_callable_sigs,
                ..
            } => result_callable_sigs.clone(),
            Expr::DirectCall { function, .. } => self
                .functions
                .get(function.0 as usize)
                .map_or_else(|| vec![None], |symbol| symbol.return_callable_sigs.clone()),
            Expr::GenericCall { generic, .. } => self
                .generic_symbols
                .get(generic.0 as usize)
                .map_or_else(|| vec![None], |symbol| symbol.return_callable_sigs.clone()),
            Expr::If {
                then_branch,
                else_branch,
                ..
            } => {
                let then_signatures = self.expr_result_callable_signatures(then_branch);
                if then_signatures == self.expr_result_callable_signatures(else_branch) {
                    then_signatures
                } else {
                    vec![None; self.expr_kinds(expr).len()]
                }
            }
            // A join keeps a callable's signature only when every way out
            // agrees on it: otherwise an untyped callable could reach a typed
            // binding through the other.
            Expr::Handle { body, restart, .. } => {
                let body_signatures = self.expr_result_callable_signatures(body);
                if body_signatures == restart.result_callable_sigs {
                    body_signatures
                } else {
                    vec![None; self.expr_kinds(expr).len()]
                }
            }
            // A block's exit procedure takes untyped callables, so a block
            // with one produces untyped callables.
            Expr::Block {
                exit: Some(exit), ..
            } => vec![None; exit.result_kinds.len()],
            Expr::Block { body, .. } => self.expr_result_callable_signatures(&body.result),
            Expr::Discard { .. } => Vec::new(),
            Expr::Loop { .. } => Vec::new(),
            _ => vec![self.expr_callable_signature(expr)],
        }
    }

    pub(super) fn resolve_class(&self, name: &str) -> Option<&Class> {
        if BuiltinValueClass::from_name(name).is_some()
            && let Some(class) = self.classes.iter().find(|class| {
                class.name == name && matches!(class.origin, ClassOrigin::BuiltinValue { .. })
            })
        {
            return Some(class);
        }
        self.classes.iter().find(|class| class.name == name)
    }

    pub(super) fn builtin_value_class(&self, kind: BuiltinValueClass) -> Option<ClassId> {
        self.classes
            .iter()
            .find(|class| class.origin == ClassOrigin::BuiltinValue { kind })
            .map(|class| class.id)
            .or_else(|| {
                let source_count = self.classes.len();
                let host_count = self.host_registry.classes.len();
                let index = source_count
                    .checked_add(host_count)?
                    .checked_add(kind.index())?;
                Some(ClassId(u32::try_from(index).ok()?))
            })
    }

    pub(super) fn kind_for_builtin_class(&self, class: ClassId) -> Option<ValueKind> {
        match self.classes.get(class.0 as usize)?.origin {
            ClassOrigin::BuiltinValue { kind } => builtin_value_kind(kind, class),
            ClassOrigin::ObjectRoot
            | ClassOrigin::Native
            | ClassOrigin::Condition { .. }
            | ClassOrigin::HostBacked { .. } => None,
        }
    }

    pub(super) fn value_kind_class(&self, kind: ValueKind) -> Option<ClassId> {
        match kind {
            ValueKind::String(class) | ValueKind::Symbol(class) | ValueKind::Vector(class) => {
                Some(class)
            }
            // `<i32>` and `<u32>` are limited `<integer>` types, not classes.
            ValueKind::I64 | ValueKind::I32 | ValueKind::U32 => {
                self.builtin_value_class(BuiltinValueClass::Integer)
            }
            ValueKind::F64 => self.builtin_value_class(BuiltinValueClass::DoubleFloat),
            ValueKind::F32 => self.builtin_value_class(BuiltinValueClass::SingleFloat),
            ValueKind::Object(class) => Some(class),
            ValueKind::ClassObject(_) => self.builtin_value_class(BuiltinValueClass::Class),
            ValueKind::GenericFunctionObject(_) => {
                self.builtin_value_class(BuiltinValueClass::GenericFunction)
            }
            ValueKind::MethodObject(_) => self.builtin_value_class(BuiltinValueClass::Method),
            ValueKind::SlotDescriptorObject { .. } => {
                self.builtin_value_class(BuiltinValueClass::SlotDescriptor)
            }
            ValueKind::Bool => self.builtin_value_class(BuiltinValueClass::Boolean),
            ValueKind::Char => self.builtin_value_class(BuiltinValueClass::Character),
            ValueKind::Position => self.builtin_value_class(BuiltinValueClass::StringPosition),
            ValueKind::Callable | ValueKind::KnownCallable(_) => {
                self.builtin_value_class(BuiltinValueClass::Function)
            }
            ValueKind::Any | ValueKind::Union(_) | ValueKind::Error => None,
        }
    }

    pub(super) fn has_accessor(&self, name: &str) -> bool {
        if self.kernel_scope {
            return false;
        }
        self.classes.iter().any(|class| {
            class
                .direct_slots
                .iter()
                .any(|slot| slot.accessor.name == name)
        })
    }

    pub(super) fn resolve_function_type_detail(
        &mut self,
        annotation: Option<&ast::TypeExpr>,
        default: ValueKind,
    ) -> ResolvedType {
        annotation.map_or(
            ResolvedType {
                kind: default,
                callable_signature: None,
                range: None,
            },
            |annotation| self.resolve_type_annotation_detail(annotation),
        )
    }

    pub(super) fn resolve_type_annotation_detail(
        &mut self,
        annotation: &ast::TypeExpr,
    ) -> ResolvedType {
        let mut diagnostics = Vec::new();
        let resolved = self.resolve_type_expr(annotation, &mut diagnostics);
        self.diagnostics.extend(diagnostics);
        resolved
    }

    pub(super) fn resolve_result_annotation_detail(
        &mut self,
        annotation: &ast::ResultAnnotation,
    ) -> ResolvedResults {
        let mut diagnostics = Vec::new();
        let resolved = self.resolve_result_types(&annotation.values, &mut diagnostics);
        self.diagnostics.extend(diagnostics);
        resolved
    }

    /// Resolves a definition's result annotation: its declared kinds
    /// (`None` for an open result, which the body's kinds fill in), and the
    /// callable signatures and limited ranges beside them.
    pub(super) fn resolve_declared_results(
        &mut self,
        annotation: Option<&ast::ResultAnnotation>,
    ) -> DeclaredResults {
        match annotation {
            Some(annotation) => {
                let resolved = self.resolve_result_annotation_detail(annotation);
                DeclaredResults {
                    kinds: Some(resolved.kinds),
                    callable_sigs: resolved.callable_sigs,
                    ranges: resolved.ranges,
                }
            }
            None => {
                let open = provisional_open_result_kinds().len();
                DeclaredResults {
                    kinds: None,
                    callable_sigs: vec![None; open],
                    ranges: vec![None; open],
                }
            }
        }
    }

    pub(super) fn resolve_type_annotation_detail_in_context(
        &self,
        ctx: &mut FunctionContext,
        annotation: &ast::TypeExpr,
    ) -> ResolvedType {
        self.resolve_type_expr(annotation, &mut ctx.diagnostics)
    }

    /// Resolves `type-union(...)`, `false-or(...)` or `singleton(...)`.
    ///
    /// As in Dylan, a union's values are those of any member, and
    /// `false-or(t)` is `type-union(t, singleton(#f))`. Its members are
    /// flattened and each kept once; a union some kind holds exactly is that
    /// kind (`false-or(<boolean>)` is a `<boolean>`, `type-union(<a>)` an
    /// `<a>`), and any other is a [`ValueKind::Union`], whose values are
    /// boxed `<object>`s checked against it where they meet a declaration.
    pub(super) fn resolve_union(
        &self,
        annotation: &ast::TypeExpr,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> ResolvedType {
        let plain = |kind| ResolvedType {
            kind,
            callable_signature: None,
            range: None,
        };
        let mut members = Vec::new();
        if !self.union_members(annotation, &mut members, diagnostics) {
            return plain(ValueKind::Error);
        }
        let union = TypeObject::union(members);
        // The lattice holds a union exactly while its atoms fit: a class or
        // a range is one, `<boolean>` two (`#f` and `#t`). A larger one
        // would widen, and the declaration would no longer be its members.
        let table = ClassTable(&self.classes);
        let atoms = match &union {
            TypeObject::Union(members) => members
                .iter()
                .map(|member| {
                    type_object_type(member, &table)
                        .atoms()
                        .map_or(1, <[Atom]>::len)
                })
                .sum(),
            _ => 1,
        };
        if atoms > MAX_ATOMS {
            diagnostics.push(
                Diagnostic::error(annotation.span(), DiagnosticCode::UnionTooLarge)
                    .with_arg(DiagnosticArg::text("union", annotation.to_string()))
                    .with_arg(DiagnosticArg::unsigned(
                        "max",
                        u64::try_from(MAX_ATOMS).unwrap_or(u64::MAX),
                    )),
            );
            return plain(ValueKind::Error);
        }
        match &union {
            TypeObject::Class(class) => {
                return plain(match self.kind_for_builtin_class(*class) {
                    _ if *class == OBJECT_CLASS_ID => ValueKind::Any,
                    Some(kind) => kind,
                    None => ValueKind::Object(*class),
                });
            }
            TypeObject::LimitedInteger { range, named } => {
                return match named {
                    Some(limited) => plain(limited_integer_kind(*limited)),
                    None => ResolvedType {
                        kind: ValueKind::I64,
                        callable_signature: None,
                        range: Some(*range),
                    },
                };
            }
            TypeObject::Subclass(_) | TypeObject::Singleton(_) | TypeObject::Union(_) => {}
        }
        // The kinds a union might be exactly: a boolean, an integer, any
        // object, or one of its member classes (holding its subclasses).
        let class_kind = |class: ClassId| match self.kind_for_builtin_class(class) {
            _ if class == OBJECT_CLASS_ID => ValueKind::Any,
            Some(kind) => kind,
            None => ValueKind::Object(class),
        };
        let members = match &union {
            TypeObject::Union(members) => members.as_slice(),
            member => core::slice::from_ref(member),
        };
        let candidates = [ValueKind::Bool, ValueKind::I64, ValueKind::Any]
            .into_iter()
            .chain(members.iter().filter_map(|member| match member {
                TypeObject::Class(class) => Some(class_kind(*class)),
                _ => None,
            }))
            .collect::<Vec<_>>();
        let unions = self.unions.borrow();
        let ty = type_object_type(&union, &ClassTable(&self.classes));
        if let Some(kind) = candidates
            .into_iter()
            .find(|kind| kind_type_in(&self.classes, &unions, *kind) == ty)
        {
            return plain(kind);
        }
        drop(unions);
        plain(ValueKind::Union(self.intern_union(union)))
    }

    /// Appends the members of `ty` to `out`, reporting one a union cannot
    /// hold; returns whether every member resolved.
    pub(super) fn union_members(
        &self,
        ty: &ast::TypeExpr,
        out: &mut Vec<TypeObject>,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> bool {
        let reject = |diagnostics: &mut Vec<Diagnostic>| {
            diagnostics.push(
                Diagnostic::error(ty.span(), DiagnosticCode::UnionMemberType)
                    .with_arg(DiagnosticArg::text("member", ty.to_string())),
            );
            false
        };
        match ty {
            ast::TypeExpr::Union { members, .. } => {
                // Every member is resolved, so each bad one is reported.
                let mut ok = true;
                for member in members {
                    ok &= self.union_members(member, out, diagnostics);
                }
                ok
            }
            ast::TypeExpr::FalseOr { base, .. } => {
                let ok = self.union_members(base, out, diagnostics);
                out.push(TypeObject::Singleton(SingletonValue::Boolean(false)));
                ok
            }
            ast::TypeExpr::Singleton { value, .. } => {
                out.push(TypeObject::Singleton(match value {
                    ast::SingletonLiteral::Boolean(value) => SingletonValue::Boolean(*value),
                    ast::SingletonLiteral::Integer(value) => SingletonValue::Integer(*value),
                    ast::SingletonLiteral::Unsupported(_) => return reject(diagnostics),
                }));
                true
            }
            ast::TypeExpr::ClassObject { .. } | ast::TypeExpr::Callable { .. } => {
                reject(diagnostics)
            }
            ast::TypeExpr::Named { .. } | ast::TypeExpr::Limited(_) => {
                let resolved = self.resolve_type_expr(ty, diagnostics);
                let member = match resolved.kind {
                    ValueKind::Error => return false,
                    ValueKind::Any => TypeObject::Class(OBJECT_CLASS_ID),
                    ValueKind::I32 => TypeObject::named(LimitedInteger::I32),
                    ValueKind::U32 => TypeObject::named(LimitedInteger::U32),
                    ValueKind::I64 if resolved.range.is_some() => {
                        TypeObject::limited(resolved.range.unwrap_or(IntRange::INTEGER))
                    }
                    ValueKind::ClassObject(_) => return reject(diagnostics),
                    kind => match self.value_kind_class(kind) {
                        Some(class) => TypeObject::Class(class),
                        None => return reject(diagnostics),
                    },
                };
                out.push(member);
                true
            }
        }
    }

    /// The id of the union type `union`, interned so each union a program
    /// writes has one, whichever pass of lowering resolves it.
    pub(super) fn intern_union(&self, union: TypeObject) -> UnionId {
        let mut unions = self.unions.borrow_mut();
        let index = unions
            .iter()
            .position(|known| known.same_type(&union))
            .unwrap_or_else(|| {
                unions.push(union);
                unions.len() - 1
            });
        UnionId(u32::try_from(index).unwrap_or(u32::MAX))
    }

    /// Resolves a source type to the value kind sem gives it, the signature
    /// of a callable type, and the range of a limited integer type,
    /// reporting what does not resolve into `diagnostics`.
    pub(super) fn resolve_type_expr(
        &self,
        annotation: &ast::TypeExpr,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> ResolvedType {
        let plain = |kind| ResolvedType {
            kind,
            callable_signature: None,
            range: None,
        };
        match annotation {
            ast::TypeExpr::Named { name, span } => {
                plain(self.resolve_type_name_with_sink(name, false, *span, diagnostics))
            }
            ast::TypeExpr::ClassObject { name, span } => {
                plain(self.resolve_type_name_with_sink(name, true, *span, diagnostics))
            }
            ast::TypeExpr::Callable { signature, .. } => {
                let params = self.resolve_result_types(&signature.params, diagnostics);
                let results = self.resolve_result_types(&signature.results.values, diagnostics);
                for (index, (name, ty)) in signature.keywords.iter().enumerate() {
                    if signature.keywords[..index]
                        .iter()
                        .any(|(earlier, _)| earlier == name)
                    {
                        diagnostics.push(
                            Diagnostic::error(ty.span(), DiagnosticCode::DuplicateKeywordArgument)
                                .with_arg(DiagnosticArg::text("keyword", name.clone())),
                        );
                    }
                }
                let keyword_types = signature
                    .keywords
                    .iter()
                    .map(|(_, ty)| ty.clone())
                    .collect::<Vec<_>>();
                let keyword_kinds = self.resolve_result_types(&keyword_types, diagnostics);
                let keywords = signature
                    .keywords
                    .iter()
                    .zip(keyword_kinds.kinds)
                    .map(|((name, _), kind)| CallableKeyword {
                        name: name.clone(),
                        kind,
                    })
                    .collect::<Vec<_>>();
                // A call through a callable value checks its class results
                // by casts and its arguments at the callee's entry; neither
                // checks a union yet.
                let written = signature
                    .params
                    .iter()
                    .chain(&signature.results.values)
                    .chain(signature.keywords.iter().map(|(_, ty)| ty));
                let kinds = params
                    .kinds
                    .iter()
                    .chain(&results.kinds)
                    .chain(keywords.iter().map(|keyword| &keyword.kind));
                let mut has_union = false;
                for (written, kind) in written.zip(kinds) {
                    if matches!(kind, ValueKind::Union(_)) {
                        has_union = true;
                        diagnostics.push(
                            Diagnostic::error(written.span(), DiagnosticCode::UnionInCallableType)
                                .with_arg(DiagnosticArg::text("union", written.to_string())),
                        );
                    }
                }
                if has_union {
                    return plain(ValueKind::Error);
                }
                ResolvedType {
                    kind: ValueKind::Callable,
                    callable_signature: Some(CallableSignature {
                        params: params.kinds,
                        param_sigs: params.callable_sigs,
                        param_ranges: params.ranges,
                        results: results.kinds,
                        result_sigs: results.callable_sigs,
                        result_ranges: results.ranges,
                        keywords,
                        rest: false,
                    }),
                    range: None,
                }
            }
            ast::TypeExpr::Union { .. }
            | ast::TypeExpr::FalseOr { .. }
            | ast::TypeExpr::Singleton { .. } => self.resolve_union(annotation, diagnostics),
            ast::TypeExpr::Limited(limited) => match self.resolve_limited(limited, diagnostics) {
                Some(range) => ResolvedType {
                    kind: ValueKind::I64,
                    callable_signature: None,
                    range: (range != IntRange::INTEGER).then_some(range),
                },
                None => plain(ValueKind::Error),
            },
        }
    }

    pub(super) fn resolve_result_types(
        &self,
        types: &[ast::TypeExpr],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> ResolvedResults {
        let mut resolved = ResolvedResults::default();
        for ty in types {
            let ty = self.resolve_type_expr(ty, diagnostics);
            resolved.kinds.push(ty.kind);
            resolved.callable_sigs.push(ty.callable_signature);
            resolved.ranges.push(ty.range);
        }
        resolved
    }

    /// Resolves `limited(<integer>, min: m, max: n)` to its range, or reports
    /// why it names no limited integer type and returns `None`.
    ///
    /// Only `<integer>` can be limited. `min:` and `max:` may each appear
    /// once, with an `<integer>` literal, and the range must not be empty.
    pub(super) fn resolve_limited(
        &self,
        limited: &ast::LimitedTypeExpr,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Option<IntRange> {
        let start = diagnostics.len();
        if limited.base.name() != Some(BuiltinValueClass::Integer.name()) {
            diagnostics.push(
                Diagnostic::error(limited.base.span(), DiagnosticCode::LimitedTypeBase)
                    .with_arg(DiagnosticArg::text("base", limited.base.to_string())),
            );
        }
        let mut range = IntRange::INTEGER;
        for (index, option) in limited.options.iter().enumerate() {
            let repeated = limited.options[..index]
                .iter()
                .any(|earlier| earlier.keyword == option.keyword);
            let bound = match option.keyword.as_str() {
                "min" if !repeated => &mut range.min,
                "max" if !repeated => &mut range.max,
                _ => {
                    diagnostics.push(
                        Diagnostic::error(option.span, DiagnosticCode::LimitedTypeOption)
                            .with_arg(DiagnosticArg::text("option", option.keyword.clone())),
                    );
                    continue;
                }
            };
            match option.value {
                Some(value) => *bound = Some(value),
                None => diagnostics.push(
                    Diagnostic::error(option.span, DiagnosticCode::LimitedTypeBound)
                        .with_arg(DiagnosticArg::text("option", option.keyword.clone()))
                        .with_arg(DiagnosticArg::text("bound", option.text.clone())),
                ),
            }
        }
        if range.is_empty() {
            diagnostics.push(
                Diagnostic::error(limited.span, DiagnosticCode::EmptyLimitedType)
                    .with_arg(DiagnosticArg::text("type", limited_type_name(range))),
            );
        }
        (diagnostics.len() == start).then_some(range)
    }

    /// Resolves a method parameter's specializer and the value kind the
    /// method body sees for it.
    ///
    /// An abstract numeric specializer such as `<real>` covers integers and
    /// floats, which have different unboxed representations. The parameter
    /// keeps the generic's scalar kind when the generic fixes one (a `<real>`
    /// method on a `<double-float>` generic receives an f64); otherwise it
    /// receives the boxed `<object>` value that dispatch already classified.
    ///
    /// A limited type such as `<u32>` or `limited(<integer>, min: 0)` is not
    /// a class, so it can only restate the generic's own parameter type
    /// (or, for `limited(<integer>, ...)`, a wider range); it then
    /// specializes on `<integer>`. Unlike Dylan, methods do not dispatch on
    /// ranges.
    /// Resolves the type of a method's keyword parameter `param`, reporting
    /// one that is not its generic's, of kind `generic_kind` and range
    /// `generic_range`. Its specializer is `<object>`: dispatch does not
    /// look at keywords.
    pub(super) fn method_keyword_kind(
        &mut self,
        ctx: &mut FunctionContext,
        method: &ast::Method,
        param: &ast::MethodParam,
        generic_kind: Option<ValueKind>,
        generic_range: Option<IntRange>,
    ) -> (MethodSpecializer, ValueKind) {
        let Some(written) = &param.specializer else {
            return (Some(OBJECT_CLASS_ID), ValueKind::Error);
        };
        let resolved = self.resolve_type_annotation_detail(written);
        let expected = generic_kind.unwrap_or(ValueKind::Any);
        if resolved.kind != ValueKind::Error
            && generic_kind != Some(ValueKind::Error)
            && (resolved.kind != expected || resolved.range != generic_range)
        {
            ctx.diagnostics.push(
                Diagnostic::error(written.span(), DiagnosticCode::MethodKeywordTypeMismatch)
                    .with_arg(DiagnosticArg::text("keyword", param.name.clone()))
                    .with_arg(DiagnosticArg::text("generic", method.name.clone()))
                    .with_arg(DiagnosticArg::text(
                        "expected",
                        generic_range.map_or_else(|| self.kind_name(expected), limited_type_name),
                    ))
                    .with_arg(DiagnosticArg::text("actual", written.to_string())),
            );
            return (Some(OBJECT_CLASS_ID), ValueKind::Error);
        }
        (Some(OBJECT_CLASS_ID), resolved.kind)
    }

    pub(super) fn resolve_method_specializer(
        &mut self,
        param: &ast::MethodParam,
        generic_kind: Option<ValueKind>,
        generic_range: Option<IntRange>,
    ) -> (MethodSpecializer, ValueKind) {
        // Lowering to the AST reported a parameter it found no class for.
        let Some(specializer) = &param.specializer else {
            return (Some(ClassId(u32::MAX)), ValueKind::Error);
        };
        let class_name = match specializer {
            ast::TypeExpr::Named { name, .. } => name.as_str(),
            limited => {
                let resolved = self.resolve_type_annotation_detail(limited);
                if resolved.kind == ValueKind::Error {
                    return (Some(ClassId(u32::MAX)), ValueKind::Error);
                }
                // A method may accept more than its generic's range, as a
                // parameter may widen, but never less: sends check only the
                // generic's range, and dispatch does not select on ranges.
                let widens = match (resolved.range, generic_range) {
                    (None, _) => true,
                    (Some(own), Some(sent)) => own.includes(sent),
                    (Some(_), None) => false,
                };
                if generic_kind != Some(resolved.kind) || !widens {
                    self.diagnostics.push(
                        Diagnostic::error(param.span, DiagnosticCode::LimitedTypeSpecializer)
                            .with_arg(DiagnosticArg::text("type", limited.to_string())),
                    );
                    return (Some(ClassId(u32::MAX)), ValueKind::Error);
                }
                return (
                    self.builtin_value_class(BuiltinValueClass::Integer),
                    resolved.kind,
                );
            }
        };
        if class_name == "<object>" {
            return (Some(OBJECT_CLASS_ID), ValueKind::Any);
        }
        if let Some(limited) = LimitedInteger::from_name(class_name) {
            let kind = limited_integer_kind(limited);
            if generic_kind != Some(kind) {
                self.diagnostics.push(
                    Diagnostic::error(param.span, DiagnosticCode::LimitedTypeSpecializer)
                        .with_arg(DiagnosticArg::text("type", limited.name())),
                );
                return (Some(ClassId(u32::MAX)), ValueKind::Error);
            }
            return (self.builtin_value_class(BuiltinValueClass::Integer), kind);
        }
        let Some(class) = self.resolve_class(class_name) else {
            self.diagnostics.push(
                Diagnostic::error(specializer.span(), DiagnosticCode::UnresolvedClass)
                    .with_arg(DiagnosticArg::text("class", class_name)),
            );
            return (Some(ClassId(u32::MAX)), ValueKind::Error);
        };
        let (class_id, origin) = (class.id, class.origin);
        // A class specializer on a limited-integer parameter would hand the
        // body a `<u32>` it declared as, say, `<integer>`, changing what its
        // arithmetic means; methods restate the limited type instead.
        if let Some(limited @ (ValueKind::I32 | ValueKind::U32)) = generic_kind
            && class_id != OBJECT_CLASS_ID
        {
            self.diagnostics.push(
                Diagnostic::error(param.span, DiagnosticCode::LimitedParameterSpecializer)
                    .with_arg(DiagnosticArg::text("type", self.kind_name(limited))),
            );
            return (Some(class_id), ValueKind::Error);
        }
        // A numeric specializer on a generic that fixes a scalar kind sees
        // that kind: a `<real>` method on a `<double-float>` generic gets the
        // f64.
        if let ClassOrigin::BuiltinValue { kind } = origin
            && kind.is_numeric()
            && let Some(scalar) = generic_kind.filter(|kind| kind.is_number())
        {
            return (Some(class_id), scalar);
        }
        if let ClassOrigin::BuiltinValue { kind } = origin
            && kind.is_numeric()
            && self.kind_for_builtin_class(class_id).is_none()
        {
            return (Some(class_id), ValueKind::Any);
        }
        let kind = self
            .kind_for_builtin_class(class_id)
            .unwrap_or(ValueKind::Object(class_id));
        (Some(class_id), kind)
    }

    pub(super) fn resolve_type_name(
        &mut self,
        type_name: &str,
        class_object: bool,
        span: Span,
    ) -> ValueKind {
        let mut diagnostics = Vec::new();
        let kind =
            self.resolve_type_name_with_sink(type_name, class_object, span, &mut diagnostics);
        self.diagnostics.extend(diagnostics);
        kind
    }

    pub(super) fn resolve_type_name_with_sink(
        &self,
        type_name: &str,
        class_object: bool,
        span: Span,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> ValueKind {
        let unresolved = |diagnostics: &mut Vec<Diagnostic>| {
            diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::UnresolvedClass)
                    .with_arg(DiagnosticArg::text("class", type_name)),
            );
            ValueKind::Error
        };
        // A kernel class resolves by its kind, not by looking for its class
        // among those defined so far: annotations resolved before the kernel
        // classes are added, such as slot types, still find it.
        let builtin = BuiltinValueClass::from_name(type_name)
            .and_then(|kind| Some((kind, self.builtin_value_class(kind)?)));
        if class_object {
            return builtin
                .map(|(_, class)| class)
                .or_else(|| self.condition_class(ConditionClass::from_name(type_name)?))
                .or_else(|| self.resolve_class(type_name).map(|class| class.id))
                .map_or_else(|| unresolved(diagnostics), ValueKind::ClassObject);
        }
        if let Some((kind, class)) = builtin {
            return builtin_value_kind(kind, class).unwrap_or_else(|| {
                diagnostics.push(
                    Diagnostic::error(span, DiagnosticCode::AbstractNumericTypeUnsupported)
                        .with_arg(DiagnosticArg::text("class", type_name)),
                );
                ValueKind::Error
            });
        }
        match type_name {
            "<object>" => ValueKind::Any,
            "<i32>" => ValueKind::I32,
            "<u32>" => ValueKind::U32,
            // `<callable>` names a callable value without a signature, as
            // `<function>`, the class of every one, does.
            "<callable>" => ValueKind::Callable,
            name => self
                .resolve_class(name)
                .map(|class| class.id)
                .or_else(|| self.condition_class(ConditionClass::from_name(name)?))
                .map_or_else(|| unresolved(diagnostics), ValueKind::Object),
        }
    }

    pub(super) fn kinds_match(&self, expected: ValueKind, actual: ValueKind) -> bool {
        if let ValueKind::Union(union) = expected {
            return union_holds(&self.classes, &self.unions.borrow(), union, actual);
        }
        kind_holds(
            expected,
            actual,
            |class, ancestor| self.is_same_or_subclass(class, ancestor),
            |kind| self.value_kind_class(kind),
        )
    }

    /// Joins the result kinds of two control-flow arms; see [`join_arm_kinds`].
    pub(super) fn join_arm_kinds(
        &self,
        lhs: &[ValueKind],
        rhs: &[ValueKind],
    ) -> Option<Vec<ValueKind>> {
        join_arm_kinds(&self.classes, lhs, rhs, |expected, actual| {
            self.kinds_match(expected, actual)
        })
    }

    pub(super) fn generic_specializer_matches(
        &self,
        expected: ValueKind,
        specializer: MethodSpecializer,
    ) -> bool {
        let Some(specializer) = specializer else {
            return matches!(expected, ValueKind::Any | ValueKind::Error);
        };
        match expected {
            ValueKind::Any | ValueKind::Error => true,
            ValueKind::Object(class) => self.is_same_or_subclass(specializer, class),
            ValueKind::String(class) | ValueKind::Symbol(class) | ValueKind::Vector(class) => {
                self.is_same_or_subclass(specializer, class)
            }
            // A scalar argument reaches every method specialized on its
            // class or a superclass, such as `<float>` or `<real>` for an
            // f64.
            ValueKind::I64
            | ValueKind::F64
            | ValueKind::I32
            | ValueKind::U32
            | ValueKind::F32
            | ValueKind::Bool
            | ValueKind::Char
            | ValueKind::Position => self
                .value_kind_class(expected)
                .is_some_and(|class| self.is_same_or_subclass(class, specializer)),
            // A callable reaches methods on `<function>` and `<object>`.
            ValueKind::Callable | ValueKind::KnownCallable(_) => self
                .value_kind_class(expected)
                .is_some_and(|class| self.is_same_or_subclass(class, specializer)),
            // A generic parameter never declares a union.
            ValueKind::ClassObject(_)
            | ValueKind::GenericFunctionObject(_)
            | ValueKind::MethodObject(_)
            | ValueKind::SlotDescriptorObject { .. }
            | ValueKind::Union(_) => false,
        }
    }

    pub(super) fn generic_argument_matches(&self, expected: ValueKind, actual: ValueKind) -> bool {
        match expected {
            // A boxed `<object>` is an `<object>` too. A parameter whose
            // methods all specialize on object classes takes runtime
            // objects, so a send unboxes it, and finds no method when it
            // holds a number. A number or callable itself is rejected here:
            // no method can ever take it.
            ValueKind::Any => matches!(
                actual,
                ValueKind::Any
                    | ValueKind::Object(_)
                    | ValueKind::String(_)
                    | ValueKind::Symbol(_)
                    | ValueKind::Vector(_)
                    | ValueKind::ClassObject(_)
                    | ValueKind::GenericFunctionObject(_)
                    | ValueKind::MethodObject(_)
                    | ValueKind::SlotDescriptorObject { .. }
                    | ValueKind::Error
            ),
            ValueKind::Object(expected) => {
                self.value_kind_class(actual)
                    .is_some_and(|actual| self.is_same_or_subclass(actual, expected))
                    || matches!(actual, ValueKind::Error)
            }
            ValueKind::String(expected)
            | ValueKind::Symbol(expected)
            | ValueKind::Vector(expected) => {
                self.value_kind_class(actual)
                    .is_some_and(|actual| self.is_same_or_subclass(actual, expected))
                    || matches!(actual, ValueKind::Error)
            }
            ValueKind::Error => true,
            ValueKind::Callable => matches!(
                actual,
                ValueKind::Callable | ValueKind::KnownCallable(_) | ValueKind::Error
            ),
            ValueKind::I64 => matches!(actual, ValueKind::I64 | ValueKind::I32 | ValueKind::U32),
            ValueKind::F64
            | ValueKind::I32
            | ValueKind::U32
            | ValueKind::F32
            | ValueKind::Bool
            | ValueKind::Char
            | ValueKind::Position
            | ValueKind::ClassObject(_)
            | ValueKind::GenericFunctionObject(_)
            | ValueKind::MethodObject(_)
            | ValueKind::SlotDescriptorObject { .. }
            | ValueKind::KnownCallable(_)
            | ValueKind::Union(_) => expected == actual,
        }
    }

    pub(super) fn is_same_or_subclass(&self, actual: ClassId, expected: ClassId) -> bool {
        is_same_or_subclass_in_classes(&self.classes, actual, expected)
    }

    pub(super) fn classes_may_overlap(&self, left: ClassId, right: ClassId) -> bool {
        self.is_same_or_subclass(left, right) || self.is_same_or_subclass(right, left)
    }

    pub(super) fn kind_name(&self, kind: ValueKind) -> String {
        match kind {
            ValueKind::Any => "<object>".into(),
            ValueKind::I64 => "<integer>".into(),
            ValueKind::F64 => "<double-float>".into(),
            ValueKind::I32 => "<i32>".into(),
            ValueKind::U32 => "<u32>".into(),
            ValueKind::F32 => "<single-float>".into(),
            ValueKind::Bool => "<boolean>".into(),
            ValueKind::Char => "<character>".into(),
            ValueKind::Position => "<string-position>".into(),
            ValueKind::Callable => "<callable>".into(),
            ValueKind::String(_) => "<string>".into(),
            ValueKind::Symbol(_) => "<symbol>".into(),
            ValueKind::Vector(_) => "<vector>".into(),
            ValueKind::GenericFunctionObject(generic) => {
                self.generic_symbols.get(generic.0 as usize).map_or_else(
                    || format!("generic-function-object#{}", generic.0),
                    |symbol| format!("generic-function object `{}`", symbol.name),
                )
            }
            ValueKind::MethodObject(method) => self.methods.get(method.0 as usize).map_or_else(
                || format!("method-object#{}", method.0),
                |method| format!("method object m{}", method.id.0),
            ),
            ValueKind::SlotDescriptorObject { class, slot } => self
                .classes
                .get(class.0 as usize)
                .and_then(|class| class.effective_slots.get(slot.0 as usize))
                .map_or_else(
                    || format!("slot-descriptor#{}.{}", class.0, slot.0),
                    |slot| format!("slot descriptor `{}`", slot.name),
                ),
            ValueKind::Object(class) => self
                .classes
                .get(class.0 as usize)
                .map_or_else(|| format!("class#{}", class.0), |class| class.name.clone()),
            ValueKind::ClassObject(class) => self.classes.get(class.0 as usize).map_or_else(
                || format!("class-object#{}", class.0),
                |class| format!("class object {}", class.name),
            ),
            ValueKind::KnownCallable(callable) => self.callable_name(callable),
            ValueKind::Union(union) => self.unions.borrow().get(union.0 as usize).map_or_else(
                || format!("union#{}", union.0),
                |union| union.display(&ClassTable(&self.classes)).to_string(),
            ),
            ValueKind::Error => "<error>".into(),
        }
    }

    pub(super) fn known_callable_signature(
        &self,
        callable: KnownCallable,
    ) -> Option<CallableSignature> {
        match callable {
            KnownCallable::DirectFunction(function) => {
                self.functions.get(function.0 as usize).map(|function| {
                    let names = self
                        .keyword_functions
                        .iter()
                        .find(|(owner, _)| *owner == function.name)
                        .map(|(_, signature)| keyword_names(signature))
                        .unwrap_or_default();
                    split_keywords(
                        CallableSignature {
                            params: function.param_kinds.clone(),
                            param_sigs: function.param_callable_sigs.clone(),
                            param_ranges: function.param_ranges.clone(),
                            results: function.return_kinds.clone(),
                            result_sigs: function.return_callable_sigs.clone(),
                            result_ranges: function.return_ranges.clone(),
                            keywords: Vec::new(),
                            rest: function.rest,
                        },
                        names,
                    )
                })
            }
            KnownCallable::GenericFunction(generic) => {
                self.generic_symbols.get(generic.0 as usize).map(|generic| {
                    let params = (0..generic.arity())
                        .map(|index| self.generic_callable_arg_kind(generic.id, index))
                        .collect::<Vec<_>>();
                    split_keywords(
                        CallableSignature {
                            param_sigs: vec![None; params.len()],
                            param_ranges: generic.param_ranges.clone(),
                            params,
                            results: generic.return_kinds.clone(),
                            result_sigs: generic.return_callable_sigs.clone(),
                            result_ranges: generic.return_ranges.clone(),
                            keywords: Vec::new(),
                            rest: false,
                        },
                        self.generic_keyword_names(generic),
                    )
                })
            }
        }
    }

    pub(super) fn callable_signatures_match(
        &self,
        expected: Option<&CallableSignature>,
        actual: Option<&CallableSignature>,
    ) -> bool {
        let Some(expected) = expected else {
            return true;
        };
        let Some(actual) = actual else {
            return false;
        };
        self.callable_signature_mismatch(expected, actual).is_none()
    }

    /// Returns why a callable of signature `actual` cannot be called as
    /// `expected`, or `None` when it can.
    ///
    /// Callable subtyping is [`Contract::check_replaces`]'s rule: each
    /// parameter must accept at least every value callers may pass
    /// (contravariance) and each result must be at most what callers rely
    /// on (covariance). A parameter or result that is itself a typed
    /// callable compares its own signature by the same rule, flipped for a
    /// parameter; an untyped `<callable>` stands in only where no signature
    /// is relied on. On top of that, a callable's ABI fixes its register
    /// kinds and nothing adapts one signature to another, so each pair must
    /// also share a register type: `<i32>` does not stand in for
    /// `<integer>`, nor a class for `<object>`, though every class shares
    /// one.
    pub(super) fn callable_signature_mismatch(
        &self,
        expected: &CallableSignature,
        actual: &CallableSignature,
    ) -> Option<SignatureMismatch> {
        // A value's typed entry takes its keywords, boxed, after its
        // required parameters, so callers must agree on them exactly.
        // A caller makes a `#rest` parameter's vector itself, so a value
        // taking one never stands in for one that does not, nor the other
        // way round, though their register types agree.
        if expected.params.len() != actual.params.len()
            || expected.results.len() != actual.results.len()
            || expected.keywords != actual.keywords
            || expected.rest != actual.rest
        {
            return Some(SignatureMismatch::Incompatible);
        }
        // Callers pass the expected parameter into the callable's own.
        let params = (0..expected.params.len()).map(|index| {
            let (expected, actual) = (expected.param_value(index), actual.param_value(index));
            (
                ContractPosition::Parameter(index),
                expected,
                actual,
                expected,
                actual,
            )
        });
        // The callable's result flows to callers relying on the expected one.
        let results = (0..expected.results.len()).map(|index| {
            let (expected, actual) = (expected.result_value(index), actual.result_value(index));
            (
                ContractPosition::Result(index),
                expected,
                actual,
                actual,
                expected,
            )
        });
        params
            .chain(results)
            .find_map(|(position, expected, actual, from, into)| {
                // A generic whose methods all specialize a parameter on
                // object classes takes only objects there, never the
                // number or boolean a caller passing any `<object>` may:
                // its parameter is narrower, which source has no name for.
                if matches!(position, ContractPosition::Parameter(_))
                    && expected.kind == ValueKind::Any
                    && expected.signature.is_none()
                    && actual.kind == ValueKind::Object(OBJECT_CLASS_ID)
                {
                    return Some(SignatureMismatch::Variance {
                        position,
                        expected: self.kind_name(ValueKind::Any),
                        actual: "an object that is not a number or boolean".into(),
                    });
                }
                if !shares_register_type(expected.kind, actual.kind) {
                    return Some(SignatureMismatch::Incompatible);
                }
                let variance = || SignatureMismatch::Variance {
                    position,
                    expected: self.signature_value_name(expected),
                    actual: self.signature_value_name(actual),
                };
                if !self.kinds_match(into.kind, from.kind) {
                    return Some(if self.kinds_match(from.kind, into.kind) {
                        variance()
                    } else {
                        SignatureMismatch::Incompatible
                    });
                }
                // A limited integer flows only into a range holding its own.
                let holds = match (into.range, from.range) {
                    (None, _) => true,
                    (Some(into), Some(from)) => into.includes(from),
                    (Some(_), None) => false,
                };
                if into.kind == ValueKind::I64 && !holds {
                    return Some(variance());
                }
                // A value whose callers call it with a signature must have
                // one it can be called as.
                let into_signature = self.signature_value_signature(into)?;
                let Some(from_signature) = self.signature_value_signature(from) else {
                    return Some(variance());
                };
                match self.callable_signature_mismatch(&into_signature, &from_signature)? {
                    SignatureMismatch::Variance { .. } => Some(variance()),
                    SignatureMismatch::Incompatible => Some(SignatureMismatch::Incompatible),
                }
            })
    }

    /// The signature callers of a callable `value` may rely on: its declared
    /// one, or a known callable's own.
    pub(super) fn signature_value_signature(
        &self,
        value: SignatureValue<'_>,
    ) -> Option<CallableSignature> {
        match (value.signature, value.kind) {
            (Some(signature), _) => Some(signature.clone()),
            (None, ValueKind::KnownCallable(callable)) => self.known_callable_signature(callable),
            (None, _) => None,
        }
    }

    pub(super) fn signature_value_name(&self, value: SignatureValue<'_>) -> String {
        match (value.signature, value.range) {
            (Some(signature), _) => self.callable_signature_name(signature),
            (None, Some(range)) if value.kind == ValueKind::I64 => limited_type_name(range),
            (None, _) => self.kind_name(value.kind),
        }
    }

    /// Returns the diagnostic for a callable of signature `actual` that
    /// cannot be called as `expected` because one of its parameters or
    /// results is the wrong way round, or `None` when the mismatch is of
    /// another kind, which the caller reports in its own terms.
    pub(super) fn callable_variance_diagnostic(
        &self,
        span: Span,
        expected: &CallableSignature,
        actual: Option<&CallableSignature>,
    ) -> Option<Diagnostic> {
        let Some(SignatureMismatch::Variance {
            position,
            expected: expected_name,
            actual: actual_name,
        }) = self.callable_signature_mismatch(expected, actual?)
        else {
            return None;
        };
        let (code, index, names) = match position {
            ContractPosition::Parameter(index) => (
                DiagnosticCode::CallableParameterVariance,
                index,
                [("accepted", actual_name), ("passed", expected_name)],
            ),
            ContractPosition::Result(index) => (
                DiagnosticCode::CallableResultVariance,
                index,
                [("returned", actual_name), ("relied", expected_name)],
            ),
        };
        let mut diagnostic = Diagnostic::error(span, code)
            .with_arg(DiagnosticArg::text(
                "expected",
                self.callable_signature_name(expected),
            ))
            .with_arg(DiagnosticArg::text(
                "actual",
                self.callable_signature_name(actual?),
            ))
            .with_arg(DiagnosticArg::unsigned(
                "index",
                u64::try_from(index + 1).unwrap_or(u64::MAX),
            ));
        for (name, value) in names {
            diagnostic = diagnostic.with_arg(DiagnosticArg::text(name, value));
        }
        Some(diagnostic)
    }

    /// Returns the diagnostic for a value of `actual_kind`, a callable of
    /// signature `actual` when one is known, held where callers call it as
    /// `expected`, or `None` when it can be called that way: a variance
    /// diagnostic when one of its parameters or results is the wrong way
    /// round, otherwise what `mismatch` builds from the expected and actual
    /// types' names.
    pub(super) fn callable_value_diagnostic(
        &self,
        span: Span,
        expected: &CallableSignature,
        actual_kind: ValueKind,
        actual: Option<&CallableSignature>,
        mismatch: impl FnOnce(String, String) -> Diagnostic,
    ) -> Option<Diagnostic> {
        // A known callable is called with its own signature.
        let known = match (actual, actual_kind) {
            (None, ValueKind::KnownCallable(callable)) => self.known_callable_signature(callable),
            _ => None,
        };
        let actual = actual.or(known.as_ref());
        if matches!(actual_kind, ValueKind::Error)
            || self.callable_signatures_match(Some(expected), actual)
        {
            return None;
        }
        Some(
            self.callable_variance_diagnostic(span, expected, actual)
                .unwrap_or_else(|| {
                    mismatch(
                        self.callable_signature_name(expected),
                        actual.map_or_else(
                            || self.kind_name(actual_kind),
                            |signature| self.callable_signature_name(signature),
                        ),
                    )
                }),
        )
    }

    /// Returns a diagnostic for each typed callable result in `expected`
    /// that the result of `actual_kinds` and `actual_sigs` at the same
    /// position cannot be called as; see [`Self::callable_value_diagnostic`].
    pub(super) fn callable_results_diagnostics(
        &self,
        span: Span,
        expected: &[Option<CallableSignature>],
        actual_kinds: &[ValueKind],
        actual_sigs: &[Option<CallableSignature>],
        mismatch: impl Fn(String, String) -> Diagnostic,
    ) -> Vec<Diagnostic> {
        expected
            .iter()
            .enumerate()
            .filter_map(|(index, expected)| {
                self.callable_value_diagnostic(
                    span,
                    expected.as_ref()?,
                    actual_kinds.get(index).copied().unwrap_or(ValueKind::Error),
                    actual_sigs.get(index).and_then(Option::as_ref),
                    &mismatch,
                )
            })
            .collect()
    }

    pub(super) fn callable_signature_name(&self, signature: &CallableSignature) -> String {
        let mut params = (0..signature.params.len())
            .map(|index| {
                let name = self.signature_value_name(signature.param_value(index));
                if signature.rest && index == signature.required() {
                    format!("#rest {name}")
                } else {
                    name
                }
            })
            .collect::<Vec<_>>();
        for (index, keyword) in signature.keywords.iter().enumerate() {
            let prefix = if index == 0 { "#key " } else { "" };
            params.push(format!(
                "{prefix}{} :: {}",
                keyword.name,
                self.kind_name(keyword.kind)
            ));
        }
        let params = params.join(", ");
        let results = (0..signature.results.len())
            .map(|index| self.signature_value_name(signature.result_value(index)))
            .collect::<Vec<_>>();
        let results = match results.as_slice() {
            [] => "0 values".into(),
            [result] => result.clone(),
            _ => format!("{} values ({})", results.len(), results.join(", ")),
        };
        format!("callable({params}) => {results}")
    }

    pub(super) fn result_kinds_name(&self, kinds: &[ValueKind]) -> String {
        match kinds {
            [] => "0 values".into(),
            [kind] => self.kind_name(*kind),
            _ => {
                let names = kinds
                    .iter()
                    .map(|kind| self.kind_name(*kind))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{} values ({names})", kinds.len())
            }
        }
    }

    pub(super) fn result_kinds_match(&self, expected: &[ValueKind], actual: &[ValueKind]) -> bool {
        expected.len() == actual.len()
            && expected
                .iter()
                .copied()
                .zip(actual.iter().copied())
                .all(|(expected, actual)| self.kinds_match(expected, actual))
    }

    pub(super) fn method_specializer_label(&self, specializer: MethodSpecializer) -> String {
        specializer.map_or_else(
            || "<object>".into(),
            |class| {
                self.classes
                    .get(class.0 as usize)
                    .map_or_else(|| format!("class#{}", class.0), |class| class.name.clone())
            },
        )
    }

    pub(super) fn callable_name(&self, callable: KnownCallable) -> String {
        match callable {
            KnownCallable::DirectFunction(function) => {
                self.functions.get(function.0 as usize).map_or_else(
                    || format!("function#{}", function.0),
                    |symbol| format!("function `{}`", symbol.name),
                )
            }
            KnownCallable::GenericFunction(generic) => {
                self.generic_symbols.get(generic.0 as usize).map_or_else(
                    || format!("generic#{}", generic.0),
                    |symbol| format!("generic `{}`", symbol.name),
                )
            }
        }
    }

    /// The program's function named `name`. A built-in's hidden kernel
    /// function has its name too, but no call of the name finds it.
    pub(super) fn resolve_function(&self, name: &str) -> Option<&FunctionSymbol> {
        if self.kernel_scope {
            return None;
        }
        self.functions[..self.program_functions.min(self.functions.len())]
            .iter()
            .find(|symbol| symbol.name == name)
    }

    pub(super) fn resolve_host_function(&self, name: &str) -> Option<&ResolvedHostFunction> {
        if self.kernel_scope {
            return None;
        }
        self.host_functions
            .iter()
            .find(|function| function.name == name)
    }

    pub(super) fn resolve_constant(&self, name: &str) -> Option<&ConstantSymbol> {
        if self.kernel_scope {
            return None;
        }
        self.constant_symbols
            .iter()
            .find(|symbol| symbol.name == name)
    }

    pub(super) fn generic_param_boxes_scalars(
        &self,
        generic: GenericFunctionId,
        index: usize,
    ) -> bool {
        self.generics
            .get(generic.0 as usize)
            .is_some_and(|generic| {
                let methods = self
                    .dispatch_specializers
                    .iter()
                    .map(|(generic, specializers)| (*generic, specializers.as_slice()));
                generic_param_boxes_scalars_in(&self.classes, methods, generic, index)
            })
    }

    /// Returns the diagnostic for `arg`, passed as argument `index` of
    /// `generic` whose parameter is `declared`, when the generic cannot
    /// take it.
    ///
    /// A parameter whose methods all specialize on object classes carries
    /// runtime objects, so a number, boolean or callable, which only a
    /// boxed `<object>` parameter can carry, has no method to reach: the
    /// diagnostic says so and names the classes the methods take.
    pub(super) fn generic_argument_diagnostic(
        &self,
        arg: &Expr,
        generic: GenericFunctionId,
        index: usize,
        declared: Option<ValueKind>,
    ) -> Option<Diagnostic> {
        let actual = self.expr_kind(arg);
        let unboxed = actual.is_number()
            || matches!(
                actual,
                ValueKind::Bool | ValueKind::Callable | ValueKind::KnownCallable(_)
            );
        if unboxed && self.generic_param_boxes_scalars(generic, index) {
            return None;
        }
        let expected = declared.or_else(|| unboxed.then_some(ValueKind::Any))?;
        if self.generic_argument_matches(expected, actual) {
            return None;
        }
        // A method specializing the argument on a class that did not
        // resolve, reported there, might have taken it.
        if self
            .dispatch_specializers
            .iter()
            .filter(|(method_generic, _)| *method_generic == generic)
            .any(|(_, specializers)| {
                specializers
                    .get(index)
                    .is_some_and(|class| is_unresolved_specializer(*class))
            })
        {
            return None;
        }
        if expected == ValueKind::Any && unboxed {
            return Some(self.no_applicable_method_diagnostic(arg.span(), generic, index, actual));
        }
        let name = self.generic_symbols.get(generic.0 as usize).map_or_else(
            || format!("generic#{}", generic.0),
            |symbol| symbol.name.clone(),
        );
        Some(
            Diagnostic::error(arg.span(), DiagnosticCode::GenericArgumentTypeMismatch)
                .with_arg(DiagnosticArg::text("generic", name))
                .with_arg(DiagnosticArg::unsigned(
                    "argument_index",
                    u64::try_from(index + 1).unwrap_or(u64::MAX),
                ))
                .with_arg(DiagnosticArg::text("expected", self.kind_name(expected)))
                .with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
        )
    }

    /// Returns the diagnostic for a number or boolean passed as argument
    /// `index` of `generic` where no method can accept one: every method
    /// specializes that argument on a class it is not an instance of, or
    /// there is no method at all. It names those classes and the class a
    /// method would take the argument on, so the fix (pass an instance of
    /// one, or define such a method) reads off the message.
    pub(super) fn no_applicable_method_diagnostic(
        &self,
        span: Span,
        generic: GenericFunctionId,
        index: usize,
        actual: ValueKind,
    ) -> Diagnostic {
        let name = self.generic_symbols.get(generic.0 as usize).map_or_else(
            || format!("generic#{}", generic.0),
            |symbol| symbol.name.clone(),
        );
        let mut specializers = Vec::<String>::new();
        for (_, method_specializers) in self
            .dispatch_specializers
            .iter()
            .filter(|(method_generic, _)| *method_generic == generic)
        {
            let label =
                self.method_specializer_label(method_specializers.get(index).copied().flatten());
            if !specializers.contains(&label) {
                specializers.push(label);
            }
        }
        // The class a method would specialize on to take the argument: a
        // number's or boolean's own, else `<object>`.
        let class = self.value_kind_class(actual).or(Some(OBJECT_CLASS_ID));
        let code = if specializers.is_empty() {
            DiagnosticCode::GenericWithoutMethods
        } else {
            DiagnosticCode::NoApplicableMethod
        };
        let diagnostic = Diagnostic::error(span, code)
            .with_arg(DiagnosticArg::text("generic", name))
            .with_arg(DiagnosticArg::unsigned(
                "argument_index",
                u64::try_from(index + 1).unwrap_or(u64::MAX),
            ))
            .with_arg(DiagnosticArg::text("actual", self.kind_name(actual)))
            .with_arg(DiagnosticArg::text(
                "class",
                self.method_specializer_label(class),
            ));
        if specializers.is_empty() {
            diagnostic
        } else {
            diagnostic.with_arg(DiagnosticArg::text("specializers", specializers.join(", ")))
        }
    }

    /// Resolves a source-visible generic by name. Built-in numeric generics
    /// are reached only through operators, never by name.
    pub(super) fn resolve_generic(&self, name: &str) -> Option<&GenericSymbol> {
        self.generic_symbols.iter().find(|symbol| {
            symbol.name == name
                && !self.numeric_generics.iter().any(|(_, id)| *id == symbol.id)
                && (!self.kernel_scope || self.is_kernel_generic(symbol.id))
        })
    }

    pub(super) fn local_definition(&self, owner: DefinitionId, name: &str) -> DefinitionId {
        DefinitionId::new(
            self.source_file,
            DefinitionKind::Local,
            name,
            &owner.raw().to_string(),
        )
    }

    pub(super) fn restart_condition_definition(
        &self,
        restart: &ast::Restart,
        name: &str,
    ) -> DefinitionId {
        DefinitionId::new(
            self.source_file,
            DefinitionKind::Local,
            name,
            &restart.id.raw().to_string(),
        )
    }
}
